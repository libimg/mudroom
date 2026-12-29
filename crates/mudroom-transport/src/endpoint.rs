use std::collections::VecDeque;
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use crossbeam_channel::{Receiver, Sender, bounded};
use libimg_core::{ImgError, ImgResult, IoErrorKind, ResourceBudget};
use libimg_io::{
    ByteRange, ByteSink, ByteSource, IoMeter, IoSnapshot, RangeCoalescer, read_vectored_coalesced,
};
use mudroom_core::{
    AssetId, CollisionPolicy, ConcurrencyHint, EndpointUri, EntryMeta, RelPath, TransferError,
};

/// Result of listing a [`SourceEndpoint`] with optional `If-None-Match` `ETag`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListingResult {
    /// Remote listing matched the caller's `If-None-Match` `ETag` (`304`).
    NotModified,
    /// Fresh snapshot of entries plus optional listing-level `ETag`.
    Entries {
        entries: Vec<EntryMeta>,
        etag: Option<String>,
    },
}

/// Sequential byte stream returned by [`SourceEndpoint::open_stream`].
pub struct OpenedStream {
    pub reader: Box<dyn Read + Send>,
    pub meta: EntryMeta,
}

/// Outcome of finalizing a [`StagedSink`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitOutcome {
    /// Atomically finalized at `key` with `bytes_written` verified bytes.
    Committed { key: RelPath, bytes_written: u64 },
    /// Existing target at `key` already had the identical `blake3` digest.
    SkippedSameHash { key: RelPath },
}

/// Policy when a remote HTTP server does not support `Range` requests on `open_random`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RangeFallbackPolicy {
    /// Fail explicitly with [`TransferError::RangeUnsupported`] (never silently truncate).
    #[default]
    Fail,
    /// Download and buffer the full object into memory when `<= max_bytes`,
    /// verifying `Content-Length` if present so truncation is still rejected.
    BufferFull { max_bytes: u64 },
}

/// Two-phase destination sink extending [`libimg_io::ByteSink`] with atomic
/// commit (after exact byte-count and `blake3` verification) and abort cleanup.
///
/// Implementations must ensure dropping an uncommitted sink cleans up any local
/// staging artifact without publishing a partial file to the destination key.
pub trait StagedSink: ByteSink {
    /// Borrow as a [`ByteSink`] trait object for [`libimg_io::MultiSink`].
    fn as_byte_sink(&mut self) -> &mut dyn ByteSink;

    /// Total bytes written into the staging target so far.
    fn bytes_written(&self) -> u64;

    /// Verify `expected_bytes`, enforce `collision`, and atomically publish to `final_key`.
    fn commit(
        self: Box<Self>,
        final_key: &RelPath,
        expected_bytes: u64,
        expected_hash: AssetId,
        collision: CollisionPolicy,
    ) -> Result<CommitOutcome, TransferError>;

    /// Discard staged data and release resources without publishing.
    fn abort(self: Box<Self>);
}

/// Dual-mode source endpoint supporting both bit-accurate streaming ingest and
/// random-access [`ByteSource`] range reads.
pub trait SourceEndpoint: Send + Sync {
    /// Canonical endpoint URI.
    fn uri(&self) -> &EndpointUri;

    /// Preferred read concurrency hint for the adaptive source pool.
    fn concurrency_hint(&self) -> ConcurrencyHint;

    /// Whether [`Self::open_random`] supports seekable positional reads.
    fn supports_random_read(&self) -> bool {
        true
    }

    /// Preferred [`RangeCoalescer`] profile for this endpoint.
    fn range_coalescer(&self) -> RangeCoalescer {
        RangeCoalescer::default()
    }

    /// List entries under this endpoint, optionally passing an `If-None-Match` `ETag`.
    fn list(&self, if_none_match: Option<&str>) -> Result<ListingResult, TransferError>;

    /// Stat a single validated relative key, returning `Ok(None)` when absent.
    fn stat(&self, key: &RelPath) -> Result<Option<EntryMeta>, TransferError>;

    /// Open a sequential single-read stream for bit-accurate ingest.
    fn open_stream(&self, key: &RelPath) -> Result<OpenedStream, TransferError>;

    /// Open a seekable, [`RangeCoalescer`]-backed [`ByteSource`] for previews/tiles
    /// and intra-file ranged chunk reads.
    fn open_random(&self, key: &RelPath) -> Result<Arc<dyn ByteSource>, TransferError>;

    /// Remove a source object (called by `TransferMode::Move` only after all
    /// destinations have committed or skipped cleanly).
    fn remove(&self, _key: &RelPath) -> Result<(), TransferError> {
        Err(TransferError::Unsupported(format!(
            "remove is not supported on {}",
            self.uri()
        )))
    }
}

/// Destination endpoint accepting staged, atomically committed writes.
pub trait DestEndpoint: Send + Sync {
    /// Canonical endpoint URI.
    fn uri(&self) -> &EndpointUri;

    /// Preferred write concurrency hint for the per-destination pool.
    fn concurrency_hint(&self) -> ConcurrencyHint;

    /// Stat an existing destination key, returning `Ok(None)` when absent.
    fn stat(&self, key: &RelPath) -> Result<Option<EntryMeta>, TransferError>;

    /// Open a fresh [`StagedSink`] positioned near `hint_key` (for example on
    /// the same filesystem directory so final commit is an atomic rename).
    fn open_staged(&self, hint_key: &RelPath) -> Result<Box<dyn StagedSink>, TransferError>;
}

struct CachedSpan {
    offset: u64,
    data: Vec<u8>,
}

/// [`ByteSource`] wrapper pairing an underlying positional source with a
/// [`RangeCoalescer`], an [`IoMeter`], and an optional bounded small-read
/// prefetch window to collapse chatty header/IFD probes into fewer round-trips.
pub struct CoalescedByteSource {
    inner: Arc<dyn ByteSource>,
    coalescer: RangeCoalescer,
    meter: IoMeter,
    prefetch_bytes: usize,
    cache: Mutex<Option<CachedSpan>>,
}

impl CoalescedByteSource {
    /// Wrap `inner` with `coalescer` and a small-read prefetch window (`0` disables caching).
    pub fn new(
        inner: Arc<dyn ByteSource>,
        coalescer: RangeCoalescer,
        prefetch_bytes: usize,
    ) -> Self {
        Self {
            inner,
            coalescer,
            meter: IoMeter::new(),
            prefetch_bytes,
            cache: Mutex::new(None),
        }
    }

    /// Active [`RangeCoalescer`] policy.
    #[inline]
    pub const fn coalescer(&self) -> &RangeCoalescer {
        &self.coalescer
    }

    /// Borrow the underlying [`IoMeter`].
    #[inline]
    pub const fn meter(&self) -> &IoMeter {
        &self.meter
    }

    /// Snapshot of bytes read, range requests, and coalesced spans.
    pub fn snapshot(&self) -> IoSnapshot {
        self.meter.snapshot()
    }

    /// Execute a multi-range read coalesced via [`libimg_io::read_vectored_coalesced`].
    pub fn read_ranges(
        &self,
        ranges: &[ByteRange],
        budget: Option<&ResourceBudget>,
    ) -> ImgResult<Vec<Vec<u8>>> {
        read_vectored_coalesced(
            self.inner.as_ref(),
            ranges,
            &self.coalescer,
            Some(&self.meter),
            budget,
        )
    }
}

impl ByteSource for CoalescedByteSource {
    fn len(&self) -> Option<u64> {
        self.inner.len()
    }

    fn is_seekable(&self) -> bool {
        self.inner.is_seekable()
    }

    fn stream_position(&self) -> Option<u64> {
        self.inner.stream_position()
    }

    fn as_slice(&self) -> Option<&[u8]> {
        self.inner.as_slice()
    }

    fn read_at(&self, offset: u64, dst: &mut [u8]) -> ImgResult<usize> {
        if dst.is_empty() {
            return Ok(0);
        }
        if let Some(total) = self.inner.len()
            && offset >= total
        {
            return Ok(0);
        }

        // Large reads (or uncached sources) bypass the prefetch mutex so
        // concurrent intra-file ranged reads execute fully in parallel.
        if self.prefetch_bytes == 0 || dst.len() >= self.prefetch_bytes || !self.inner.is_seekable()
        {
            let n = self.inner.read_at(offset, dst)?;
            self.meter.record_read(offset, n as u64);
            return Ok(n);
        }

        let mut guard = self.cache.lock().map_err(|_| ImgError::IoError {
            io_kind: IoErrorKind::Other,
            message: "coalesced source cache mutex poisoned".to_owned(),
            offset: Some(offset),
        })?;

        if let Some(span) = guard.as_ref() {
            let span_end = span.offset.saturating_add(span.data.len() as u64);
            if offset >= span.offset && offset < span_end {
                let rel = (offset - span.offset) as usize;
                let avail = &span.data[rel..];
                let n = avail.len().min(dst.len());
                dst[..n].copy_from_slice(&avail[..n]);
                return Ok(n);
            }
        }

        let desired = match self.inner.len() {
            Some(total) => (self.prefetch_bytes as u64).min(total - offset),
            None => self.prefetch_bytes as u64,
        };
        let req = ByteRange::new(offset, desired)?;
        let planned = self.coalescer.plan(&[req], self.inner.len())?;
        let (fetch_off, fetch_len, wasted) = match planned.first() {
            Some(span) if span.len <= (self.prefetch_bytes as u64).saturating_mul(2) => {
                (span.offset, span.len as usize, span.wasted_gap_bytes)
            }
            _ => (offset, desired as usize, 0),
        };

        let mut buf = vec![0u8; fetch_len];
        let mut filled = 0usize;
        while filled < fetch_len {
            let cur = fetch_off + filled as u64;
            match self.inner.read_at(cur, &mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => {
                    self.meter.record_read(cur, n as u64);
                    filled += n;
                }
                Err(ImgError::IoError {
                    io_kind: IoErrorKind::Interrupted,
                    ..
                }) => continue,
                Err(e) => return Err(e),
            }
        }
        buf.truncate(filled);
        if filled > 0 {
            self.meter.record_coalesced_batch(1, wasted);
        }

        let rel = usize::try_from(offset.saturating_sub(fetch_off)).unwrap_or(usize::MAX);
        if rel >= buf.len() {
            return Ok(0);
        }
        let n = (buf.len() - rel).min(dst.len());
        dst[..n].copy_from_slice(&buf[rel..rel + n]);
        *guard = Some(CachedSpan {
            offset: fetch_off,
            data: buf,
        });
        Ok(n)
    }
}

struct ChunkTask {
    offset: u64,
    len: usize,
    reply: Sender<io::Result<Vec<u8>>>,
}

/// Bounded sliding-window reader performing intra-file parallel ranged chunk
/// reads over a seekable [`ByteSource`] while yielding bytes strictly in order
/// and reading every source byte at most once.
pub struct RangedPrefetchReader {
    total_len: u64,
    chunk_bytes: usize,
    window: usize,
    next_offset: u64,
    task_tx: Option<Sender<ChunkTask>>,
    in_flight: VecDeque<Receiver<io::Result<Vec<u8>>>>,
    current: Vec<u8>,
    current_pos: usize,
    cancel: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
}

impl RangedPrefetchReader {
    /// Create a parallel ranged reader over `source` with `concurrency` worker
    /// threads and a bounded in-flight window of `concurrency * 2` chunks.
    pub fn new(
        source: Arc<dyn ByteSource>,
        total_len: u64,
        chunk_bytes: usize,
        concurrency: usize,
    ) -> io::Result<Self> {
        let chunk_bytes = chunk_bytes.max(1);
        let concurrency = concurrency.clamp(1, 16);
        let window = concurrency.saturating_mul(2);
        let (task_tx, task_rx) = bounded::<ChunkTask>(window);

        let cancel = Arc::new(AtomicBool::new(false));
        let mut workers = Vec::with_capacity(concurrency);
        for idx in 0..concurrency {
            let src = Arc::clone(&source);
            let rx = task_rx.clone();
            let cancel_w = Arc::clone(&cancel);
            let handle = thread::Builder::new()
                .name(format!("mudroom-range-{idx}"))
                .spawn(move || {
                    while let Ok(task) = rx.recv() {
                        if cancel_w.load(Ordering::Acquire) {
                            break;
                        }
                        let mut buf = vec![0u8; task.len];
                        let res = src
                            .read_exact_at(task.offset, &mut buf)
                            .map(|()| buf)
                            .map_err(|e| io::Error::other(e.to_string()));
                        let _ = task.reply.send(res);
                    }
                })?;
            workers.push(handle);
        }

        let mut reader = Self {
            total_len,
            chunk_bytes,
            window,
            next_offset: 0,
            task_tx: Some(task_tx),
            in_flight: VecDeque::with_capacity(window),
            current: Vec::new(),
            current_pos: 0,
            cancel,
            workers,
        };
        reader.refill_window();
        Ok(reader)
    }

    fn refill_window(&mut self) {
        let Some(tx) = self.task_tx.as_ref() else {
            return;
        };
        while self.in_flight.len() < self.window && self.next_offset < self.total_len {
            let rem = self.total_len - self.next_offset;
            let len = usize::try_from(rem)
                .unwrap_or(usize::MAX)
                .min(self.chunk_bytes);
            let (reply_tx, reply_rx) = bounded(1);
            let task = ChunkTask {
                offset: self.next_offset,
                len,
                reply: reply_tx,
            };
            if tx.send(task).is_err() {
                break;
            }
            self.next_offset += len as u64;
            self.in_flight.push_back(reply_rx);
        }
        if self.next_offset >= self.total_len {
            self.task_tx = None;
        }
    }
}

impl Read for RangedPrefetchReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.current_pos >= self.current.len() {
            let Some(rx) = self.in_flight.pop_front() else {
                return Ok(0);
            };
            self.refill_window();
            let chunk = rx
                .recv()
                .map_err(|_| io::Error::other("ranged prefetch worker exited unexpectedly"))??;
            self.current = chunk;
            self.current_pos = 0;
        }
        let avail = &self.current[self.current_pos..];
        let n = avail.len().min(buf.len());
        buf[..n].copy_from_slice(&avail[..n]);
        self.current_pos += n;
        Ok(n)
    }
}

impl Drop for RangedPrefetchReader {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.task_tx.take();
        self.in_flight.clear();
        for h in self.workers.drain(..) {
            let _ = h.join();
        }
    }
}
