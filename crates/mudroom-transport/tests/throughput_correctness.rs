#![forbid(unsafe_code)]
//! Throughput, bandwidth/IOPS pacing, and deterministic fault-injection correctness suite.
//!
//! All correctness, fault-injection, staging-cleanup, and upper-bound rate-limit assertions run in
//! both debug and release builds. Strict wall-clock speedup ratios and throughput lower bounds are
//! gated on `cfg!(not(debug_assertions))` so debug CI (`ci.yml`) stays flake-free while release CI
//! (`bench.yml`) enforces quantitative performance gates.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufWriter, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use libimg_core::{ImgError, ImgResult, IoErrorKind};
use libimg_io::ByteSink;
use mudroom_core::{
    AssetId, BYTES_PER_MB, BatchTransferReport, CollisionPolicy, DEFAULT_TEMPLATE, EndpointUri,
    EntryMeta, FastCopyMode, PathTransform, RelPath, TransferError, TransferMethod, TransferMode,
    TransferStatus, TransportConfig,
};
use mudroom_transport::http::HEADER_BLAKE3;
use mudroom_transport::{
    BatchTransferRequest, CancellationToken, CommitOutcome, DestEndpoint, FileEndpoint, HttpConfig,
    HttpEndpoint, STAGING_PREFIX, SeenStore, SourceEndpoint, StagedSink, TransferRequest,
    TransportEngine,
};
use tempfile::tempdir;
use tiny_http::{Header, Method, Request, Response, Server};
use walkdir::WalkDir;

const KIB: usize = 1 << 10;
const MIB: usize = 1 << 20;

/// Deterministic xorshift64* payload generator so every file and stripe has distinct bytes.
fn make_payload(len: usize, seed: u64) -> Vec<u8> {
    let mut state = if seed == 0 {
        0x9e37_79b9_7f4a_7c15
    } else {
        seed
    };
    let mut out = vec![0u8; len];
    for chunk in out.chunks_mut(8) {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let word = state.wrapping_mul(0x2545_f491_4f6c_dd1d);
        chunk.copy_from_slice(&word.to_le_bytes()[..chunk.len()]);
    }
    out
}

fn blake3_id(bytes: &[u8]) -> AssetId {
    AssetId(blake3::hash(bytes))
}

fn assert_file_matches(path: &Path, expected_hash: AssetId, expected_len: usize) {
    let actual = fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    assert_eq!(
        actual.len(),
        expected_len,
        "byte count mismatch for {}",
        path.display()
    );
    assert_eq!(
        blake3_id(&actual),
        expected_hash,
        "blake3 mismatch for {}",
        path.display()
    );
}

fn collect_files(root: &Path) -> Vec<PathBuf> {
    if !root.exists() {
        return Vec::new();
    }
    let mut files: Vec<PathBuf> = WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .map(|e| e.expect("walkdir entry"))
        .filter(|e| !e.file_type().is_dir())
        .map(|e| e.into_path())
        .collect();
    files.sort();
    files
}

fn assert_no_files(root: &Path, ctx: &str) {
    let files = collect_files(root);
    assert!(
        files.is_empty(),
        "{ctx}: expected zero committed or staging files under {}, found {files:?}",
        root.display()
    );
}

fn assert_no_staging_files(root: &Path, ctx: &str) {
    let leftovers: Vec<PathBuf> = collect_files(root)
        .into_iter()
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(STAGING_PREFIX))
        })
        .collect();
    assert!(
        leftovers.is_empty(),
        "{ctx}: leftover staging files under {}: {leftovers:?}",
        root.display()
    );
}

fn assert_slabs_released(engine: &TransportEngine, max_ram_bytes: u64) {
    let s = engine.slab_stats();
    assert!(
        s.total_allocated_bytes <= max_ram_bytes,
        "allocated {} > max_ram_bytes {max_ram_bytes}",
        s.total_allocated_bytes
    );
    assert_eq!(s.bulk_in_use, 0, "leaked bulk slabs: {s:?}");
    assert_eq!(s.priority_in_use, 0, "leaked priority slabs: {s:?}");
    assert_eq!(s.available, s.total_slabs, "missing slabs: {s:?}");
    assert_eq!(
        s.releases,
        s.acquires_bulk + s.acquires_priority,
        "acquire/release mismatch: {s:?}"
    );
}

fn assert_throttled_batch_stats(
    engine: &TransportEngine,
    rep: &BatchTransferReport,
    max_ram_bytes: u64,
    expected_bytes: u64,
) {
    assert_slabs_released(engine, max_ram_bytes);
    let slab = engine.slab_stats();
    let rate = engine.rate_stats();
    assert_eq!(rep.stats.total_allocated_bytes, slab.total_allocated_bytes);
    assert!(
        rep.stats.peak_in_use_bytes <= max_ram_bytes,
        "peak_in_use_bytes {} > max_ram_bytes {max_ram_bytes}",
        rep.stats.peak_in_use_bytes
    );
    assert!(
        slab.peak_in_use <= slab.total_slabs - slab.reserved_priority_slabs,
        "bulk batch encroached on reserved priority slabs: {slab:?}"
    );
    assert!(rep.stats.slab_reuses > 0, "expected slab reuse: {slab:?}");
    assert_eq!(
        rep.stats.kernel_copies, 0,
        "throttled transfer must bypass kernel fast copy"
    );
    assert_eq!(rep.stats.bytes_granted, expected_bytes);
    assert_eq!(rate.bytes_granted, rep.stats.bytes_granted);
    assert_eq!(rate.ops_granted, rep.stats.ops_granted);
    assert_eq!(rate.waits, rep.stats.rate_waits);
    assert_eq!(rate.wait_ns, rep.stats.rate_wait_ns);
    assert!(rate.waits > 0, "expected rate limiter waits: {rate:?}");
    assert!(rate.wait_ns > 0, "expected non-zero wait_ns: {rate:?}");
}

fn default_tx() -> Arc<PathTransform> {
    Arc::new(PathTransform::from_template(DEFAULT_TEMPLATE).unwrap())
}

fn hdr(name: &str, value: impl AsRef<[u8]>) -> Header {
    Header::from_bytes(name, value.as_ref()).unwrap()
}

fn header_value<'a>(req: &'a Request, name: &'static str) -> Option<&'a str> {
    req.headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.as_str())
}

fn parse_range(req: &Request, len: usize) -> Option<(usize, usize)> {
    let raw = header_value(req, "Range")?;
    let (a, b) = raw.strip_prefix("bytes=")?.split_once('-')?;
    let start = a.parse::<usize>().ok()?;
    let end = b.parse::<usize>().ok()?.min(len.checked_sub(1)?);
    (start <= end).then_some((start, end))
}

fn send_reader<R: Read>(
    req: Request,
    status: u16,
    headers: Vec<Header>,
    reader: R,
    declared_len: Option<usize>,
    buf_cap: usize,
) {
    let ver = req.http_version().clone();
    let is_head = *req.method() == Method::Head;
    let resp = Response::new(status.into(), headers, reader, declared_len, None)
        .with_chunked_threshold(usize::MAX);
    let mut writer =
        BufWriter::with_capacity(if is_head { 512 } else { buf_cap }, req.into_writer());
    let _ = resp
        .raw_print(&mut writer, ver, &[], is_head, None)
        .and_then(|()| writer.flush());
}

fn send_bytes(req: Request, status: u16, headers: Vec<Header>, body: &[u8]) {
    let cap = body.len().min(MIB) + 512;
    send_reader(
        req,
        status,
        headers,
        Cursor::new(body),
        Some(body.len()),
        cap,
    );
}

struct StopGuard<'a> {
    stop: &'a CancellationToken,
    server: &'a Server,
    workers: usize,
}

impl Drop for StopGuard<'_> {
    fn drop(&mut self) {
        self.stop.cancel();
        for _ in 0..self.workers {
            self.server.unblock();
        }
    }
}

/// Runs a multi-worker `tiny_http` server bound to `127.0.0.1:0` with panic-safe shutdown.
fn with_http_server<H, F, R>(workers: usize, handler: H, body: F) -> R
where
    H: Fn(Request) + Sync,
    F: FnOnce(EndpointUri) -> R,
{
    let server = Server::http("127.0.0.1:0").expect("bind loopback tiny_http");
    let addr = server.server_addr().to_ip().expect("loopback ip addr");
    let uri = EndpointUri::parse(&format!("http://{addr}")).unwrap();
    let stop = CancellationToken::new();
    thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                while !stop.is_cancelled() {
                    if let Ok(Some(req)) = server.recv_timeout(Duration::from_millis(20)) {
                        handler(req);
                    }
                }
            });
        }
        let _guard = StopGuard {
            stop: &stop,
            server: &server,
            workers,
        };
        body(uri)
    })
}

struct InFlightGuard<'a>(&'a AtomicUsize);

impl<'a> InFlightGuard<'a> {
    fn enter(active: &'a AtomicUsize, peak: &AtomicUsize) -> Self {
        let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
        peak.fetch_max(cur, Ordering::SeqCst);
        Self(active)
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Emulates a BDP-limited WAN connection delivering one `window` of bytes per `rtt`.
struct PacedReader<'a> {
    data: &'a [u8],
    pos: usize,
    next_window: usize,
    window: usize,
    rtt: Duration,
    counters: &'a WanCounters,
}

impl Read for PacedReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.data.len() || buf.is_empty() {
            return Ok(0);
        }
        if self.pos >= self.next_window {
            // Scope the in-flight guard strictly around the RTT sleep so it drops before the
            // window bytes are flushed to the client (preventing post-flush overlap with the next
            // sequential request or counter reset).
            let _flight =
                InFlightGuard::enter(&self.counters.active_gets, &self.counters.peak_in_flight);
            thread::sleep(self.rtt);
            self.counters.windows_paced.fetch_add(1, Ordering::SeqCst);
            self.next_window = (self.pos + self.window).min(self.data.len());
        }
        let n = buf.len().min(self.next_window - self.pos);
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[derive(Default)]
struct WanCounters {
    head_reqs: AtomicUsize,
    full_gets: AtomicUsize,
    range_gets: AtomicUsize,
    windows_paced: AtomicUsize,
    active_gets: AtomicUsize,
    peak_in_flight: AtomicUsize,
}

impl WanCounters {
    fn reset(&self) {
        assert_eq!(self.active_gets.load(Ordering::SeqCst), 0);
        self.head_reqs.store(0, Ordering::SeqCst);
        self.full_gets.store(0, Ordering::SeqCst);
        self.range_gets.store(0, Ordering::SeqCst);
        self.windows_paced.store(0, Ordering::SeqCst);
        self.peak_in_flight.store(0, Ordering::SeqCst);
    }
}

fn summary_stats(mut samples_ms: Vec<f64>) -> (f64, f64, f64) {
    samples_ms.sort_by(f64::total_cmp);
    let min = samples_ms[0];
    let max = samples_ms[samples_ms.len() - 1];
    let mid = samples_ms.len() / 2;
    let med = if samples_ms.len().is_multiple_of(2) {
        (samples_ms[mid - 1] + samples_ms[mid]) * 0.5
    } else {
        samples_ms[mid]
    };
    (med, min, max)
}

#[test]
fn wan_http_striped_outperforms_single_stream() {
    // Explicit WAN limiter: 128 KiB congestion window per 25 ms RTT (~5.24 MB/s per connection),
    // including 1 RTT on HEAD. 24 windows = 3 MiB:
    //   - single-stream GET:   24 RTT = 600 ms ideal
    //   - threads=1 Range:  1+ 24 RTT = 625 ms ideal
    //   - threads=8 Range:  1+  3 RTT = 100 ms ideal (~6x)
    const WINDOW: usize = 128 * KIB;
    const STRIPES: usize = 24;
    const TOTAL: usize = WINDOW * STRIPES;
    const RTT: Duration = Duration::from_millis(25);
    const MAX_RAM: u64 = (8 * MIB) as u64;
    let trials = if cfg!(debug_assertions) { 1 } else { 3 };

    let dir = tempdir().unwrap();
    let data = make_payload(TOTAL, 0x0102_0304_0506_0708);
    let expected = blake3_id(&data);
    let entry = EntryMeta {
        key: "wan.dng".into(),
        size_bytes: Some(TOTAL as u64),
        etag: Some("\"wan-v1\"".into()),
        ..Default::default()
    };
    let tx = default_tx();
    let counters = WanCounters::default();

    let mk_engine = |threads, in_flight, stripe_threshold_bytes| {
        TransportEngine::new(
            TransportConfig {
                threads: Some(threads),
                source_concurrency: Some(threads),
                chunk_size: WINDOW,
                in_flight_chunks: in_flight,
                max_ram_bytes: MAX_RAM,
                stripe_threshold_bytes,
                fast_copy: FastCopyMode::Never,
                ..Default::default()
            },
            None,
        )
        .unwrap()
    };

    let stream_eng = mk_engine(1, 1, u64::MAX);
    let seq_eng = mk_engine(1, 1, WINDOW as u64);
    let striped_eng = mk_engine(8, 8, WINDOW as u64);

    with_http_server(
        12,
        |req| {
            if req.url() != "/wan.dng" {
                send_bytes(req, 404, Vec::new(), b"");
                return;
            }
            if *req.method() == Method::Head {
                counters.head_reqs.fetch_add(1, Ordering::SeqCst);
                thread::sleep(RTT);
                let hs = vec![hdr("ETag", "\"wan-v1\""), hdr("Accept-Ranges", "bytes")];
                send_bytes(req, 200, hs, &data);
                return;
            }
            let (status, slice, extra) = if let Some((s, e)) = parse_range(&req, data.len()) {
                counters.range_gets.fetch_add(1, Ordering::SeqCst);
                (
                    206,
                    &data[s..=e],
                    hdr("Content-Range", format!("bytes {s}-{e}/{}", data.len())),
                )
            } else {
                counters.full_gets.fetch_add(1, Ordering::SeqCst);
                (200, data.as_slice(), hdr("Accept-Ranges", "bytes"))
            };
            let reader = PacedReader {
                data: slice,
                pos: 0,
                next_window: 0,
                window: WINDOW,
                rtt: RTT,
                counters: &counters,
            };
            let hs = vec![hdr("ETag", "\"wan-v1\""), extra];
            // Size buffer to fit headers + one full window in a single write (tiny_http does not
            // enable TCP_NODELAY, so a smaller buffer hits Nagle + delayed-ACK on the tail).
            send_reader(req, status, hs, reader, Some(slice.len()), WINDOW + 512);
        },
        |uri| {
            let run_mode = |label: &str,
                            eng: &TransportEngine,
                            exp_method: TransferMethod,
                            exp_ranges: usize,
                            exp_full: usize| {
                let mut times_ms = Vec::with_capacity(trials);
                let mut max_peak = 0usize;
                for it in 0..trials {
                    counters.reset();
                    let dst_dir = dir.path().join(format!("{label}_{it}"));
                    let src = Arc::new(
                        HttpEndpoint::new(
                            uri.clone(),
                            HttpConfig {
                                concurrency: 8,
                                ..Default::default()
                            },
                        )
                        .unwrap(),
                    );
                    let dst = Arc::new(FileEndpoint::from_path(&dst_dir).unwrap());
                    let t0 = Instant::now();
                    let rep = eng
                        .transfer_batch(BatchTransferRequest {
                            source: src,
                            destinations: vec![dst],
                            entries: Some(vec![entry.clone()]),
                            transform: Arc::clone(&tx),
                            mode: TransferMode::Copy,
                            resume: false,
                        })
                        .unwrap();
                    times_ms.push(t0.elapsed().as_secs_f64() * 1000.0);

                    assert_eq!(rep.files_succeeded, 1, "{label}: {rep:?}");
                    assert_eq!(rep.total_bytes_read, TOTAL as u64);
                    assert_eq!(rep.files[0].method, Some(exp_method), "{label}");
                    assert_eq!(rep.files[0].blake3, Some(expected), "{label}");
                    assert_eq!(
                        counters.range_gets.load(Ordering::SeqCst),
                        exp_ranges,
                        "{label}: range count"
                    );
                    assert_eq!(
                        counters.full_gets.load(Ordering::SeqCst),
                        exp_full,
                        "{label}: full GET count"
                    );
                    assert_eq!(
                        counters.windows_paced.load(Ordering::SeqCst),
                        STRIPES,
                        "{label}: server must pace every window (no skipped/cached work)"
                    );
                    let peak = counters.peak_in_flight.load(Ordering::SeqCst);
                    max_peak = max_peak.max(peak);
                    assert_file_matches(&dst_dir.join("wan.dng"), expected, TOTAL);
                    assert_no_staging_files(&dst_dir, label);
                    assert_slabs_released(eng, MAX_RAM);
                }
                (summary_stats(times_ms), max_peak)
            };

            let ((stream_med, stream_min, stream_max), stream_peak) =
                run_mode("single_stream", &stream_eng, TransferMethod::Stream, 0, 1);
            let ((seq_med, seq_min, seq_max), seq_peak) = run_mode(
                "seq_range_t1",
                &seq_eng,
                TransferMethod::Striped,
                STRIPES,
                0,
            );
            let ((par_med, par_min, par_max), par_peak) = run_mode(
                "striped_t8",
                &striped_eng,
                TransferMethod::Striped,
                STRIPES,
                0,
            );

            assert_eq!(stream_peak, 1, "single-stream must use 1 concurrent GET");
            assert_eq!(seq_peak, 1, "threads=1 striped must use 1 concurrent GET");
            assert!(
                par_peak >= 2,
                "threads=8 striped must overlap Range GETs, got peak={par_peak}"
            );

            let mb = TOTAL as f64 / BYTES_PER_MB as f64;
            let speedup_stream = stream_med / par_med;
            let speedup_seq = seq_med / par_med;
            println!(
                "[metric] wan_http (n={trials}, {TOTAL}B, window={WINDOW}B, rtt={}ms): \
                 stream={stream_med:.1}ms [{stream_min:.1}..{stream_max:.1}] ({:.2} MB/s, peak={stream_peak}) | \
                 seq_t1={seq_med:.1}ms [{seq_min:.1}..{seq_max:.1}] ({:.2} MB/s, peak={seq_peak}) | \
                 striped_t8={par_med:.1}ms [{par_min:.1}..{par_max:.1}] ({:.2} MB/s, peak={par_peak}) | \
                 speedup_vs_stream={speedup_stream:.2}x speedup_vs_seq={speedup_seq:.2}x",
                RTT.as_millis(),
                mb / (stream_med / 1000.0),
                mb / (seq_med / 1000.0),
                mb / (par_med / 1000.0),
            );

            if cfg!(not(debug_assertions)) {
                assert!(
                    par_peak >= 4,
                    "expected >= 4 concurrent Range GETs in release, got {par_peak}"
                );
                assert!(
                    speedup_stream >= 2.5,
                    "expected striped >= 2.5x faster than single-stream, got {speedup_stream:.2}x \
                     ({stream_med:.1}ms vs {par_med:.1}ms)"
                );
                assert!(
                    speedup_seq >= 2.5,
                    "expected striped >= 2.5x faster than threads=1 Range, got {speedup_seq:.2}x \
                     ({seq_med:.1}ms vs {par_med:.1}ms)"
                );
            }
        },
    );
}

#[test]
fn sustained_max_mbps_and_max_iops_pacing() {
    let dir = tempdir().unwrap();
    let tx = default_tx();

    // (a) Concurrent multi-file file:// -> file:// at max_mbps = 10 MB/s (6 x 1 MB = 6 MB).
    // Burst is 1% of rate (100 KB = 10 ms), so ideal elapsed is 590 ms (~10.17 MB/s).
    {
        const FILES: usize = 6;
        const FILE_BYTES: usize = 1_000_000;
        const TOTAL: u64 = (FILES * FILE_BYTES) as u64;
        const TARGET_MBPS: u64 = 10;
        const MAX_RAM: u64 = MIB as u64;

        let src_dir = dir.path().join("mbps_file_src");
        let dst_dir = dir.path().join("mbps_file_dst");
        fs::create_dir_all(&src_dir).unwrap();
        let mut expected = BTreeMap::new();
        for i in 0..FILES {
            let name = format!("f_{i:02}.bin");
            let bytes = make_payload(FILE_BYTES, 0x1000 + i as u64);
            expected.insert(name.clone(), blake3_id(&bytes));
            fs::write(src_dir.join(name), bytes).unwrap();
        }

        let engine = TransportEngine::new(
            TransportConfig {
                threads: Some(4),
                source_concurrency: Some(4),
                chunk_size: 128 * KIB,
                in_flight_chunks: 2,
                max_ram_bytes: MAX_RAM,
                max_mbps: Some(TARGET_MBPS),
                fast_copy: FastCopyMode::Auto,
                ..Default::default()
            },
            None,
        )
        .unwrap();

        let t0 = Instant::now();
        let rep = engine
            .transfer_batch(BatchTransferRequest {
                source: Arc::new(FileEndpoint::from_path(&src_dir).unwrap()),
                destinations: vec![Arc::new(FileEndpoint::from_path(&dst_dir).unwrap())],
                entries: None,
                transform: Arc::clone(&tx),
                mode: TransferMode::Copy,
                resume: false,
            })
            .unwrap();
        let elapsed = t0.elapsed();
        let measured_mbps = (TOTAL as f64 / BYTES_PER_MB as f64) / elapsed.as_secs_f64();
        println!(
            "[metric] pace_file_mbps: target={TARGET_MBPS} MB/s measured={measured_mbps:.2} MB/s \
             elapsed={:.1}ms waits={} slab_reuses={} alloc={}B",
            elapsed.as_secs_f64() * 1000.0,
            rep.stats.rate_waits,
            rep.stats.slab_reuses,
            rep.stats.total_allocated_bytes,
        );

        assert_eq!(rep.files_succeeded, FILES);
        assert_eq!(rep.total_bytes_read, TOTAL);
        assert_eq!(rep.stats.streamed_reads, FILES as u64);
        assert_throttled_batch_stats(&engine, &rep, MAX_RAM, TOTAL);
        assert!(
            measured_mbps <= TARGET_MBPS as f64 * 1.15,
            "file max_mbps burst past cap: {measured_mbps:.2} > {:.2} MB/s ({elapsed:?})",
            TARGET_MBPS as f64 * 1.15
        );
        assert!(elapsed <= Duration::from_secs(20), "stalled: {elapsed:?}");
        if cfg!(not(debug_assertions)) {
            assert!(
                measured_mbps >= TARGET_MBPS as f64 * 0.4,
                "file max_mbps stalled/over-throttled: {measured_mbps:.2} MB/s ({elapsed:?})"
            );
        }
        for (name, hash) in &expected {
            assert_file_matches(&dst_dir.join(name), *hash, FILE_BYTES);
        }
        assert_no_staging_files(&dst_dir, "mbps_file");
    }

    // (b) Concurrent multi-file striped http:// -> file:// at max_mbps = 20 MB/s (4 x 2 MB = 8 MB).
    // Burst is 200 KB (10 ms), so ideal elapsed is 390 ms (~20.51 MB/s).
    {
        const FILES: usize = 4;
        const FILE_BYTES: usize = 2_000_000;
        const TOTAL: u64 = (FILES * FILE_BYTES) as u64;
        const TARGET_MBPS: u64 = 20;
        const MAX_RAM: u64 = (2 * MIB) as u64;

        let mut blobs = BTreeMap::new();
        let mut entries = Vec::new();
        for i in 0..FILES {
            let name = format!("h_{i:02}.dng");
            let bytes = make_payload(FILE_BYTES, 0x2000 + i as u64);
            entries.push(EntryMeta {
                key: name.clone(),
                size_bytes: Some(FILE_BYTES as u64),
                etag: Some(format!("\"h-{i}\"")),
                ..Default::default()
            });
            blobs.insert(name, (blake3_id(&bytes), bytes));
        }

        let engine = TransportEngine::new(
            TransportConfig {
                threads: Some(4),
                // 4 file workers x 2 parallel stripes under the strict batch concurrency cap.
                source_concurrency: Some(8),
                chunk_size: 128 * KIB,
                in_flight_chunks: 2,
                max_ram_bytes: MAX_RAM,
                max_mbps: Some(TARGET_MBPS),
                stripe_threshold_bytes: MIB as u64,
                fast_copy: FastCopyMode::Auto,
                ..Default::default()
            },
            None,
        )
        .unwrap();
        let dst_dir = dir.path().join("mbps_http_dst");

        with_http_server(
            8,
            |req| {
                let key = req.url().trim_start_matches('/');
                let Some((_, bytes)) = blobs.get(key) else {
                    send_bytes(req, 404, Vec::new(), b"");
                    return;
                };
                let idx = key
                    .strip_prefix("h_")
                    .and_then(|s| s.strip_suffix(".dng"))
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap();
                let etag = hdr("ETag", format!("\"h-{idx}\""));
                if *req.method() != Method::Head
                    && let Some((s, e)) = parse_range(&req, bytes.len())
                {
                    let cr = hdr("Content-Range", format!("bytes {s}-{e}/{}", bytes.len()));
                    send_bytes(req, 206, vec![etag, cr], &bytes[s..=e]);
                } else {
                    send_bytes(req, 200, vec![etag, hdr("Accept-Ranges", "bytes")], bytes);
                }
            },
            |uri| {
                let t0 = Instant::now();
                let rep = engine
                    .transfer_batch(BatchTransferRequest {
                        source: Arc::new(HttpEndpoint::new(uri, HttpConfig::default()).unwrap()),
                        destinations: vec![Arc::new(FileEndpoint::from_path(&dst_dir).unwrap())],
                        entries: Some(entries.clone()),
                        transform: Arc::clone(&tx),
                        mode: TransferMode::Copy,
                        resume: false,
                    })
                    .unwrap();
                let elapsed = t0.elapsed();
                let measured_mbps = (TOTAL as f64 / BYTES_PER_MB as f64) / elapsed.as_secs_f64();
                println!(
                    "[metric] pace_http_mbps: target={TARGET_MBPS} MB/s measured={measured_mbps:.2} MB/s \
                     elapsed={:.1}ms waits={} slab_reuses={} alloc={}B",
                    elapsed.as_secs_f64() * 1000.0,
                    rep.stats.rate_waits,
                    rep.stats.slab_reuses,
                    rep.stats.total_allocated_bytes,
                );

                assert_eq!(rep.files_succeeded, FILES);
                assert_eq!(rep.total_bytes_read, TOTAL);
                assert_eq!(rep.stats.striped_reads, FILES as u64);
                assert_throttled_batch_stats(&engine, &rep, MAX_RAM, TOTAL);
                assert!(
                    measured_mbps <= TARGET_MBPS as f64 * 1.15,
                    "http max_mbps burst past cap: {measured_mbps:.2} > {:.2} MB/s ({elapsed:?})",
                    TARGET_MBPS as f64 * 1.15
                );
                assert!(elapsed <= Duration::from_secs(20), "stalled: {elapsed:?}");
                if cfg!(not(debug_assertions)) {
                    assert!(
                        measured_mbps >= TARGET_MBPS as f64 * 0.4,
                        "http max_mbps stalled/over-throttled: {measured_mbps:.2} MB/s ({elapsed:?})"
                    );
                }
            },
        );
        for (name, (hash, _)) in &blobs {
            assert_file_matches(&dst_dir.join(name), *hash, FILE_BYTES);
        }
        assert_no_staging_files(&dst_dir, "mbps_http");
    }

    // (c) Concurrent multi-file file:// -> file:// at max_iops = 40 (6 files x 4 x 64 KiB =
    // >= 24 data-chunk ops, plus any EOF read ops). Burst is 1 op; ideal is (ops - 1) / 40 s.
    {
        const FILES: usize = 6;
        const CHUNK: usize = 64 * KIB;
        const CHUNKS_PER_FILE: usize = 4;
        const FILE_BYTES: usize = CHUNK * CHUNKS_PER_FILE;
        const TOTAL: u64 = (FILES * FILE_BYTES) as u64;
        const TARGET_IOPS: u64 = 40;
        const MAX_RAM: u64 = (512 * KIB) as u64;

        let src_dir = dir.path().join("iops_src");
        let dst_dir = dir.path().join("iops_dst");
        fs::create_dir_all(&src_dir).unwrap();
        let mut expected = BTreeMap::new();
        for i in 0..FILES {
            let name = format!("i_{i:02}.bin");
            let bytes = make_payload(FILE_BYTES, 0x3000 + i as u64);
            expected.insert(name.clone(), blake3_id(&bytes));
            fs::write(src_dir.join(name), bytes).unwrap();
        }

        let engine = TransportEngine::new(
            TransportConfig {
                threads: Some(4),
                source_concurrency: Some(4),
                chunk_size: CHUNK,
                in_flight_chunks: 2,
                max_ram_bytes: MAX_RAM,
                max_iops: Some(TARGET_IOPS),
                fast_copy: FastCopyMode::Auto,
                ..Default::default()
            },
            None,
        )
        .unwrap();

        let t0 = Instant::now();
        let rep = engine
            .transfer_batch(BatchTransferRequest {
                source: Arc::new(FileEndpoint::from_path(&src_dir).unwrap()),
                destinations: vec![Arc::new(FileEndpoint::from_path(&dst_dir).unwrap())],
                entries: None,
                transform: tx,
                mode: TransferMode::Copy,
                resume: false,
            })
            .unwrap();
        let elapsed = t0.elapsed();
        let ops = rep.stats.ops_granted;
        let measured_iops = ops as f64 / elapsed.as_secs_f64();
        println!(
            "[metric] pace_file_iops: target={TARGET_IOPS} ops/s measured={measured_iops:.2} ops/s \
             ops={ops} elapsed={:.1}ms waits={} slab_reuses={} alloc={}B",
            elapsed.as_secs_f64() * 1000.0,
            rep.stats.rate_waits,
            rep.stats.slab_reuses,
            rep.stats.total_allocated_bytes,
        );

        assert_eq!(rep.files_succeeded, FILES);
        assert_eq!(rep.total_bytes_read, TOTAL);
        assert!(
            ops >= (FILES * CHUNKS_PER_FILE) as u64,
            "expected >= {} ops, got {ops}",
            FILES * CHUNKS_PER_FILE
        );
        assert_throttled_batch_stats(&engine, &rep, MAX_RAM, TOTAL);
        assert!(
            measured_iops <= TARGET_IOPS as f64 * 1.15,
            "max_iops burst past cap: {measured_iops:.2} > {:.2} ops/s ({elapsed:?})",
            TARGET_IOPS as f64 * 1.15
        );
        assert!(elapsed <= Duration::from_secs(20), "stalled: {elapsed:?}");
        if cfg!(not(debug_assertions)) {
            assert!(
                measured_iops >= TARGET_IOPS as f64 * 0.4,
                "max_iops stalled/over-throttled: {measured_iops:.2} ops/s ({elapsed:?})"
            );
        }
        for (name, hash) in &expected {
            assert_file_matches(&dst_dir.join(name), *hash, FILE_BYTES);
        }
        assert_no_staging_files(&dst_dir, "iops_file");
    }
}

#[derive(Clone, Copy, Debug)]
enum TruncFault {
    ShortBodyVsEntry,
    OversizedBodyVsEntry,
    ChunkedEarlyEof,
    InflatedContentLength,
    StripedHeadSizeMismatch,
    Striped206ShortBody,
    Striped206OversizedBody,
    Striped206BadContentRange,
}

#[test]
fn fault_http_truncation_and_corrupt_content_length() {
    const MAX_RAM: u64 = (4 * MIB) as u64;
    const CHUNK: usize = 128 * KIB;
    const STREAM_LEN: usize = 200 * KIB;
    const STRIPED_LEN: usize = 4 * CHUNK;

    let dir = tempdir().unwrap();
    let stream_data = make_payload(STREAM_LEN, 0x4101);
    let striped_data = make_payload(STRIPED_LEN, 0x4102);
    let tx = default_tx();
    let store = SeenStore::open_in_memory().unwrap();
    let engine = TransportEngine::new(
        TransportConfig {
            threads: Some(4),
            chunk_size: CHUNK,
            in_flight_chunks: 4,
            max_ram_bytes: MAX_RAM,
            stripe_threshold_bytes: (256 * KIB) as u64,
            fast_copy: FastCopyMode::Never,
            ..Default::default()
        },
        Some(store.clone()),
    )
    .unwrap();

    let cases = [
        (TruncFault::ShortBodyVsEntry, Some(STREAM_LEN as u64), true),
        (
            TruncFault::OversizedBodyVsEntry,
            Some(STREAM_LEN as u64),
            true,
        ),
        (TruncFault::ChunkedEarlyEof, Some(STREAM_LEN as u64), true),
        (TruncFault::InflatedContentLength, None, false),
        (
            TruncFault::StripedHeadSizeMismatch,
            Some(STRIPED_LEN as u64),
            true,
        ),
        (
            TruncFault::Striped206ShortBody,
            Some(STRIPED_LEN as u64),
            false,
        ),
        (
            TruncFault::Striped206OversizedBody,
            Some(STRIPED_LEN as u64),
            false,
        ),
        (
            TruncFault::Striped206BadContentRange,
            Some(STRIPED_LEN as u64),
            false,
        ),
    ];

    for (fault, entry_size, expect_size_mismatch) in cases {
        let tag = format!("{fault:?}");
        let key = "sub/nested.dng";
        let fault_injected = AtomicBool::new(false);
        let dst_dir = dir.path().join(&tag);
        let dst_ep = Arc::new(FileEndpoint::from_path(&dst_dir).unwrap());
        let timeout = if matches!(fault, TruncFault::InflatedContentLength) {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(10)
        };

        with_http_server(
            4,
            |req| {
                let etag = hdr("ETag", "\"t1\"");
                match fault {
                    TruncFault::ShortBodyVsEntry => {
                        fault_injected.store(true, Ordering::SeqCst);
                        send_bytes(req, 200, vec![etag], &stream_data[..STREAM_LEN / 2]);
                    }
                    TruncFault::OversizedBodyVsEntry => {
                        fault_injected.store(true, Ordering::SeqCst);
                        let mut over = stream_data.clone();
                        over.extend_from_slice(&[0xaa; 17]);
                        send_bytes(req, 200, vec![etag], &over);
                    }
                    TruncFault::ChunkedEarlyEof => {
                        fault_injected.store(true, Ordering::SeqCst);
                        let half = &stream_data[..STREAM_LEN / 2];
                        send_reader(req, 200, vec![etag], Cursor::new(half), None, 32 * KIB);
                    }
                    TruncFault::InflatedContentLength => {
                        fault_injected.store(true, Ordering::SeqCst);
                        let half = &stream_data[..STREAM_LEN / 2];
                        send_reader(
                            req,
                            200,
                            vec![etag, hdr("Connection", "close")],
                            Cursor::new(half),
                            Some(STREAM_LEN),
                            32 * KIB,
                        );
                    }
                    TruncFault::StripedHeadSizeMismatch => {
                        fault_injected.store(true, Ordering::SeqCst);
                        let hs = vec![etag, hdr("Accept-Ranges", "bytes")];
                        send_bytes(req, 200, hs, &striped_data[..STRIPED_LEN - 1]);
                    }
                    TruncFault::Striped206ShortBody
                    | TruncFault::Striped206OversizedBody
                    | TruncFault::Striped206BadContentRange => {
                        if *req.method() == Method::Head {
                            let hs = vec![etag, hdr("Accept-Ranges", "bytes")];
                            send_bytes(req, 200, hs, &striped_data);
                            return;
                        }
                        let (s, e) = parse_range(&req, STRIPED_LEN).expect("valid Range header");
                        let slice = &striped_data[s..=e];
                        let cr = hdr("Content-Range", format!("bytes {s}-{e}/{STRIPED_LEN}"));
                        if s == 0 {
                            send_bytes(req, 206, vec![etag, cr], slice);
                            return;
                        }
                        fault_injected.store(true, Ordering::SeqCst);
                        match fault {
                            TruncFault::Striped206ShortBody => {
                                send_bytes(req, 206, vec![etag, cr], &slice[..slice.len() / 2]);
                            }
                            TruncFault::Striped206OversizedBody => {
                                let mut over = slice.to_vec();
                                over.push(0xff);
                                send_bytes(req, 206, vec![etag, cr], &over);
                            }
                            TruncFault::Striped206BadContentRange => {
                                let bad = hdr(
                                    "Content-Range",
                                    format!("bytes 0-{}/{STRIPED_LEN}", CHUNK - 1),
                                );
                                send_bytes(req, 206, vec![etag, bad], &striped_data[..CHUNK]);
                            }
                            _ => unreachable!(),
                        }
                    }
                }
            },
            |uri| {
                let src = Arc::new(
                    HttpEndpoint::new(
                        uri.clone(),
                        HttpConfig {
                            timeout,
                            ..Default::default()
                        },
                    )
                    .unwrap(),
                );
                let err = engine
                    .transfer_one(TransferRequest {
                        source: src,
                        destinations: vec![Arc::clone(&dst_ep) as Arc<dyn DestEndpoint>],
                        entry: EntryMeta {
                            key: key.into(),
                            size_bytes: entry_size,
                            etag: Some("\"t1\"".into()),
                            ..Default::default()
                        },
                        transform: Arc::clone(&tx),
                        mode: TransferMode::Copy,
                        sequence: 1,
                        resume: false,
                    })
                    .expect_err(&format!("{tag} must fail"));

                assert!(
                    fault_injected.load(Ordering::SeqCst),
                    "{tag}: fault handler never fired (err={err:?})"
                );
                if expect_size_mismatch {
                    assert!(
                        matches!(err, TransferError::SizeMismatch(_)),
                        "{tag}: expected SizeMismatch, got {err:?}"
                    );
                } else {
                    assert!(
                        matches!(
                            err,
                            TransferError::Io(_, _) | TransferError::SizeMismatch(_)
                        ),
                        "{tag}: expected Io or SizeMismatch, got {err:?}"
                    );
                }
                assert!(err.is_retryable(), "{tag}: expected retryable, got {err:?}");
                assert_no_files(&dst_dir, &tag);
                assert_slabs_released(&engine, MAX_RAM);

                let rec = store
                    .get_transfer(&uri, key, DestEndpoint::uri(&*dst_ep))
                    .unwrap()
                    .unwrap_or_else(|| panic!("{tag}: missing journal failure record"));
                assert_eq!(rec.outcome.status, TransferStatus::Failed, "{tag}");
                assert!(rec.outcome.retryable, "{tag}");
                assert_eq!(rec.blake3, None, "{tag}");
            },
        );
    }
}

#[test]
fn fault_http_bit_flip_rejected_by_blake3() {
    const MAX_RAM: u64 = (4 * MIB) as u64;
    const CHUNK: usize = 128 * KIB;
    let dir = tempdir().unwrap();
    let tx = default_tx();
    let store = SeenStore::open_in_memory().unwrap();
    let engine = TransportEngine::new(
        TransportConfig {
            threads: Some(4),
            chunk_size: CHUNK,
            in_flight_chunks: 4,
            max_ram_bytes: MAX_RAM,
            stripe_threshold_bytes: (512 * KIB) as u64,
            fast_copy: FastCopyMode::Never,
            ..Default::default()
        },
        Some(store.clone()),
    )
    .unwrap();

    let stream_data = make_payload(300 * KIB, 0x5101);
    let stream_hash = blake3_id(&stream_data);
    let striped_data = make_payload(MIB, 0x5102);
    let striped_hash = blake3_id(&striped_data);
    let flip = AtomicBool::new(true);

    with_http_server(
        4,
        |req| match req.url() {
            "/stream.dng" => {
                let mut body = stream_data.clone();
                if flip.load(Ordering::SeqCst) {
                    body[stream_data.len() / 2 + 13] ^= 0x01;
                }
                let hs = vec![
                    hdr("ETag", "\"s1\""),
                    hdr(HEADER_BLAKE3, stream_hash.to_hex()),
                ];
                send_bytes(req, 200, hs, &body);
            }
            "/striped.dng" => {
                let etag = hdr("ETag", "\"p1\"");
                if *req.method() == Method::Head {
                    send_bytes(
                        req,
                        200,
                        vec![etag, hdr("Accept-Ranges", "bytes")],
                        &striped_data,
                    );
                    return;
                }
                let (s, e) = parse_range(&req, striped_data.len()).expect("Range header");
                let mut slice = striped_data[s..=e].to_vec();
                let target = 5 * CHUNK + 77;
                if flip.load(Ordering::SeqCst) && (s..=e).contains(&target) {
                    slice[target - s] ^= 0x80;
                }
                let cr = hdr(
                    "Content-Range",
                    format!("bytes {s}-{e}/{}", striped_data.len()),
                );
                send_bytes(req, 206, vec![etag, cr], &slice);
            }
            _ => send_bytes(req, 404, Vec::new(), b""),
        },
        |uri| {
            let src: Arc<dyn SourceEndpoint> =
                Arc::new(HttpEndpoint::new(uri.clone(), HttpConfig::default()).unwrap());
            let dst_dir = dir.path().join("dst");
            let dst_ep = Arc::new(FileEndpoint::from_path(&dst_dir).unwrap());
            let specs = [
                (
                    EntryMeta {
                        key: "stream.dng".into(),
                        size_bytes: Some(stream_data.len() as u64),
                        etag: Some("\"s1\"".into()),
                        ..Default::default()
                    },
                    stream_hash,
                    stream_data.len(),
                    TransferMethod::Stream,
                ),
                (
                    EntryMeta {
                        key: "striped.dng".into(),
                        size_bytes: Some(striped_data.len() as u64),
                        etag: Some("\"p1\"".into()),
                        blake3: Some(striped_hash),
                        ..Default::default()
                    },
                    striped_hash,
                    striped_data.len(),
                    TransferMethod::Striped,
                ),
            ];

            for (entry, _, _, _) in &specs {
                let err = engine
                    .transfer_one(TransferRequest {
                        source: Arc::clone(&src),
                        destinations: vec![Arc::clone(&dst_ep) as Arc<dyn DestEndpoint>],
                        entry: entry.clone(),
                        transform: Arc::clone(&tx),
                        mode: TransferMode::Copy,
                        sequence: 1,
                        resume: false,
                    })
                    .expect_err("single-bit flip must fail");
                assert!(
                    matches!(err, TransferError::DigestMismatch(_)),
                    "{}: expected DigestMismatch, got {err:?}",
                    entry.key
                );
                assert!(!err.is_retryable(), "DigestMismatch is non-retryable");
                let rec = store
                    .get_transfer(&uri, &entry.key, DestEndpoint::uri(&*dst_ep))
                    .unwrap()
                    .unwrap();
                assert_eq!(rec.outcome.status, TransferStatus::Failed);
                assert!(!rec.outcome.retryable);
            }
            assert_no_files(&dst_dir, "bit_flip_rejected");
            assert_slabs_released(&engine, MAX_RAM);

            // Clearing the 1-bit fault lets both transfers commit bit-accurately.
            flip.store(false, Ordering::SeqCst);
            for (entry, hash, len, method) in &specs {
                let rep = engine
                    .transfer_one(TransferRequest {
                        source: Arc::clone(&src),
                        destinations: vec![Arc::clone(&dst_ep) as Arc<dyn DestEndpoint>],
                        entry: entry.clone(),
                        transform: Arc::clone(&tx),
                        mode: TransferMode::Copy,
                        sequence: 1,
                        resume: true,
                    })
                    .unwrap();
                assert!(rep.is_ok());
                assert_eq!(rep.method, Some(*method));
                assert_eq!(rep.blake3, Some(*hash));
                assert_file_matches(&dst_dir.join(&entry.key), *hash, *len);
            }
            assert_no_staging_files(&dst_dir, "bit_flip_recovered");
        },
    );
}

#[test]
fn fault_http_503_transient_retry_and_resume() {
    // Mudroom surfaces transient HTTP 503 as retryable (caller-driven retry via SeenStore +
    // resume: true) rather than silently retrying inside HttpEndpoint::send.
    const MAX_RAM: u64 = (4 * MIB) as u64;
    const CHUNK: usize = 128 * KIB;
    let dir = tempdir().unwrap();
    let tx = default_tx();
    let store = SeenStore::open(dir.path().join("retry.db")).unwrap();
    let engine = TransportEngine::new(
        TransportConfig {
            threads: Some(4),
            chunk_size: CHUNK,
            in_flight_chunks: 4,
            max_ram_bytes: MAX_RAM,
            stripe_threshold_bytes: (256 * KIB) as u64,
            fast_copy: FastCopyMode::Auto,
            ..Default::default()
        },
        Some(store.clone()),
    )
    .unwrap();

    let small = make_payload(192 * KIB, 0x6101);
    let small_hash = blake3_id(&small);
    let large = make_payload(6 * CHUNK, 0x6102);
    let large_hash = blake3_id(&large);

    let fail_stream_get = AtomicBool::new(true);
    let fail_striped_range = AtomicBool::new(true);
    let range_seq = AtomicUsize::new(0);
    let fail_put = AtomicBool::new(true);
    let uploaded: Mutex<Option<(Vec<u8>, Option<String>)>> = Mutex::new(None);

    with_http_server(
        6,
        |mut req| match (req.method().clone(), req.url().to_owned().as_str()) {
            (Method::Get, "/small.dng") => {
                if fail_stream_get.swap(false, Ordering::SeqCst) {
                    send_bytes(req, 503, Vec::new(), b"busy");
                } else {
                    send_bytes(req, 200, vec![hdr("ETag", "\"sm1\"")], &small);
                }
            }
            (Method::Head, "/large.dng") => {
                let hs = vec![hdr("ETag", "\"lg1\""), hdr("Accept-Ranges", "bytes")];
                send_bytes(req, 200, hs, &large);
            }
            (Method::Get, "/large.dng") => {
                let n = range_seq.fetch_add(1, Ordering::SeqCst);
                if n >= 2 && fail_striped_range.swap(false, Ordering::SeqCst) {
                    send_bytes(req, 503, Vec::new(), b"busy");
                    return;
                }
                let (s, e) = parse_range(&req, large.len()).expect("Range header");
                let cr = hdr("Content-Range", format!("bytes {s}-{e}/{}", large.len()));
                send_bytes(req, 206, vec![hdr("ETag", "\"lg1\""), cr], &large[s..=e]);
            }
            (Method::Head, "/upload.dng") => {
                let guard = uploaded.lock().unwrap();
                match &*guard {
                    None => send_bytes(req, 404, Vec::new(), b""),
                    Some((bytes, digest)) => {
                        let mut hs = Vec::new();
                        if let Some(d) = digest {
                            hs.push(hdr(HEADER_BLAKE3, d));
                        }
                        send_bytes(req, 200, hs, bytes);
                    }
                }
            }
            (Method::Put, "/upload.dng") => {
                let digest = header_value(&req, HEADER_BLAKE3).map(str::to_owned);
                let mut body = Vec::new();
                req.as_reader().read_to_end(&mut body).unwrap();
                if fail_put.swap(false, Ordering::SeqCst) {
                    send_bytes(req, 503, Vec::new(), b"busy");
                } else {
                    *uploaded.lock().unwrap() = Some((body, digest));
                    send_bytes(req, 201, Vec::new(), b"");
                }
            }
            _ => send_bytes(req, 404, Vec::new(), b""),
        },
        |uri| {
            let http_ep = Arc::new(HttpEndpoint::new(uri.clone(), HttpConfig::default()).unwrap());

            // (a) Streamed GET 503 -> retryable Http(503) -> clean retry commits bit-exact.
            let dst_small_dir = dir.path().join("dst_small");
            let dst_small: Arc<dyn DestEndpoint> =
                Arc::new(FileEndpoint::from_path(&dst_small_dir).unwrap());
            let small_entry = EntryMeta {
                key: "small.dng".into(),
                size_bytes: Some(small.len() as u64),
                etag: Some("\"sm1\"".into()),
                ..Default::default()
            };
            let err = engine
                .transfer_one(TransferRequest {
                    source: Arc::clone(&http_ep) as Arc<dyn SourceEndpoint>,
                    destinations: vec![Arc::clone(&dst_small)],
                    entry: small_entry.clone(),
                    transform: Arc::clone(&tx),
                    mode: TransferMode::Copy,
                    sequence: 1,
                    resume: false,
                })
                .expect_err("first streamed GET must fail with 503");
            assert!(matches!(err, TransferError::Http(503, _)), "got {err:?}");
            assert!(err.is_retryable());
            assert_no_files(&dst_small_dir, "503_stream_first");

            let ok = engine
                .transfer_one(TransferRequest {
                    source: Arc::clone(&http_ep) as Arc<dyn SourceEndpoint>,
                    destinations: vec![dst_small],
                    entry: small_entry,
                    transform: Arc::clone(&tx),
                    mode: TransferMode::Copy,
                    sequence: 1,
                    resume: true,
                })
                .unwrap();
            assert_eq!(ok.method, Some(TransferMethod::Stream));
            assert_eq!(ok.blake3, Some(small_hash));
            assert_file_matches(&dst_small_dir.join("small.dng"), small_hash, small.len());

            // (b) Striped Range GET 503 mid-transfer -> retryable journal row -> resume commits.
            let dst_large_dir = dir.path().join("dst_large");
            let dst_large = Arc::new(FileEndpoint::from_path(&dst_large_dir).unwrap());
            let large_entry = EntryMeta {
                key: "large.dng".into(),
                size_bytes: Some(large.len() as u64),
                etag: Some("\"lg1\"".into()),
                ..Default::default()
            };
            let err = engine
                .transfer_one(TransferRequest {
                    source: Arc::clone(&http_ep) as Arc<dyn SourceEndpoint>,
                    destinations: vec![Arc::clone(&dst_large) as Arc<dyn DestEndpoint>],
                    entry: large_entry.clone(),
                    transform: Arc::clone(&tx),
                    mode: TransferMode::Copy,
                    sequence: 1,
                    resume: false,
                })
                .expect_err("first striped transfer must fail on 503 stripe");
            assert!(matches!(err, TransferError::Io(_, true)), "got {err:?}");
            assert!(err.is_retryable());
            assert_no_files(&dst_large_dir, "503_striped_first");
            let rec1 = store
                .get_transfer(&uri, "large.dng", DestEndpoint::uri(&*dst_large))
                .unwrap()
                .unwrap();
            assert_eq!(rec1.outcome.status, TransferStatus::Failed);
            assert!(rec1.outcome.retryable);
            assert_eq!(rec1.attempts, 1);
            assert_eq!(store.list_retryable_transfers().unwrap().len(), 1);

            let ok = engine
                .transfer_one(TransferRequest {
                    source: Arc::clone(&http_ep) as Arc<dyn SourceEndpoint>,
                    destinations: vec![Arc::clone(&dst_large) as Arc<dyn DestEndpoint>],
                    entry: large_entry,
                    transform: Arc::clone(&tx),
                    mode: TransferMode::Copy,
                    sequence: 1,
                    resume: true,
                })
                .unwrap();
            assert_eq!(ok.method, Some(TransferMethod::Striped));
            assert_eq!(ok.blake3, Some(large_hash));
            assert_file_matches(&dst_large_dir.join("large.dng"), large_hash, large.len());
            let rec2 = store
                .get_transfer(&uri, "large.dng", DestEndpoint::uri(&*dst_large))
                .unwrap()
                .unwrap();
            assert_eq!(rec2.outcome.status, TransferStatus::Committed);
            assert_eq!(rec2.attempts, 2);
            assert!(store.list_retryable_transfers().unwrap().is_empty());

            // (c) 1->2 local + HTTP PUT destination 503 -> local commits, HTTP retries on resume.
            let src_dir = dir.path().join("up_src");
            let local_dst_dir = dir.path().join("up_local");
            fs::create_dir_all(&src_dir).unwrap();
            fs::write(src_dir.join("upload.dng"), &small).unwrap();
            let src_ep: Arc<dyn SourceEndpoint> =
                Arc::new(FileEndpoint::from_path(&src_dir).unwrap());
            let local_dst: Arc<dyn DestEndpoint> =
                Arc::new(FileEndpoint::from_path(&local_dst_dir).unwrap());
            let http_dst: Arc<dyn DestEndpoint> = http_ep;

            let r1 = engine
                .transfer_batch(BatchTransferRequest {
                    source: Arc::clone(&src_ep),
                    destinations: vec![Arc::clone(&local_dst), Arc::clone(&http_dst)],
                    entries: None,
                    transform: Arc::clone(&tx),
                    mode: TransferMode::Copy,
                    resume: true,
                })
                .unwrap();
            assert_eq!(r1.files_failed, 1);
            assert_eq!(
                r1.files[0].destinations[0].status,
                TransferStatus::Committed
            );
            assert_eq!(r1.files[0].destinations[1].status, TransferStatus::Failed);
            assert!(r1.files[0].destinations[1].retryable);
            assert_file_matches(&local_dst_dir.join("upload.dng"), small_hash, small.len());
            assert!(uploaded.lock().unwrap().is_none());
            assert_eq!(store.list_retryable_transfers().unwrap().len(), 1);

            let r2 = engine
                .transfer_batch(BatchTransferRequest {
                    source: Arc::clone(&src_ep),
                    destinations: vec![local_dst, http_dst],
                    entries: None,
                    transform: tx,
                    mode: TransferMode::Copy,
                    resume: true,
                })
                .unwrap();
            assert_eq!(r2.files_succeeded, 1);
            assert_eq!(r2.files[0].destinations[0].status, TransferStatus::Skipped);
            assert_eq!(r2.files[0].destinations[0].bytes_written, 0);
            assert_eq!(
                r2.files[0].destinations[1].status,
                TransferStatus::Committed
            );
            let (got_bytes, got_hdr) = uploaded.lock().unwrap().clone().expect("uploaded body");
            assert_eq!(blake3_id(&got_bytes), small_hash);
            assert_eq!(got_hdr, Some(small_hash.to_hex()));
            let up_rec = store
                .get_transfer(src_ep.uri(), "upload.dng", &uri)
                .unwrap()
                .unwrap();
            assert_eq!(up_rec.attempts, 2);
            assert!(store.list_retryable_transfers().unwrap().is_empty());
            assert_no_staging_files(&dst_small_dir, "503_small");
            assert_no_staging_files(&dst_large_dir, "503_large");
            assert_no_staging_files(&local_dst_dir, "503_local");
            assert_slabs_released(&engine, MAX_RAM);
        },
    );
}

#[test]
fn fault_striped_etag_drift_aborts_without_mixed_commit() {
    const MAX_RAM: u64 = (4 * MIB) as u64;
    const CHUNK: usize = 128 * KIB;
    const LEN: usize = 8 * CHUNK;

    let dir = tempdir().unwrap();
    let v1 = make_payload(LEN, 0x7101);
    let v2 = make_payload(LEN, 0x7102);
    let v1_hash = blake3_id(&v1);
    let v2_hash = blake3_id(&v2);
    assert_ne!(v1_hash, v2_hash);

    let tx = default_tx();
    let store = SeenStore::open_in_memory().unwrap();
    let engine = TransportEngine::new(
        TransportConfig {
            threads: Some(4),
            chunk_size: CHUNK,
            in_flight_chunks: 4,
            max_ram_bytes: MAX_RAM,
            stripe_threshold_bytes: (256 * KIB) as u64,
            fast_copy: FastCopyMode::Never,
            ..Default::default()
        },
        Some(store.clone()),
    )
    .unwrap();

    for (tag, return_412) in [("etag_206_v2", false), ("etag_412", true)] {
        let key = "shoot/day1/frame.dng";
        let on_v2 = AtomicBool::new(false);
        let saw_412 = AtomicBool::new(false);
        let range_count = AtomicUsize::new(0);
        let dst_a_dir = dir.path().join(format!("{tag}_a"));
        let dst_b_dir = dir.path().join(format!("{tag}_b"));
        let dst_a = Arc::new(FileEndpoint::from_path(&dst_a_dir).unwrap());
        let dst_b = Arc::new(FileEndpoint::from_path(&dst_b_dir).unwrap());

        with_http_server(
            4,
            |req| {
                let current_v2 = on_v2.load(Ordering::SeqCst);
                if *req.method() == Method::Head {
                    let (et, body) = if current_v2 {
                        ("\"v2\"", &v2)
                    } else {
                        ("\"v1\"", &v1)
                    };
                    send_bytes(
                        req,
                        200,
                        vec![hdr("ETag", et), hdr("Accept-Ranges", "bytes")],
                        body,
                    );
                    return;
                }
                let seq = range_count.fetch_add(1, Ordering::SeqCst);
                if seq >= 2 {
                    on_v2.store(true, Ordering::SeqCst);
                }
                let is_v2 = on_v2.load(Ordering::SeqCst);
                let (et, body) = if is_v2 {
                    ("\"v2\"", &v2)
                } else {
                    ("\"v1\"", &v1)
                };
                if return_412 && header_value(&req, "If-Match").is_some_and(|m| m != et) {
                    saw_412.store(true, Ordering::SeqCst);
                    send_bytes(req, 412, vec![hdr("ETag", et)], b"");
                    return;
                }
                let (s, e) = parse_range(&req, LEN).expect("Range header");
                let cr = hdr("Content-Range", format!("bytes {s}-{e}/{LEN}"));
                send_bytes(req, 206, vec![hdr("ETag", et), cr], &body[s..=e]);
            },
            |uri| {
                let src: Arc<dyn SourceEndpoint> =
                    Arc::new(HttpEndpoint::new(uri.clone(), HttpConfig::default()).unwrap());
                let err = engine
                    .transfer_one(TransferRequest {
                        source: Arc::clone(&src),
                        destinations: vec![
                            Arc::clone(&dst_a) as Arc<dyn DestEndpoint>,
                            Arc::clone(&dst_b) as Arc<dyn DestEndpoint>,
                        ],
                        entry: EntryMeta {
                            key: key.into(),
                            size_bytes: Some(LEN as u64),
                            etag: Some("\"v1\"".into()),
                            ..Default::default()
                        },
                        transform: Arc::clone(&tx),
                        mode: TransferMode::Copy,
                        sequence: 1,
                        resume: false,
                    })
                    .expect_err(&format!("{tag}: ETag drift must abort"));

                assert!(
                    matches!(err, TransferError::EtagChanged(_)),
                    "{tag}: expected EtagChanged, got {err:?}"
                );
                assert_eq!(
                    saw_412.load(Ordering::SeqCst),
                    return_412,
                    "{tag}: expected 412 path={return_412}"
                );
                assert!(err.is_retryable());
                assert_no_files(&dst_a_dir, tag);
                assert_no_files(&dst_b_dir, tag);
                assert_slabs_released(&engine, MAX_RAM);
                for d in [&dst_a, &dst_b] {
                    let rec = store
                        .get_transfer(&uri, key, DestEndpoint::uri(&**d))
                        .unwrap()
                        .unwrap();
                    assert_eq!(rec.outcome.status, TransferStatus::Failed);
                    assert!(rec.outcome.retryable);
                }

                // Retrying against the settled v2 ETag commits pure v2 (never mixed v1/v2).
                let rep = engine
                    .transfer_one(TransferRequest {
                        source: src,
                        destinations: vec![
                            Arc::clone(&dst_a) as Arc<dyn DestEndpoint>,
                            Arc::clone(&dst_b) as Arc<dyn DestEndpoint>,
                        ],
                        entry: EntryMeta {
                            key: key.into(),
                            size_bytes: Some(LEN as u64),
                            etag: Some("\"v2\"".into()),
                            ..Default::default()
                        },
                        transform: Arc::clone(&tx),
                        mode: TransferMode::Copy,
                        sequence: 1,
                        resume: true,
                    })
                    .unwrap();
                assert!(rep.is_ok());
                assert_eq!(rep.method, Some(TransferMethod::Striped));
                assert_eq!(rep.blake3, Some(v2_hash));
                assert_file_matches(&dst_a_dir.join(key), v2_hash, LEN);
                assert_file_matches(&dst_b_dir.join(key), v2_hash, LEN);
                assert_no_staging_files(&dst_a_dir, tag);
                assert_no_staging_files(&dst_b_dir, tag);
            },
        );
    }
}

struct InstrumentedDest {
    inner: FileEndpoint,
    chunk_delay: Duration,
    fail_key: Option<String>,
    fail_armed: AtomicBool,
    opens: AtomicUsize,
    aborts: Arc<AtomicUsize>,
}

impl InstrumentedDest {
    fn new(path: &Path, chunk_delay: Duration, fail_key: Option<&str>) -> Self {
        Self {
            inner: FileEndpoint::from_path(path).unwrap(),
            chunk_delay,
            fail_key: fail_key.map(str::to_owned),
            fail_armed: AtomicBool::new(fail_key.is_some()),
            opens: AtomicUsize::new(0),
            aborts: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl DestEndpoint for InstrumentedDest {
    fn uri(&self) -> &EndpointUri {
        DestEndpoint::uri(&self.inner)
    }
    fn stat(&self, key: &RelPath) -> mudroom_core::Result<Option<EntryMeta>> {
        DestEndpoint::stat(&self.inner, key)
    }
    fn open_staged(&self, hint_key: &RelPath) -> mudroom_core::Result<Box<dyn StagedSink>> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        let fail_on_second_chunk = self.fail_armed.load(Ordering::SeqCst)
            && self.fail_key.as_deref() == Some(hint_key.as_str());
        Ok(Box::new(InstrumentedSink {
            inner: self.inner.open_staged(hint_key)?,
            chunk_delay: self.chunk_delay,
            fail_on_second_chunk,
            chunks_seen: 0,
            aborts: Arc::clone(&self.aborts),
        }))
    }
}

struct InstrumentedSink {
    inner: Box<dyn StagedSink>,
    chunk_delay: Duration,
    fail_on_second_chunk: bool,
    chunks_seen: usize,
    aborts: Arc<AtomicUsize>,
}

impl ByteSink for InstrumentedSink {
    fn write_chunk(&mut self, chunk: &[u8]) -> ImgResult<()> {
        if !self.chunk_delay.is_zero() {
            thread::sleep(self.chunk_delay);
        }
        self.chunks_seen += 1;
        if self.fail_on_second_chunk && self.chunks_seen == 2 {
            return Err(ImgError::IoError {
                io_kind: IoErrorKind::TimedOut,
                message: "injected mid-stream destination timeout".into(),
                offset: Some(self.inner.bytes_written()),
            });
        }
        self.inner.write_chunk(chunk)
    }
    fn finish(&mut self) -> ImgResult<()> {
        self.inner.finish()
    }
}

impl StagedSink for InstrumentedSink {
    fn bytes_written(&self) -> u64 {
        self.inner.bytes_written()
    }
    fn commit(
        self: Box<Self>,
        key: &RelPath,
        expected: u64,
        hash: AssetId,
        col: CollisionPolicy,
    ) -> mudroom_core::Result<CommitOutcome> {
        self.inner.commit(key, expected, hash, col)
    }
    fn abort(self: Box<Self>) {
        self.aborts.fetch_add(1, Ordering::SeqCst);
        self.inner.abort();
    }
}

#[test]
fn fault_fanout_asymmetric_failure_move_safety_and_wal_resume() {
    const MAX_RAM: u64 = (4 * MIB) as u64;
    let dir = tempdir().unwrap();
    let src_dir = dir.path().join("src");
    let dst_a_dir = dir.path().join("dst_a");
    let dst_b_dir = dir.path().join("dst_b");
    let dst_c_dir = dir.path().join("dst_c");
    let db_path = dir.path().join("journal.db");

    fs::create_dir_all(src_dir.join("nested")).unwrap();
    let alpha = make_payload(3 * 256 * KIB, 0x8101);
    let beta = make_payload(2 * 256 * KIB, 0x8102);
    let alpha_hash = blake3_id(&alpha);
    let beta_hash = blake3_id(&beta);
    fs::write(src_dir.join("alpha.dng"), &alpha).unwrap();
    fs::write(src_dir.join("nested/beta.dng"), &beta).unwrap();

    let dst_a = Arc::new(InstrumentedDest::new(&dst_a_dir, Duration::ZERO, None));
    let dst_b = Arc::new(InstrumentedDest::new(
        &dst_b_dir,
        Duration::from_millis(2),
        None,
    ));
    let dst_c = Arc::new(InstrumentedDest::new(
        &dst_c_dir,
        Duration::ZERO,
        Some("alpha.dng"),
    ));
    let cfg = TransportConfig {
        threads: Some(4),
        chunk_size: 256 * KIB,
        in_flight_chunks: 2,
        max_ram_bytes: MAX_RAM,
        ..Default::default()
    };
    let tx = default_tx();
    let src: Arc<dyn SourceEndpoint> = Arc::new(FileEndpoint::from_path(&src_dir).unwrap());
    let dests: Vec<Arc<dyn DestEndpoint>> = vec![
        Arc::clone(&dst_a) as Arc<dyn DestEndpoint>,
        Arc::clone(&dst_b) as Arc<dyn DestEndpoint>,
        Arc::clone(&dst_c) as Arc<dyn DestEndpoint>,
    ];

    // Pass 1: alpha.dng fails mid-stream on C (after chunk 1 is staged); beta.dng succeeds on all 3.
    {
        let store = SeenStore::open(&db_path).unwrap();
        let engine = TransportEngine::new(cfg.clone(), Some(store.clone())).unwrap();
        let rep = engine
            .transfer_batch(BatchTransferRequest {
                source: Arc::clone(&src),
                destinations: dests.clone(),
                entries: None,
                transform: Arc::clone(&tx),
                mode: TransferMode::Move,
                resume: true,
            })
            .unwrap();

        assert_eq!(rep.files_succeeded, 1);
        assert_eq!(rep.files_failed, 1);
        let alpha_rep = &rep.files[0];
        let beta_rep = &rep.files[1];
        assert_eq!(alpha_rep.source_key, "alpha.dng");
        assert!(!alpha_rep.source_removed, "alpha source must stay intact");
        assert_eq!(alpha_rep.destinations[0].status, TransferStatus::Committed);
        assert_eq!(alpha_rep.destinations[1].status, TransferStatus::Committed);
        assert_eq!(alpha_rep.destinations[2].status, TransferStatus::Failed);
        assert!(alpha_rep.destinations[2].retryable);

        assert_eq!(beta_rep.source_key, "nested/beta.dng");
        assert!(beta_rep.source_removed, "fully committed beta may be moved");
        assert!(!src_dir.join("nested/beta.dng").exists());

        assert_file_matches(&src_dir.join("alpha.dng"), alpha_hash, alpha.len());
        assert_file_matches(&dst_a_dir.join("alpha.dng"), alpha_hash, alpha.len());
        assert_file_matches(&dst_b_dir.join("alpha.dng"), alpha_hash, alpha.len());
        assert!(!dst_c_dir.join("alpha.dng").exists());
        assert_eq!(dst_c.aborts.load(Ordering::SeqCst), 1);
        for d in [&dst_a_dir, &dst_b_dir, &dst_c_dir] {
            assert_file_matches(&d.join("nested/beta.dng"), beta_hash, beta.len());
            assert_no_staging_files(d, "fanout_pass1");
        }

        let summary = store.summary().unwrap();
        assert_eq!(summary.committed, 5);
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.retryable_failed, 1);
        assert_slabs_released(&engine, MAX_RAM);
    }

    // Pass 2: reopen WAL journal, heal C, resume Move -> A & B skipped, C commits, source removed.
    dst_c.fail_armed.store(false, Ordering::SeqCst);
    let store = SeenStore::open(&db_path).unwrap();
    let engine = TransportEngine::new(cfg, Some(store.clone())).unwrap();
    let rep = engine
        .transfer_batch(BatchTransferRequest {
            source: src,
            destinations: dests,
            entries: None,
            transform: tx,
            mode: TransferMode::Move,
            resume: true,
        })
        .unwrap();

    assert_eq!(rep.files.len(), 1);
    assert_eq!(rep.files_succeeded, 1);
    let alpha_rep = &rep.files[0];
    assert_eq!(alpha_rep.source_key, "alpha.dng");
    assert_eq!(alpha_rep.destinations[0].status, TransferStatus::Skipped);
    assert_eq!(alpha_rep.destinations[0].bytes_written, 0);
    assert_eq!(alpha_rep.destinations[1].status, TransferStatus::Skipped);
    assert_eq!(alpha_rep.destinations[1].bytes_written, 0);
    assert_eq!(alpha_rep.destinations[2].status, TransferStatus::Committed);
    assert_eq!(alpha_rep.destinations[2].bytes_written, alpha.len() as u64);
    assert!(alpha_rep.source_removed);
    assert_no_files(&src_dir, "fanout_src_after_move");

    assert_eq!(dst_a.opens.load(Ordering::SeqCst), 2, "A must not re-stage");
    assert_eq!(dst_b.opens.load(Ordering::SeqCst), 2, "B must not re-stage");
    assert_eq!(
        dst_c.opens.load(Ordering::SeqCst),
        3,
        "C retries alpha once"
    );
    for d in [&dst_a_dir, &dst_b_dir, &dst_c_dir] {
        assert_file_matches(&d.join("alpha.dng"), alpha_hash, alpha.len());
        assert_file_matches(&d.join("nested/beta.dng"), beta_hash, beta.len());
        assert_no_staging_files(d, "fanout_pass2");
    }
    let summary = store.summary().unwrap();
    assert_eq!(summary.committed, 6);
    assert_eq!(summary.failed, 0);
    assert!(store.list_retryable_transfers().unwrap().is_empty());
    assert_slabs_released(&engine, MAX_RAM);
}

#[test]
fn correctness_multisize_matrix_file_and_http() {
    const CHUNK: usize = 256 * KIB;
    const STRIPE_THRESHOLD: u64 = MIB as u64;
    const MAX_RAM: u64 = (8 * MIB) as u64;

    let specs = [
        ("s0_empty.bin", 0usize, 0x9100u64),
        ("s1_one.bin", 1, 0x9101),
        ("s2_4k.bin", 4 * KIB, 0x9102),
        ("s3_257k.bin", 257 * KIB, 0x9103),
        ("s4_5m.bin", 5 * MIB, 0x9104),
    ];

    let dir = tempdir().unwrap();
    let src_dir = dir.path().join("src");
    fs::create_dir_all(&src_dir).unwrap();

    let mut blobs = BTreeMap::new();
    let mut listing = Vec::new();
    let mut total_bytes = 0u64;
    for (name, len, seed) in specs {
        let bytes = make_payload(len, seed);
        let hash = blake3_id(&bytes);
        fs::write(src_dir.join(name), &bytes).unwrap();
        listing.push(EntryMeta {
            key: name.into(),
            size_bytes: Some(len as u64),
            etag: Some(format!("\"{name}-v1\"")),
            ..Default::default()
        });
        blobs.insert(name.to_owned(), (hash, bytes));
        total_bytes += len as u64;
    }
    let listing_json = serde_json::to_vec(&listing).unwrap();
    let tx = default_tx();
    let mk_engine = |fast_copy, stripe_threshold_bytes| {
        TransportEngine::new(
            TransportConfig {
                threads: Some(4),
                source_concurrency: Some(4),
                chunk_size: CHUNK,
                header_probe_bytes: CHUNK,
                in_flight_chunks: 4,
                max_ram_bytes: MAX_RAM,
                stripe_threshold_bytes,
                fast_copy,
                ..Default::default()
            },
            None,
        )
        .unwrap()
    };

    let verify_batch = |tag: &str, rep: &BatchTransferReport, dst_root: &Path, prefix: &str| {
        assert_eq!(rep.files_succeeded, specs.len(), "{tag}: {rep:?}");
        assert_eq!(rep.files_failed, 0, "{tag}: {rep:?}");
        assert_eq!(rep.total_bytes_read, total_bytes, "{tag}");
        for f in &rep.files {
            let (hash, bytes) = &blobs[&f.source_key];
            assert_eq!(f.bytes_read, bytes.len() as u64, "{tag}/{}", f.source_key);
            assert_eq!(f.blake3, Some(*hash), "{tag}/{}", f.source_key);
            assert_eq!(f.destinations[0].status, TransferStatus::Committed);
            assert_eq!(f.destinations[0].bytes_written, bytes.len() as u64);
            let rel = if prefix.is_empty() {
                PathBuf::from(&f.source_key)
            } else {
                Path::new(prefix).join(&f.source_key)
            };
            assert_file_matches(&dst_root.join(rel), *hash, bytes.len());
        }
        assert_no_staging_files(dst_root, tag);
    };

    // (a) file:// -> file:// across Auto, Always, Never.
    let file_src: Arc<dyn SourceEndpoint> = Arc::new(FileEndpoint::from_path(&src_dir).unwrap());
    for (tag, mode) in [
        ("file_auto", FastCopyMode::Auto),
        ("file_always", FastCopyMode::Always),
        ("file_never", FastCopyMode::Never),
    ] {
        let eng = mk_engine(mode, STRIPE_THRESHOLD);
        let dst_dir = dir.path().join(tag);
        let rep = eng
            .transfer_batch(BatchTransferRequest {
                source: Arc::clone(&file_src),
                destinations: vec![Arc::new(FileEndpoint::from_path(&dst_dir).unwrap())],
                entries: None,
                transform: Arc::clone(&tx),
                mode: TransferMode::Copy,
                resume: false,
            })
            .unwrap();
        verify_batch(tag, &rep, &dst_dir, "");
        match mode {
            FastCopyMode::Always => assert_eq!(rep.stats.kernel_copies, specs.len() as u64),
            FastCopyMode::Auto => assert_eq!(
                rep.stats.kernel_copies + rep.stats.buffered_fallbacks,
                specs.len() as u64
            ),
            FastCopyMode::Never => {
                assert_eq!(rep.stats.kernel_copies, 0);
                assert_eq!(rep.stats.streamed_reads, 4);
                assert_eq!(rep.stats.striped_reads, 1);
                assert_eq!(rep.files[4].method, Some(TransferMethod::Striped));
            }
        }
        assert_slabs_released(&eng, MAX_RAM);
    }

    // (b) file:// -> file:// header-probed template exercising the 256 KiB HeaderRing boundary.
    {
        let eng = mk_engine(FastCopyMode::Auto, STRIPE_THRESHOLD);
        let htx = Arc::new(PathTransform::from_template("{camera}/{stem}.{ext}").unwrap());
        let dst_dir = dir.path().join("file_header_probed");
        let rep = eng
            .transfer_batch(BatchTransferRequest {
                source: file_src,
                destinations: vec![Arc::new(FileEndpoint::from_path(&dst_dir).unwrap())],
                entries: None,
                transform: htx,
                mode: TransferMode::Copy,
                resume: false,
            })
            .unwrap();
        verify_batch("file_header_probed", &rep, &dst_dir, "unknown-camera");
        assert!(rep.files.iter().all(|f| f.header_probed));
        assert_eq!(rep.stats.streamed_reads, specs.len() as u64);
        assert_slabs_released(&eng, MAX_RAM);
    }

    // (c) http:// -> file:// (striped for 5 MiB, and pure single-stream for all sizes).
    let range_reqs = AtomicUsize::new(0);
    with_http_server(
        8,
        |req| {
            if req.url() == "/" {
                send_bytes(
                    req,
                    200,
                    vec![hdr("Content-Type", "application/json")],
                    &listing_json,
                );
                return;
            }
            let key = req.url().trim_start_matches('/');
            let Some((_, bytes)) = blobs.get(key) else {
                send_bytes(req, 404, Vec::new(), b"");
                return;
            };
            let etag = hdr("ETag", format!("\"{key}-v1\""));
            if *req.method() != Method::Head
                && let Some((s, e)) = parse_range(&req, bytes.len())
            {
                range_reqs.fetch_add(1, Ordering::SeqCst);
                let cr = hdr("Content-Range", format!("bytes {s}-{e}/{}", bytes.len()));
                send_bytes(req, 206, vec![etag, cr], &bytes[s..=e]);
            } else {
                send_bytes(req, 200, vec![etag, hdr("Accept-Ranges", "bytes")], bytes);
            }
        },
        |uri| {
            for (tag, threshold, exp_striped, exp_ranges) in [
                ("http_striped", STRIPE_THRESHOLD, 1u64, (5 * MIB) / CHUNK),
                ("http_stream", u64::MAX, 0u64, 0usize),
            ] {
                range_reqs.store(0, Ordering::SeqCst);
                let eng = mk_engine(FastCopyMode::Auto, threshold);
                let dst_dir = dir.path().join(tag);
                let rep = eng
                    .transfer_batch(BatchTransferRequest {
                        source: Arc::new(
                            HttpEndpoint::new(uri.clone(), HttpConfig::default()).unwrap(),
                        ),
                        destinations: vec![Arc::new(FileEndpoint::from_path(&dst_dir).unwrap())],
                        entries: None,
                        transform: Arc::clone(&tx),
                        mode: TransferMode::Copy,
                        resume: false,
                    })
                    .unwrap();
                verify_batch(tag, &rep, &dst_dir, "");
                assert_eq!(rep.stats.striped_reads, exp_striped, "{tag}");
                assert_eq!(
                    rep.stats.streamed_reads,
                    specs.len() as u64 - exp_striped,
                    "{tag}"
                );
                assert_eq!(range_reqs.load(Ordering::SeqCst), exp_ranges, "{tag}");
                assert_slabs_released(&eng, MAX_RAM);
            }
        },
    );
}

#[cfg(feature = "bench")]
#[test]
fn bench_multi_iteration_json_invariants() {
    use mudroom_core::ResourcePreset;
    use mudroom_transport::bench::{BenchConfig, run_bench};
    use serde_json::Value;

    let work = tempdir().unwrap();
    let zero_err = run_bench(&BenchConfig {
        work_dir: Some(work.path().to_path_buf()),
        iterations: 0,
        quick: true,
        transport: TransportConfig::default(),
    })
    .expect_err("iterations=0 must be rejected");
    assert!(matches!(zero_err, TransferError::InvalidConfig(_)));

    let transport = TransportConfig::default();
    let report = run_bench(&BenchConfig {
        work_dir: Some(work.path().to_path_buf()),
        iterations: 2,
        quick: true,
        transport: transport.clone(),
    })
    .expect("quick multi-iteration bench");

    let raw = serde_json::to_string(&report).expect("serialize BenchReport");
    let json: Value = serde_json::from_str(&raw).expect("parse BenchReport JSON");
    assert_eq!(json["iterations"].as_u64(), Some(2));
    assert_eq!(json["quick"].as_bool(), Some(true));
    assert_eq!(
        json["max_ram_bytes"].as_u64(),
        Some(transport.max_ram_bytes)
    );
    assert_eq!(
        json["chunk_size"].as_u64(),
        Some(transport.chunk_size as u64)
    );
    assert!(json["threads"].as_u64().is_some_and(|t| t >= 1));

    let cases = json["cases"].as_array().expect("cases array");
    let expected_names = [
        "small_1to1",
        "large_1to1",
        "large_1to2",
        "preset_quiet",
        "preset_balanced",
        "preset_ludicrous",
        "throttle",
        "http_1to1",
        "http_striped",
    ];
    let got_names: Vec<&str> = cases
        .iter()
        .map(|c| c["name"].as_str().expect("case name"))
        .collect();
    assert_eq!(got_names, expected_names);

    let mut total_reuses = 0u64;
    for case in cases {
        let name = case["name"].as_str().unwrap();
        assert!(case["files"].as_u64().is_some_and(|v| v > 0), "{name}");
        assert!(case["bytes"].as_u64().is_some_and(|v| v > 0), "{name}");
        for field in ["median_ms", "mb_per_s", "files_per_s"] {
            let v = case[field]
                .as_f64()
                .unwrap_or_else(|| panic!("{name}.{field} missing/non-numeric"));
            assert!(v.is_finite() && v > 0.0, "{name}.{field} invalid: {v}");
        }
        let ram_cap = match name {
            "preset_quiet" => ResourcePreset::Quiet.config().max_ram_bytes,
            "preset_balanced" => ResourcePreset::Balanced.config().max_ram_bytes,
            "preset_ludicrous" => ResourcePreset::Ludicrous.config().max_ram_bytes,
            _ => transport.max_ram_bytes,
        };
        let alloc = case["total_allocated_bytes"].as_u64().expect("alloc");
        assert!(alloc <= ram_cap, "{name}: alloc {alloc} > cap {ram_cap}");
        let reuses = case["slab_reuses"].as_u64().expect("slab_reuses");
        total_reuses += reuses;
        match name {
            "throttle" => {
                assert_eq!(case["target_mbps"].as_u64(), Some(50));
                assert!(
                    case["throttle_err_pct"]
                        .as_f64()
                        .is_some_and(f64::is_finite)
                );
                assert_eq!(case["fast_copy_hits"].as_u64(), Some(0));
            }
            "http_1to1" => assert_eq!(case["streamed_reads"].as_u64(), Some(1)),
            "http_striped" => assert_eq!(case["striped_reads"].as_u64(), Some(1)),
            "small_1to1" | "large_1to2" => {
                assert!(reuses > 0, "{name}: expected slab_reuses > 0");
            }
            _ => {}
        }
    }
    assert!(total_reuses > 0, "expected aggregate slab_reuses > 0");
    assert_eq!(
        fs::read_dir(work.path()).unwrap().count(),
        0,
        "run_bench leaked temporary directory entries"
    );
}
