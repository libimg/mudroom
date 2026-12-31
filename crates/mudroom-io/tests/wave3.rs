use std::fs;
use std::io::{self, BufWriter, Cursor, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use libimg_io::{ByteSource, MemorySource};
use mudroom_core::{
    AssetId, CacheTier, CollisionPolicy, CommittedTransfer, DEFAULT_TEMPLATE, EndpointUri,
    EntryMeta, FastCopyMode, IngestFilterMode, LocationId, LocationKind, PathTransform,
    PathTransformConfig, RelPath, ResourcePreset, TransferError, TransferMethod, TransferMode,
    TransferStatus, TransportConfig, WatcherId, WatcherRunState, WatcherSource, WatcherSpec,
    WatcherTriggerMode,
};
use mudroom_io::{
    BatchTransferRequest, CacheFetchOutcome, CacheSourceCandidate, CancellationToken, DestEndpoint,
    EnqueueWalUpload, FileEndpoint, HttpConfig, HttpEndpoint, ListingResult, MultiSourceInput,
    MultiSourceTransferRequest, OpenedStream, ReadThroughMediaCache, STAGING_PREFIX, SeenStore,
    SourceEndpoint, TransferCommitObserver, TransferRequest, TransportEngine, WalUploadQueue,
    Watcher, WatcherDestInput, WatcherMountTracker, WatcherSourceInput, hash_bytes, hash_file,
    is_dest_path_available, run_watcher_spec_once, run_watcher_spec_with_dests,
};
use tempfile::TempDir;
use tiny_http::{Header, Method, Request, Response, Server};

fn payload(len: usize, mut s: u64) -> Vec<u8> {
    let mut out = vec![0u8; len];
    for c in out.chunks_mut(8) {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        c.copy_from_slice(&s.to_le_bytes()[..c.len()]);
    }
    out
}

fn dir_entries(p: &Path) -> Vec<String> {
    if !p.exists() {
        return Vec::new();
    }
    fs::read_dir(p)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

struct BlockingReader {
    data: Cursor<Vec<u8>>,
    block: bool,
    in_read: Arc<AtomicUsize>,
    release: CancellationToken,
}
impl Read for BlockingReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if std::mem::take(&mut self.block) {
            self.in_read.fetch_add(1, Ordering::SeqCst);
            assert!(
                self.release.wait_timeout(Duration::from_secs(10)),
                "bulk release timed out"
            );
        }
        self.data.read(buf)
    }
}

struct SlabSaturatingSource {
    uri: EndpointUri,
    bulk_data: Vec<u8>,
    fg_data: Vec<u8>,
    in_read: Arc<AtomicUsize>,
    release: CancellationToken,
}
impl SourceEndpoint for SlabSaturatingSource {
    fn uri(&self) -> &EndpointUri {
        &self.uri
    }
    fn concurrency(&self) -> usize {
        8
    }
    fn list(&self, _: Option<&str>) -> Result<ListingResult, TransferError> {
        let entries = (0..8)
            .map(|i| EntryMeta {
                key: format!("bulk_{i}.bin"),
                size_bytes: Some(self.bulk_data.len() as u64),
                ..Default::default()
            })
            .collect();
        Ok(ListingResult::Entries {
            entries,
            etag: None,
        })
    }
    fn stat(&self, _: &RelPath) -> Result<Option<EntryMeta>, TransferError> {
        Ok(None)
    }
    fn open_stream(&self, key: &RelPath) -> Result<OpenedStream, TransferError> {
        let is_bulk = key.as_str().starts_with("bulk_");
        let data = if is_bulk {
            self.bulk_data.clone()
        } else {
            self.fg_data.clone()
        };
        let len = data.len() as u64;
        Ok(OpenedStream {
            reader: Box::new(BlockingReader {
                data: Cursor::new(data),
                block: is_bulk,
                in_read: Arc::clone(&self.in_read),
                release: self.release.clone(),
            }),
            meta: EntryMeta {
                key: key.to_string(),
                size_bytes: Some(len),
                ..Default::default()
            },
        })
    }
    fn open_random(&self, _: &RelPath) -> Result<Arc<dyn ByteSource>, TransferError> {
        Ok(Arc::new(MemorySource::from(self.fg_data.clone())))
    }
}

#[test]
fn wave3_ec1_priority_headroom_under_saturated_slab_pool() {
    let dir = TempDir::new().unwrap();
    let dst = Arc::new(FileEndpoint::from_path(dir.path().join("dst")).unwrap());
    let max_ram = 2 << 20;
    let engine = Arc::new(
        TransportEngine::new(
            TransportConfig {
                threads: Some(8),
                source_concurrency: Some(8),
                chunk_size: 256 << 10,
                in_flight_chunks: 2,
                max_ram_bytes: max_ram,
                fast_copy: FastCopyMode::Never,
                stripe_threshold_bytes: 64 << 20,
                ..Default::default()
            },
            None,
        )
        .unwrap(),
    );
    let s0 = engine.slab_stats();
    assert_eq!(s0.total_slabs, 8);
    assert_eq!(s0.reserved_priority_slabs, 2);
    assert!(s0.total_allocated_bytes <= max_ram);

    let in_read = Arc::new(AtomicUsize::new(0));
    let release = CancellationToken::new();
    let fg_data = payload(512 << 10, 0xfeed);
    let fg_hash = hash_bytes(&fg_data);
    let src: Arc<dyn SourceEndpoint> = Arc::new(SlabSaturatingSource {
        uri: EndpointUri::parse("https://mock.invalid/sat").unwrap(),
        bulk_data: payload(256 << 10, 0xbeef),
        fg_data: fg_data.clone(),
        in_read: Arc::clone(&in_read),
        release: release.clone(),
    });
    let tx = Arc::new(PathTransform::from_template(DEFAULT_TEMPLATE).unwrap());

    let (eb, sb, db, txb) = (
        Arc::clone(&engine),
        Arc::clone(&src),
        Arc::clone(&dst),
        Arc::clone(&tx),
    );
    let batch_h = thread::spawn(move || {
        eb.transfer_batch(BatchTransferRequest {
            source: sb,
            destinations: vec![db],
            entries: None,
            transform: txb,
            mode: TransferMode::Copy,
            resume: false,
        })
    });

    // Wait until all 6 bulk slabs (8 total - 2 reserved) are actively held inside read().
    let deadline = Instant::now() + Duration::from_secs(5);
    while in_read.load(Ordering::SeqCst) < 6 {
        assert!(Instant::now() < deadline, "bulk never saturated 6 slabs");
        thread::sleep(Duration::from_millis(2));
    }
    let sat = engine.slab_stats();
    assert_eq!(sat.bulk_in_use, 6);
    assert_eq!(sat.available, 2);

    // Foreground open_random and transfer_one must both finish while bulk stays blocked.
    let t0 = Instant::now();
    let raw = engine
        .open_random(Arc::clone(&src), RelPath::parse("fg.bin").unwrap())
        .unwrap();
    assert_eq!(raw.len(), Some(fg_data.len() as u64));
    let fg_rep = engine
        .transfer_one(TransferRequest {
            source: Arc::clone(&src),
            destinations: vec![dst.clone()],
            entry: EntryMeta {
                key: "fg.bin".into(),
                size_bytes: Some(fg_data.len() as u64),
                ..Default::default()
            },
            transform: tx,
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert!(t0.elapsed() < Duration::from_secs(2));
    assert!(fg_rep.is_ok());
    assert_eq!(fg_rep.blake3, Some(fg_hash));
    assert_eq!(in_read.load(Ordering::SeqCst), 6);
    assert!(engine.slab_stats().acquires_priority >= 1);

    release.cancel();
    let rep = batch_h.join().unwrap().unwrap();
    assert_eq!(rep.files_succeeded, 8);
    assert!(rep.stats.peak_in_use_bytes <= max_ram);
    assert!(rep.stats.total_allocated_bytes <= max_ram);
    assert!(rep.stats.slab_reuses > 0);
    assert_eq!(engine.slab_stats().available, 8);
}

#[test]
fn wave3_ec2_throttling_mbps_iops_and_prompt_cancellation() {
    let dir = TempDir::new().unwrap();
    let tx = Arc::new(PathTransform::from_template(DEFAULT_TEMPLATE).unwrap());

    // (a) Byte-rate throttle: 2 MB at 10 MB/s (~200 ms, 10 ms initial burst).
    let src_a = dir.path().join("src_a");
    fs::create_dir_all(&src_a).unwrap();
    let data_a = payload(2_000_000, 11);
    fs::write(src_a.join("a.bin"), &data_a).unwrap();
    let eng_a = TransportEngine::new(
        TransportConfig {
            threads: Some(2),
            chunk_size: 256 << 10,
            max_ram_bytes: 4 << 20,
            max_mbps: Some(10),
            fast_copy: FastCopyMode::Auto,
            ..Default::default()
        },
        None,
    )
    .unwrap();
    let t0 = Instant::now();
    let rep_a = eng_a
        .transfer_batch(BatchTransferRequest {
            source: Arc::new(FileEndpoint::from_path(&src_a).unwrap()),
            destinations: vec![Arc::new(
                FileEndpoint::from_path(dir.path().join("dst_a")).unwrap(),
            )],
            entries: None,
            transform: Arc::clone(&tx),
            mode: TransferMode::Copy,
            resume: false,
        })
        .unwrap();
    let dt_a = t0.elapsed();
    assert!(dt_a >= Duration::from_millis(165), "too fast: {dt_a:?}");
    assert!(dt_a <= Duration::from_secs(3), "too slow: {dt_a:?}");
    assert_eq!(rep_a.files_succeeded, 1);
    assert_eq!(rep_a.files[0].blake3, Some(hash_bytes(&data_a)));
    assert_eq!(rep_a.stats.kernel_copies, 0);
    assert_eq!(rep_a.stats.streamed_reads, 1);
    assert_eq!(rep_a.stats.bytes_granted, 2_000_000);
    assert!(rep_a.stats.rate_waits > 0);
    assert!(rep_a.stats.rate_wait_ns > 0);
    assert!(eng_a.rate_stats().waits >= rep_a.stats.rate_waits);

    // (b) IOPS throttle: 6 x 64 KiB chunks at 20 IOPS (burst=1 -> >= ~250 ms).
    let src_b = dir.path().join("src_b");
    fs::create_dir_all(&src_b).unwrap();
    fs::write(src_b.join("b.bin"), payload(6 * 64 * 1024, 22)).unwrap();
    let eng_b = TransportEngine::new(
        TransportConfig {
            threads: Some(1),
            chunk_size: 64 << 10,
            max_ram_bytes: 1 << 20,
            max_iops: Some(20),
            ..Default::default()
        },
        None,
    )
    .unwrap();
    let t0 = Instant::now();
    let rep_b = eng_b
        .transfer_batch(BatchTransferRequest {
            source: Arc::new(FileEndpoint::from_path(&src_b).unwrap()),
            destinations: vec![Arc::new(
                FileEndpoint::from_path(dir.path().join("dst_b")).unwrap(),
            )],
            entries: None,
            transform: Arc::clone(&tx),
            mode: TransferMode::Copy,
            resume: false,
        })
        .unwrap();
    let dt_b = t0.elapsed();
    assert!(dt_b >= Duration::from_millis(200), "too fast: {dt_b:?}");
    assert!(rep_b.stats.ops_granted >= 6);
    assert!(rep_b.stats.rate_waits >= 4);

    // (c) Prompt cancellation of a 16 MiB transfer throttled at 1 MB/s (no busy-spin, clean dest).
    let src_c = dir.path().join("src_c");
    let dst_c = dir.path().join("dst_c");
    fs::create_dir_all(&src_c).unwrap();
    fs::write(src_c.join("c.bin"), payload(16 << 20, 33)).unwrap();
    let eng_c = TransportEngine::new(
        TransportConfig {
            threads: Some(2),
            chunk_size: 256 << 10,
            max_ram_bytes: 4 << 20,
            max_mbps: Some(1),
            ..Default::default()
        },
        None,
    )
    .unwrap();
    let tok = eng_c.cancel_token();
    let killer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        tok.cancel();
    });
    let t0 = Instant::now();
    let err = eng_c
        .transfer_batch(BatchTransferRequest {
            source: Arc::new(FileEndpoint::from_path(&src_c).unwrap()),
            destinations: vec![Arc::new(FileEndpoint::from_path(&dst_c).unwrap())],
            entries: None,
            transform: Arc::clone(&tx),
            mode: TransferMode::Copy,
            resume: false,
        })
        .unwrap_err();
    let dt_c = t0.elapsed();
    killer.join().unwrap();
    assert!(matches!(err, TransferError::Cancelled(_)), "{err:?}");
    assert!(dt_c < Duration::from_secs(2), "cancel slow: {dt_c:?}");
    assert!(eng_c.rate_stats().waits < 200, "unexpected busy-spin");
    assert!(dir_entries(&dst_c).is_empty(), "leftover staged files");

    let src_ep = Arc::new(FileEndpoint::from_path(&src_c).unwrap());
    assert!(matches!(
        eng_c.open_random(src_ep.clone(), RelPath::parse("c.bin").unwrap()),
        Err(TransferError::Cancelled(_))
    ));
    assert!(matches!(
        eng_c.transfer_one(TransferRequest {
            source: src_ep,
            destinations: vec![Arc::new(FileEndpoint::from_path(&dst_c).unwrap())],
            entry: EntryMeta::new("c.bin"),
            transform: tx,
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        }),
        Err(TransferError::Cancelled(_))
    ));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DriftMode {
    None,
    Mid412,
    Mid206NewEtag,
    HeadV2,
    NoRange,
}

fn hdr(k: &str, v: impl AsRef<[u8]>) -> Header {
    Header::from_bytes(k, v.as_ref()).unwrap()
}

fn parse_range(req: &Request, len: usize) -> Option<(usize, usize)> {
    let h = req.headers().iter().find(|h| h.field.equiv("Range"))?;
    let (a, b) = h.value.as_str().strip_prefix("bytes=")?.split_once('-')?;
    let s: usize = a.parse().ok()?;
    let e: usize = b.parse::<usize>().ok()?.min(len.checked_sub(1)?);
    (s <= e).then_some((s, e))
}

fn with_range_server<T>(
    data: &[u8],
    mode: DriftMode,
    f: impl FnOnce(EndpointUri, &AtomicUsize) -> T,
) -> T {
    let srv = Server::http("127.0.0.1:0").unwrap();
    let uri =
        EndpointUri::parse(&format!("http://{}", srv.server_addr().to_ip().unwrap())).unwrap();
    let stop = CancellationToken::new();
    let range_reqs = AtomicUsize::new(0);
    thread::scope(|sc| {
        for _ in 0..4 {
            sc.spawn(|| {
                while !stop.is_cancelled() {
                    let Ok(Some(req)) = srv.recv_timeout(Duration::from_millis(10)) else {
                        continue;
                    };
                    let ver = req.http_version().clone();
                    let head = *req.method() == Method::Head;
                    let (code, sl, hs): (u16, &[u8], Vec<Header>) = if head {
                        let et = if mode == DriftMode::HeadV2 {
                            "\"v2\""
                        } else {
                            "\"v1\""
                        };
                        let ar = if mode == DriftMode::NoRange {
                            "none"
                        } else {
                            "bytes"
                        };
                        (200, data, vec![hdr("ETag", et), hdr("Accept-Ranges", ar)])
                    } else if mode != DriftMode::NoRange
                        && let Some((s, e)) = parse_range(&req, data.len())
                    {
                        let idx = range_reqs.fetch_add(1, Ordering::SeqCst);
                        if mode == DriftMode::Mid412 && idx >= 2 {
                            (412, &[], vec![hdr("ETag", "\"v2\"")])
                        } else {
                            let et = if mode == DriftMode::Mid206NewEtag && idx >= 2 {
                                "\"v2\""
                            } else {
                                "\"v1\""
                            };
                            let cr = format!("bytes {s}-{e}/{}", data.len());
                            (
                                206,
                                &data[s..=e],
                                vec![hdr("ETag", et), hdr("Content-Range", cr)],
                            )
                        }
                    } else {
                        (200, data, vec![hdr("ETag", "\"v1\"")])
                    };
                    let r = Response::new(code.into(), hs, Cursor::new(sl), Some(sl.len()), None)
                        .with_chunked_threshold(usize::MAX);
                    let cap = if head { 512 } else { sl.len() + 512 };
                    let mut w = BufWriter::with_capacity(cap, req.into_writer());
                    let _ = r
                        .raw_print(&mut w, ver, &[], head, None)
                        .and_then(|()| w.flush());
                }
            });
        }
        let out = f(uri, &range_reqs);
        stop.cancel();
        (0..4).for_each(|_| srv.unblock());
        out
    })
}

#[test]
fn wave3_ec3_striped_http_range_etag_drift_and_file_striping() {
    let dir = TempDir::new().unwrap();
    let data = payload(1 << 20, 0x1234);
    let expected = hash_bytes(&data);
    let tx = Arc::new(PathTransform::from_template(DEFAULT_TEMPLATE).unwrap());
    let store = SeenStore::open_in_memory().unwrap();
    let cfg = TransportConfig {
        threads: Some(4),
        chunk_size: 128 << 10,
        in_flight_chunks: 4,
        max_ram_bytes: 2 << 20,
        stripe_threshold_bytes: 256 << 10,
        fast_copy: FastCopyMode::Never,
        ..Default::default()
    };
    let engine = TransportEngine::new(cfg, Some(store.clone())).unwrap();
    let entry = EntryMeta {
        key: "big.dng".into(),
        size_bytes: Some(data.len() as u64),
        etag: Some("\"v1\"".into()),
        ..Default::default()
    };

    // (a) Happy-path striped HTTP Range.
    with_range_server(&data, DriftMode::None, |uri, reqs| {
        let dst = dir.path().join("http_ok");
        let rep = engine
            .transfer_batch(BatchTransferRequest {
                source: Arc::new(HttpEndpoint::new(uri, HttpConfig::default()).unwrap()),
                destinations: vec![Arc::new(FileEndpoint::from_path(&dst).unwrap())],
                entries: Some(vec![entry.clone()]),
                transform: Arc::clone(&tx),
                mode: TransferMode::Copy,
                resume: false,
            })
            .unwrap();
        assert_eq!(rep.files_succeeded, 1);
        assert_eq!(rep.files[0].method, Some(TransferMethod::Striped));
        assert_eq!(rep.files[0].blake3, Some(expected));
        assert_eq!(rep.stats.striped_reads, 1);
        assert!(rep.stats.slab_reuses > 0);
        assert_eq!(reqs.load(Ordering::SeqCst), 8);
        assert_eq!(hash_file(&dst.join("big.dng")).unwrap().0, expected);
    });

    // (b, c, d) Mid-transfer 412, mid-transfer 206 new ETag, and pre-transfer HEAD ETag drift.
    for (tag, mode, expect_rec) in [
        ("mid412", DriftMode::Mid412, true),
        ("mid206", DriftMode::Mid206NewEtag, true),
        ("headv2", DriftMode::HeadV2, false),
    ] {
        with_range_server(&data, mode, |uri, _| {
            let dst = dir.path().join(tag);
            let dst_ep = Arc::new(FileEndpoint::from_path(&dst).unwrap());
            let err = engine
                .transfer_one(TransferRequest {
                    source: Arc::new(
                        HttpEndpoint::new(uri.clone(), HttpConfig::default()).unwrap(),
                    ),
                    destinations: vec![dst_ep.clone()],
                    entry: entry.clone(),
                    transform: Arc::clone(&tx),
                    mode: TransferMode::Copy,
                    sequence: 1,
                    resume: false,
                })
                .unwrap_err();
            assert!(
                matches!(err, TransferError::EtagChanged(_)),
                "{tag}: {err:?}"
            );
            assert!(dir_entries(&dst).is_empty(), "{tag}: leftover files");
            if expect_rec {
                let rec = store
                    .get_transfer(&uri, "big.dng", SourceEndpoint::uri(&*dst_ep))
                    .unwrap()
                    .unwrap();
                assert_eq!(rec.outcome.status, TransferStatus::Failed);
                assert!(rec.outcome.retryable);
            }
        });
    }

    // (e) Accept-Ranges: none falls back cleanly to Stream.
    with_range_server(&data, DriftMode::NoRange, |uri, reqs| {
        let dst = dir.path().join("no_range");
        let rep = engine
            .transfer_one(TransferRequest {
                source: Arc::new(HttpEndpoint::new(uri, HttpConfig::default()).unwrap()),
                destinations: vec![Arc::new(FileEndpoint::from_path(&dst).unwrap())],
                entry: entry.clone(),
                transform: Arc::clone(&tx),
                mode: TransferMode::Copy,
                sequence: 1,
                resume: false,
            })
            .unwrap();
        assert_eq!(rep.method, Some(TransferMethod::Stream));
        assert_eq!(rep.blake3, Some(expected));
        assert_eq!(reqs.load(Ordering::SeqCst), 0);
    });

    // (f) Local file:// 1->1 stripes when >= threshold; 1->2 uses parallel MultiSink.
    let fsrc = dir.path().join("fsrc");
    fs::create_dir_all(&fsrc).unwrap();
    fs::write(fsrc.join("big.dng"), &data).unwrap();
    let fdst1 = dir.path().join("fdst1");
    let r1 = engine
        .transfer_one(TransferRequest {
            source: Arc::new(FileEndpoint::from_path(&fsrc).unwrap()),
            destinations: vec![Arc::new(FileEndpoint::from_path(&fdst1).unwrap())],
            entry: EntryMeta {
                key: "big.dng".into(),
                size_bytes: Some(data.len() as u64),
                ..Default::default()
            },
            transform: Arc::clone(&tx),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert_eq!(r1.method, Some(TransferMethod::Striped));
    assert_eq!(r1.blake3, Some(expected));

    let (fdst2, fdst3) = (dir.path().join("fdst2"), dir.path().join("fdst3"));
    let r2 = engine
        .transfer_batch(BatchTransferRequest {
            source: Arc::new(FileEndpoint::from_path(&fsrc).unwrap()),
            destinations: vec![
                Arc::new(FileEndpoint::from_path(&fdst2).unwrap()),
                Arc::new(FileEndpoint::from_path(&fdst3).unwrap()),
            ],
            entries: None,
            transform: Arc::clone(&tx),
            mode: TransferMode::Copy,
            resume: false,
        })
        .unwrap();
    assert_eq!(r2.files[0].method, Some(TransferMethod::Stream));
    assert_eq!(hash_file(&fdst2.join("big.dng")).unwrap().0, expected);
    assert_eq!(hash_file(&fdst3.join("big.dng")).unwrap().0, expected);

    // (g) Local file:// striped size drift fails closed and cleans up staging.
    let fdst_drift = dir.path().join("fdst_drift");
    let err = engine
        .transfer_one(TransferRequest {
            source: Arc::new(FileEndpoint::from_path(&fsrc).unwrap()),
            destinations: vec![Arc::new(FileEndpoint::from_path(&fdst_drift).unwrap())],
            entry: EntryMeta {
                key: "big.dng".into(),
                size_bytes: Some(data.len() as u64 + 1024),
                ..Default::default()
            },
            transform: tx,
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap_err();
    assert!(matches!(err, TransferError::SizeMismatch(_)), "{err:?}");
    assert!(dir_entries(&fdst_drift).is_empty());
}

#[test]
fn wave3_ec4_copy_file_fast_safety_fallback_and_always() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    fs::create_dir_all(&src).unwrap();
    let data = payload(512 << 10, 0x9999);
    let expected = hash_bytes(&data);
    fs::write(src.join("a.dng"), &data).unwrap();
    fs::write(src.join("empty.bin"), b"").unwrap();
    let tx = Arc::new(PathTransform::from_template(DEFAULT_TEMPLATE).unwrap());
    let mk_eng = |fast_copy, max_mbps| {
        TransportEngine::new(
            TransportConfig {
                threads: Some(2),
                chunk_size: 256 << 10,
                max_ram_bytes: 4 << 20,
                fast_copy,
                max_mbps,
                ..Default::default()
            },
            None,
        )
        .unwrap()
    };
    let auto = mk_eng(FastCopyMode::Auto, None);
    let always = mk_eng(FastCopyMode::Always, None);

    // (a) Same-FS 1->1 Auto and Always (including 0-byte file, no double-counted bytes_granted).
    for (tag, eng) in [("auto", &auto), ("always", &always)] {
        let dst = dir.path().join(tag);
        let rep = eng
            .transfer_batch(BatchTransferRequest {
                source: Arc::new(FileEndpoint::from_path(&src).unwrap()),
                destinations: vec![Arc::new(FileEndpoint::from_path(&dst).unwrap())],
                entries: None,
                transform: Arc::clone(&tx),
                mode: TransferMode::Copy,
                resume: false,
            })
            .unwrap();
        assert_eq!(rep.files_succeeded, 2, "{tag}: {rep:?}");
        assert_eq!(rep.stats.kernel_copies, 2);
        assert_eq!(rep.stats.bytes_granted, data.len() as u64);
        assert_eq!(hash_file(&dst.join("a.dng")).unwrap().0, expected);
        assert_eq!(hash_file(&dst.join("empty.bin")).unwrap().1, 0);
    }

    // (b) Move self-delete guard (P0.1) under FastCopyMode::Always (same dir + symlink alias).
    for col in [CollisionPolicy::SkipIfSameHash, CollisionPolicy::Overwrite] {
        let c_tx = Arc::new(
            PathTransform::compile(PathTransformConfig {
                collision: col,
                ..Default::default()
            })
            .unwrap(),
        );
        let rep = always
            .transfer_one(TransferRequest {
                source: Arc::new(FileEndpoint::from_path(&src).unwrap()),
                destinations: vec![Arc::new(FileEndpoint::from_path(&src).unwrap())],
                entry: EntryMeta::new("a.dng"),
                transform: c_tx,
                mode: TransferMode::Move,
                sequence: 1,
                resume: false,
            })
            .unwrap();
        assert!(rep.is_ok());
        assert!(!rep.source_removed, "self-delete guard failed for {col:?}");
        assert_eq!(rep.method, Some(TransferMethod::KernelCopy));
        assert_eq!(hash_file(&src.join("a.dng")).unwrap().0, expected);
        assert!(
            !dir_entries(&src)
                .iter()
                .any(|n| n.starts_with(STAGING_PREFIX))
        );
    }
    #[cfg(unix)]
    {
        let alias = dir.path().join("src_alias");
        std::os::unix::fs::symlink(&src, &alias).unwrap();
        let rep = always
            .transfer_one(TransferRequest {
                source: Arc::new(FileEndpoint::from_path(&src).unwrap()),
                destinations: vec![Arc::new(FileEndpoint::from_path(&alias).unwrap())],
                entry: EntryMeta::new("a.dng"),
                transform: Arc::clone(&tx),
                mode: TransferMode::Move,
                sequence: 1,
                resume: false,
            })
            .unwrap();
        assert!(!rep.source_removed);
        assert_eq!(hash_file(&src.join("a.dng")).unwrap().0, expected);
    }

    // (c) Move to distinct path with Always removes source.
    let mv_src = dir.path().join("mv_src");
    let mv_dst = dir.path().join("mv_dst");
    fs::create_dir_all(&mv_src).unwrap();
    fs::write(mv_src.join("m.dng"), &data).unwrap();
    let mv = always
        .transfer_one(TransferRequest {
            source: Arc::new(FileEndpoint::from_path(&mv_src).unwrap()),
            destinations: vec![Arc::new(FileEndpoint::from_path(&mv_dst).unwrap())],
            entry: EntryMeta::new("m.dng"),
            transform: Arc::clone(&tx),
            mode: TransferMode::Move,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert!(mv.source_removed);
    assert!(!mv_src.join("m.dng").exists());
    assert_eq!(hash_file(&mv_dst.join("m.dng")).unwrap().0, expected);

    // (d) 1->2 fanout: Auto falls back to Stream; Always fails explicitly.
    let (f1, f2) = (dir.path().join("f1"), dir.path().join("f2"));
    let err = always
        .transfer_one(TransferRequest {
            source: Arc::new(FileEndpoint::from_path(&src).unwrap()),
            destinations: vec![
                Arc::new(FileEndpoint::from_path(&f1).unwrap()),
                Arc::new(FileEndpoint::from_path(&f2).unwrap()),
            ],
            entry: EntryMeta::new("a.dng"),
            transform: Arc::clone(&tx),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap_err();
    assert!(matches!(err, TransferError::Unsupported(_)), "{err:?}");
    assert!(dir_entries(&f1).is_empty() && dir_entries(&f2).is_empty());
    let fan = auto
        .transfer_one(TransferRequest {
            source: Arc::new(FileEndpoint::from_path(&src).unwrap()),
            destinations: vec![
                Arc::new(FileEndpoint::from_path(&f1).unwrap()),
                Arc::new(FileEndpoint::from_path(&f2).unwrap()),
            ],
            entry: EntryMeta::new("a.dng"),
            transform: Arc::clone(&tx),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert_eq!(fan.method, Some(TransferMethod::Stream));
    assert_eq!(hash_file(&f1.join("a.dng")).unwrap().0, expected);
    assert_eq!(hash_file(&f2.join("a.dng")).unwrap().0, expected);

    // (e) Non-local HTTP source with Always fails explicitly.
    let http_ep = HttpEndpoint::new(
        EndpointUri::parse("http://127.0.0.1:1").unwrap(),
        HttpConfig::default(),
    )
    .unwrap();
    let err = always
        .transfer_one(TransferRequest {
            source: Arc::new(http_ep),
            destinations: vec![Arc::new(
                FileEndpoint::from_path(dir.path().join("h")).unwrap(),
            )],
            entry: EntryMeta::new("a.dng"),
            transform: Arc::clone(&tx),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap_err();
    assert!(matches!(err, TransferError::Unsupported(_)), "{err:?}");

    // (f) Rate-limited Always fails explicitly.
    let always_throttled = mk_eng(FastCopyMode::Always, Some(100));
    let err = always_throttled
        .transfer_one(TransferRequest {
            source: Arc::new(FileEndpoint::from_path(&src).unwrap()),
            destinations: vec![Arc::new(
                FileEndpoint::from_path(dir.path().join("th")).unwrap(),
            )],
            entry: EntryMeta::new("a.dng"),
            transform: Arc::clone(&tx),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap_err();
    assert!(matches!(err, TransferError::Unsupported(_)), "{err:?}");

    // (g) Cross-FS (/dev/shm <-> /tmp) when on distinct devices.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let shm = Path::new("/dev/shm");
        if let (Ok(sm), Ok(dm)) = (fs::metadata(shm), fs::metadata(dir.path()))
            && sm.dev() != dm.dev()
            && let Ok(xdir) = TempDir::new_in(shm)
        {
            let xdst = xdir.path().join("dst");
            let err = always
                .transfer_one(TransferRequest {
                    source: Arc::new(FileEndpoint::from_path(&src).unwrap()),
                    destinations: vec![Arc::new(FileEndpoint::from_path(&xdst).unwrap())],
                    entry: EntryMeta::new("a.dng"),
                    transform: Arc::clone(&tx),
                    mode: TransferMode::Copy,
                    sequence: 1,
                    resume: false,
                })
                .unwrap_err();
            assert!(matches!(err, TransferError::Unsupported(_)), "{err:?}");
            assert!(dir_entries(&xdst).is_empty());

            let rep = auto
                .transfer_one(TransferRequest {
                    source: Arc::new(FileEndpoint::from_path(&src).unwrap()),
                    destinations: vec![Arc::new(FileEndpoint::from_path(&xdst).unwrap())],
                    entry: EntryMeta::new("a.dng"),
                    transform: Arc::clone(&tx),
                    mode: TransferMode::Copy,
                    sequence: 1,
                    resume: false,
                })
                .unwrap();
            assert_eq!(rep.method, Some(TransferMethod::Stream));
            assert_eq!(hash_file(&xdst.join("a.dng")).unwrap().0, expected);
        }
    }

    // (h) Header-probed template: Auto uses stream_header_then_tee; Always uses KernelCopy.
    let htx = Arc::new(PathTransform::from_template("{camera}/{stem}.{ext}").unwrap());
    for (tag, eng, exp_m) in [
        ("hdr_auto", &auto, TransferMethod::Stream),
        ("hdr_always", &always, TransferMethod::KernelCopy),
    ] {
        let dst = dir.path().join(tag);
        let rep = eng
            .transfer_one(TransferRequest {
                source: Arc::new(FileEndpoint::from_path(&src).unwrap()),
                destinations: vec![Arc::new(FileEndpoint::from_path(&dst).unwrap())],
                entry: EntryMeta::new("a.dng"),
                transform: Arc::clone(&htx),
                mode: TransferMode::Copy,
                sequence: 1,
                resume: false,
            })
            .unwrap();
        assert!(rep.header_probed);
        assert_eq!(rep.method, Some(exp_m));
        assert_eq!(
            hash_file(&dst.join("unknown-camera/a.dng")).unwrap().0,
            expected
        );
    }

    // (i) DigestMismatch on fast-copy fails closed and removes staged file.
    let bad_dst = dir.path().join("bad_hash");
    let err = auto
        .transfer_one(TransferRequest {
            source: Arc::new(FileEndpoint::from_path(&src).unwrap()),
            destinations: vec![Arc::new(FileEndpoint::from_path(&bad_dst).unwrap())],
            entry: EntryMeta {
                key: "a.dng".into(),
                blake3: Some(AssetId::from_bytes([0; 32])),
                ..Default::default()
            },
            transform: tx,
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap_err();
    assert!(matches!(err, TransferError::DigestMismatch(_)), "{err:?}");
    assert!(dir_entries(&bad_dst).is_empty());
}

#[test]
fn wave2c_mn_ingest_cross_source_blake3_dedup_and_move_safety() {
    use std::sync::Mutex;

    struct RecordingObserver(Mutex<Vec<CommittedTransfer>>);
    impl TransferCommitObserver for RecordingObserver {
        fn on_transfer_committed(&self, commit: &CommittedTransfer) {
            self.0.lock().unwrap().push(commit.clone());
        }
    }

    let dir = TempDir::new().unwrap();
    let card_a = dir.path().join("card_a");
    let card_b = dir.path().join("card_b");
    let dst1 = dir.path().join("nvme");
    let dst2 = dir.path().join("nas");
    fs::create_dir_all(&card_a).unwrap();
    fs::create_dir_all(&card_b).unwrap();

    let bytes_x = b"CANON-CR3-IDENTICAL-PAYLOAD-0001";
    let bytes_y = b"CANON-CR3-UNIQUE-PAYLOAD-B--0002";
    // Same byte length as bytes_x, different bytes (proves size bucket never falsely dedups).
    let bytes_z = b"CANON-CR3-DIFF-HASH-SAME-LN-0003";
    assert_eq!(bytes_x.len(), bytes_z.len());

    fs::write(card_a.join("IMG_001.DNG"), bytes_x).unwrap();
    fs::write(card_b.join("BACKUP_001.DNG"), bytes_x).unwrap();
    fs::write(card_b.join("IMG_002.DNG"), bytes_y).unwrap();
    fs::write(card_b.join("SAME_LEN.DNG"), bytes_z).unwrap();

    let db = dir.path().join("seen.db");
    let store = SeenStore::open(&db).unwrap();
    let obs = Arc::new(RecordingObserver(Mutex::new(Vec::new())));
    let eng = TransportEngine::new(TransportConfig::default(), Some(store))
        .unwrap()
        .with_commit_observer(obs.clone());
    let tx = Arc::new(PathTransform::compile(PathTransformConfig::default()).unwrap());

    let rep = eng
        .transfer_multi_source(MultiSourceTransferRequest {
            sources: vec![
                MultiSourceInput {
                    source: Arc::new(FileEndpoint::from_path(&card_a).unwrap()),
                    entries: None,
                },
                MultiSourceInput {
                    source: Arc::new(FileEndpoint::from_path(&card_b).unwrap()),
                    entries: None,
                },
            ],
            destinations: vec![
                Arc::new(FileEndpoint::from_path(&dst1).unwrap()),
                Arc::new(FileEndpoint::from_path(&dst2).unwrap()),
            ],
            transform: Arc::clone(&tx),
            mode: TransferMode::Copy,
            resume: false,
        })
        .unwrap();

    assert_eq!(rep.sources_scanned, 2);
    assert_eq!(rep.files_succeeded, 4);
    assert_eq!(rep.files_failed, 0);
    assert_eq!(rep.unique_blobs_transferred, 3);
    assert_eq!(rep.deduped_duplicates, 1);
    let expected_written = 2 * (bytes_x.len() + bytes_y.len() + bytes_z.len()) as u64;
    assert_eq!(rep.total_dest_bytes_written, expected_written);

    // Duplicate filename BACKUP_001.DNG was NOT written to destinations.
    assert!(dst1.join("IMG_001.DNG").is_file());
    assert!(dst2.join("IMG_001.DNG").is_file());
    assert!(!dst1.join("BACKUP_001.DNG").exists());
    assert!(!dst2.join("BACKUP_001.DNG").exists());
    assert!(dst1.join("SAME_LEN.DNG").is_file());

    // Observer notified for BOTH primary and deduplicated source so LocationBindings emit for both.
    let commits = obs.0.lock().unwrap();
    assert_eq!(commits.len(), 4);
    assert!(
        commits
            .iter()
            .any(|c| c.source_key.as_str() == "IMG_001.DNG")
    );
    assert!(
        commits
            .iter()
            .any(|c| c.source_key.as_str() == "BACKUP_001.DNG")
    );
    drop(commits);

    // Move safety: if one destination fails collision=fail, NEITHER primary nor duplicate is deleted.
    let dst_ok = dir.path().join("mv_ok");
    let dst_fail = dir.path().join("mv_fail");
    fs::create_dir_all(&dst_fail).unwrap();
    fs::write(dst_fail.join("IMG_001.DNG"), b"preexisting-conflict").unwrap();
    fs::write(dst_fail.join("BACKUP_001.DNG"), b"preexisting-conflict").unwrap();
    let fail_tx = Arc::new(
        PathTransform::compile(PathTransformConfig {
            collision: CollisionPolicy::Fail,
            ..Default::default()
        })
        .unwrap(),
    );
    let mv_fail = eng
        .transfer_multi_source(MultiSourceTransferRequest {
            sources: vec![
                MultiSourceInput {
                    source: Arc::new(FileEndpoint::from_path(&card_a).unwrap()),
                    entries: None,
                },
                MultiSourceInput {
                    source: Arc::new(FileEndpoint::from_path(&card_b).unwrap()),
                    entries: None,
                },
            ],
            destinations: vec![
                Arc::new(FileEndpoint::from_path(&dst_ok).unwrap()),
                Arc::new(FileEndpoint::from_path(&dst_fail).unwrap()),
            ],
            transform: fail_tx,
            mode: TransferMode::Move,
            resume: false,
        })
        .unwrap();
    assert!(mv_fail.files_failed >= 1);
    assert!(card_a.join("IMG_001.DNG").is_file());
    assert!(card_b.join("BACKUP_001.DNG").is_file());

    // Healthy M -> N Move: transfers once per unique blob, verifies all dests, then removes both sources.
    let dst_mv1 = dir.path().join("mv1");
    let dst_mv2 = dir.path().join("mv2");
    let mv_ok = eng
        .transfer_multi_source(MultiSourceTransferRequest {
            sources: vec![
                MultiSourceInput {
                    source: Arc::new(FileEndpoint::from_path(&card_a).unwrap()),
                    entries: None,
                },
                MultiSourceInput {
                    source: Arc::new(FileEndpoint::from_path(&card_b).unwrap()),
                    entries: None,
                },
            ],
            destinations: vec![
                Arc::new(FileEndpoint::from_path(&dst_mv1).unwrap()),
                Arc::new(FileEndpoint::from_path(&dst_mv2).unwrap()),
            ],
            transform: tx,
            mode: TransferMode::Move,
            resume: false,
        })
        .unwrap();
    assert_eq!(mv_ok.files_failed, 0);
    // IMG_002.DNG and SAME_LEN.DNG already moved cleanly in mv_fail; IMG_001.DNG and BACKUP_001.DNG move now.
    assert_eq!(mv_ok.files_succeeded, 2);
    assert_eq!(mv_ok.deduped_duplicates, 1);
    assert!(!card_a.join("IMG_001.DNG").exists());
    assert!(!card_b.join("BACKUP_001.DNG").exists());
    assert!(!card_b.join("IMG_002.DNG").exists());
    assert!(!card_b.join("SAME_LEN.DNG").exists());
    assert_eq!(fs::read(dst_mv1.join("IMG_001.DNG")).unwrap(), bytes_x);
    assert_eq!(fs::read(dst_mv2.join("IMG_001.DNG")).unwrap(), bytes_x);
}

#[test]
fn wave2c_watcher_spec_on_mount_latch_and_continuous_queued_filter_handoff() {
    let dir = TempDir::new().unwrap();
    let card = dir.path().join("cfexpress");
    let dest = dir.path().join("archive");
    fs::create_dir_all(card.join("DCIM")).unwrap();
    fs::write(card.join("DCIM/A.CR3"), b"RAW-A").unwrap();
    fs::write(card.join("DCIM/skip.tmp"), b"TEMP").unwrap();
    fs::create_dir_all(card.join("OTHER")).unwrap();
    fs::write(card.join("OTHER/B.CR3"), b"RAW-B").unwrap();

    let loc_src = LocationId::parse("loc-cfexpress").unwrap();
    let loc_dst = LocationId::parse("loc-archive").unwrap();
    let spec = WatcherSpec {
        id: WatcherId::parse("w-on-mount").unwrap(),
        name: "CFexpress OnMount".to_owned(),
        enabled: true,
        sources: vec![WatcherSource {
            location_id: loc_src.clone(),
            subpath: Some(RelPath::parse("DCIM").unwrap()),
        }],
        trigger_mode: WatcherTriggerMode::OnMount,
        filter_mode: IngestFilterMode::QueueHumanFilter,
        quiescence_ms: 20,
        poll_interval_ms: 50,
        emit_initial: true,
        mode: TransferMode::Copy,
        dest_location_ids: vec![loc_dst],
        path_transform: PathTransformConfig {
            ignore: vec!["*.tmp".to_owned()],
            ..Default::default()
        },
        stamp_ingest_tags: true,
        resource_preset: ResourcePreset::Balanced,
    };

    let seen = SeenStore::open_in_memory().unwrap();
    let eng =
        Arc::new(TransportEngine::new(TransportConfig::default(), Some(seen.clone())).unwrap());
    let dest_eps: Vec<Arc<dyn DestEndpoint>> =
        vec![Arc::new(FileEndpoint::from_path(&dest).unwrap())];
    let mut tracker = WatcherMountTracker::new();

    // 1. Offline -> WaitingForLocation.
    let offline_res = run_watcher_spec_once(
        &spec,
        &[WatcherSourceInput {
            location_id: loc_src.clone(),
            subpath: Some(RelPath::parse("DCIM").unwrap()),
            online: false,
            endpoint: None,
        }],
        &dest_eps,
        &eng,
        &seen,
        Some(&mut tracker),
    )
    .unwrap();
    assert_eq!(offline_res.run_state, WatcherRunState::WaitingForLocation);
    assert!(offline_res.queued_for_filter.is_empty());

    // 2. Mount (Offline -> Online) -> AwaitingFilter with only DCIM/A.CR3 (not skip.tmp or OTHER/B.CR3).
    let src_ep: Arc<dyn SourceEndpoint> = Arc::new(FileEndpoint::from_path(&card).unwrap());
    let online_input = [WatcherSourceInput {
        location_id: loc_src.clone(),
        subpath: Some(RelPath::parse("DCIM").unwrap()),
        online: true,
        endpoint: Some(Arc::clone(&src_ep)),
    }];
    let mount_res = run_watcher_spec_once(
        &spec,
        &online_input,
        &dest_eps,
        &eng,
        &seen,
        Some(&mut tracker),
    )
    .unwrap();
    assert_eq!(mount_res.run_state, WatcherRunState::AwaitingFilter);
    assert_eq!(mount_res.queued_for_filter.len(), 1);
    assert_eq!(mount_res.queued_for_filter[0].entry.key, "DCIM/A.CR3");
    assert!(!dest.exists(), "QueueHumanFilter must not copy before cull");

    // 3. Still mounted -> latched! No duplicate re-trigger.
    let latched_res = run_watcher_spec_once(
        &spec,
        &online_input,
        &dest_eps,
        &eng,
        &seen,
        Some(&mut tracker),
    )
    .unwrap();
    assert_eq!(latched_res.run_state, WatcherRunState::Active);
    assert!(latched_res.queued_for_filter.is_empty());

    // 4. Unmount then remount with new file -> fires for new mount epoch.
    let _ = run_watcher_spec_once(
        &spec,
        &[WatcherSourceInput {
            location_id: loc_src.clone(),
            subpath: Some(RelPath::parse("DCIM").unwrap()),
            online: false,
            endpoint: None,
        }],
        &dest_eps,
        &eng,
        &seen,
        Some(&mut tracker),
    )
    .unwrap();
    fs::write(card.join("DCIM/C.CR3"), b"RAW-C").unwrap();
    let remount_res = run_watcher_spec_once(
        &spec,
        &online_input,
        &dest_eps,
        &eng,
        &seen,
        Some(&mut tracker),
    )
    .unwrap();
    assert_eq!(remount_res.run_state, WatcherRunState::AwaitingFilter);
    assert_eq!(remount_res.queued_for_filter.len(), 2);

    // 5. Continuous background Watcher::start_from_spec with QueueHumanFilter.
    let cont_dir = dir.path().join("tether");
    fs::create_dir_all(&cont_dir).unwrap();
    let cont_ep: Arc<dyn SourceEndpoint> = Arc::new(FileEndpoint::from_path(&cont_dir).unwrap());
    let cont_spec = WatcherSpec {
        id: WatcherId::parse("w-cont").unwrap(),
        name: "Tether Continuous".to_owned(),
        trigger_mode: WatcherTriggerMode::Continuous,
        filter_mode: IngestFilterMode::QueueHumanFilter,
        sources: vec![WatcherSource {
            location_id: loc_src.clone(),
            subpath: None,
        }],
        ..spec
    };
    let handle = Watcher::start_from_spec(
        &cont_spec,
        &[WatcherSourceInput {
            location_id: loc_src,
            subpath: None,
            online: true,
            endpoint: Some(cont_ep),
        }],
        dest_eps,
        eng,
        seen,
    )
    .unwrap();
    fs::write(cont_dir.join("TETHER_01.CR3"), b"TETHER-BYTES").unwrap();
    let cand = handle
        .queued_candidates()
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    assert_eq!(cand.entry.key, "TETHER_01.CR3");
    assert_eq!(cand.watcher_id.as_ref().unwrap().as_str(), "w-cont");
    handle.stop();
}

#[test]
fn wave2c_read_through_cache_lru_eviction_and_wal_upload_durability() {
    let dir = TempDir::new().unwrap();
    let cache_dir = dir.path().join("cache");
    let cache = ReadThroughMediaCache::open(&cache_dir, 250).unwrap();

    let b1 = vec![1u8; 100];
    let b2 = vec![2u8; 100];
    let b3 = vec![3u8; 100];
    let a1 = AssetId(blake3::hash(&b1));
    let a2 = AssetId(blake3::hash(&b2));
    let a3 = AssetId(blake3::hash(&b3));

    // Put pinned a1, unpinned a2, unpinned a3 (total 300 > 250 -> LRU unpinned a2 evicted!).
    cache
        .put_bytes(a1, CacheTier::FullOriginal, &b1, true)
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    cache
        .put_bytes(a2, CacheTier::FullOriginal, &b2, false)
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    cache
        .put_bytes(a3, CacheTier::FullOriginal, &b3, false)
        .unwrap();

    assert!(cache.get(a1, CacheTier::FullOriginal).unwrap().is_some());
    assert!(cache.get(a2, CacheTier::FullOriginal).unwrap().is_none());
    assert!(cache.get(a3, CacheTier::FullOriginal).unwrap().is_some());
    let st = cache.status(0).unwrap();
    assert_eq!(st.used_bytes, 200);
    assert_eq!(st.pinned_bytes, 100);

    // Read-through fetch_or_get from SourceEndpoint & OfflineMiss behavior.
    let remote_dir = dir.path().join("nas_share");
    fs::create_dir_all(&remote_dir).unwrap();
    let b4 = b"REMOTE-ORIGINAL-RAW-FILE-004";
    let a4 = AssetId(blake3::hash(b4));
    fs::write(remote_dir.join("R4.DNG"), b4).unwrap();
    let remote_ep: Arc<dyn SourceEndpoint> =
        Arc::new(FileEndpoint::from_path(&remote_dir).unwrap());
    let cands_offline = [CacheSourceCandidate {
        location_id: LocationId::parse("loc-nas").unwrap(),
        location_name: "Home NAS".to_owned(),
        kind: LocationKind::Nas,
        endpoint: None,
        rel_path: RelPath::parse("R4.DNG").unwrap(),
        online: false,
    }];
    let miss = cache
        .fetch_or_get(a4, CacheTier::FullOriginal, &cands_offline)
        .unwrap();
    assert!(matches!(miss, CacheFetchOutcome::OfflineMiss { .. }));

    let cands_online = [CacheSourceCandidate {
        location_id: LocationId::parse("loc-nas").unwrap(),
        location_name: "Home NAS".to_owned(),
        kind: LocationKind::Nas,
        endpoint: Some(remote_ep),
        rel_path: RelPath::parse("R4.DNG").unwrap(),
        online: true,
    }];
    let fetched = cache
        .fetch_or_get(a4, CacheTier::FullOriginal, &cands_online)
        .unwrap();
    assert!(matches!(fetched, CacheFetchOutcome::Fetched { .. }));
    let hit = cache
        .fetch_or_get(a4, CacheTier::FullOriginal, &cands_offline)
        .unwrap();
    assert!(matches!(hit, CacheFetchOutcome::Hit { .. }));

    // WalUploadQueue durability across restart & offline->online flush.
    let wal_db = dir.path().join("wal_queue.sqlite");
    let local_src = dir.path().join("local_edit.xmp");
    let wal_payload = b"<xmp>offline-edit</xmp>";
    let wal_hash = AssetId(blake3::hash(wal_payload));
    fs::write(&local_src, wal_payload).unwrap();
    let dest_root = dir.path().join("offline_cloud_dest");
    let dest_uri = EndpointUri::parse(&format!("file://{}", dest_root.display())).unwrap();

    {
        let q = WalUploadQueue::open(&wal_db).unwrap();
        q.enqueue(EnqueueWalUpload {
            id: Some("up-1".to_owned()),
            source_path: local_src.clone(),
            asset_id: Some(wal_hash),
            dest_uri: dest_uri.clone(),
            dest_key: RelPath::parse("2026/local_edit.xmp").unwrap(),
            collision: CollisionPolicy::Overwrite,
            expected_bytes: Some(wal_payload.len() as u64),
            expected_blake3: Some(wal_hash),
        })
        .unwrap();
        let eng = TransportEngine::new(TransportConfig::default(), None).unwrap();
        let fail_flush = q
            .flush_with(&eng, |_| {
                Err(TransferError::Io("destination offline".into(), true))
            })
            .unwrap();
        assert_eq!(fail_flush.failed, 1);
        assert_eq!(fail_flush.remaining_pending, 1);
    }

    // Reopen queue (simulating restart) -> entry still queued and flushes once online.
    let q2 = WalUploadQueue::open(&wal_db).unwrap();
    let pending = q2.list_pending().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].attempts, 1);
    let eng = TransportEngine::new(TransportConfig::default(), None).unwrap();
    let ok_flush = q2
        .flush_with(&eng, |uri| Ok(Arc::new(FileEndpoint::from_uri(uri)?)))
        .unwrap();
    assert_eq!(ok_flush.succeeded, 1);
    assert_eq!(ok_flush.failed, 0);
    assert_eq!(ok_flush.remaining_pending, 0);
    assert_eq!(
        fs::read(dest_root.join("2026/local_edit.xmp")).unwrap(),
        wal_payload
    );
}

#[test]
fn wave2c_r1_regressions_cache_budget_mn_move_seq_and_watcher_seeding() {
    let dir = TempDir::new().unwrap();

    // 1. Cache: reject unpinned put exceeding remaining budget instead of self-evicting, and
    // break 1ms LRU ties strictly via monotonic access_seq.
    let cache = ReadThroughMediaCache::open(dir.path().join("cache"), 30).unwrap();
    let p1 = b"0123456789abcdefghij"; // 20B
    let p2 = b"klmnopqrstuvwxyz"; // 16B
    let a1 = AssetId(blake3::hash(p1));
    let a2 = AssetId(blake3::hash(p2));
    cache
        .put_bytes(a1, CacheTier::SmartProxy512, p1, true)
        .unwrap();
    let err = cache
        .put_bytes(a2, CacheTier::SmartProxy512, p2, false)
        .unwrap_err();
    assert!(err.to_string().contains("budget"));
    assert!(cache.get(a2, CacheTier::SmartProxy512).unwrap().is_none());

    let c2 = ReadThroughMediaCache::open(dir.path().join("cache_seq"), 20).unwrap();
    let x1 = b"AAAAAAAAAA"; // 10B
    let x2 = b"BBBBBBBBBB"; // 10B
    let x3 = b"CCCCCCCCCC"; // 10B
    let ax1 = AssetId(blake3::hash(x1));
    let ax2 = AssetId(blake3::hash(x2));
    let ax3 = AssetId(blake3::hash(x3));
    c2.put_bytes(ax1, CacheTier::SmartProxy512, x1, false)
        .unwrap();
    c2.put_bytes(ax2, CacheTier::SmartProxy512, x2, false)
        .unwrap();
    // Touch ax1 so ax2 is strictly LRU even within the same millisecond.
    assert!(c2.get(ax1, CacheTier::SmartProxy512).unwrap().is_some());
    c2.put_bytes(ax3, CacheTier::SmartProxy512, x3, false)
        .unwrap();
    assert!(c2.get(ax1, CacheTier::SmartProxy512).unwrap().is_some());
    assert!(c2.get(ax2, CacheTier::SmartProxy512).unwrap().is_none());
    assert!(c2.get(ax3, CacheTier::SmartProxy512).unwrap().is_some());

    // 2. plan_multi_source keeps continuous {seq} across sources.
    let s1 = dir.path().join("seq_s1");
    let s2 = dir.path().join("seq_s2");
    let d1 = dir.path().join("seq_d1");
    fs::create_dir_all(&s1).unwrap();
    fs::create_dir_all(&s2).unwrap();
    fs::write(s1.join("a.dng"), b"ONE").unwrap();
    fs::write(s2.join("b.dng"), b"TWO").unwrap();
    let eng = TransportEngine::new(TransportConfig::default(), None).unwrap();
    let tx = PathTransform::compile(PathTransformConfig {
        template: "{seq:04}_{stem}.{ext}".into(),
        ..Default::default()
    })
    .unwrap();
    let plan = eng
        .plan_multi_source(
            &[
                MultiSourceInput {
                    source: Arc::new(FileEndpoint::from_path(&s1).unwrap()),
                    entries: None,
                },
                MultiSourceInput {
                    source: Arc::new(FileEndpoint::from_path(&s2).unwrap()),
                    entries: None,
                },
            ],
            &[EndpointUri::parse(&format!("file://{}", d1.display())).unwrap()],
            &tx,
            TransferMode::Copy,
            false,
            false,
        )
        .unwrap();
    let keys: Vec<String> = plan
        .items
        .iter()
        .map(|it| it.destinations[0].dest_key.as_str().to_owned())
        .collect();
    assert_eq!(keys, vec!["0001_a.dng", "0002_b.dng"]);

    // 3. transfer_multi_source in Move mode falls back to transfer (does not delete 2nd source)
    // if canonical destination file is deleted before the duplicate source is processed.
    let ms1 = dir.path().join("mv_s1");
    let ms2 = dir.path().join("mv_s2");
    let md1 = dir.path().join("mv_d1");
    fs::create_dir_all(&ms1).unwrap();
    fs::create_dir_all(&ms2).unwrap();
    fs::write(ms1.join("1.dng"), b"SAME-PAYLOAD").unwrap();
    fs::write(ms2.join("2.dng"), b"SAME-PAYLOAD").unwrap();
    let tx_plain = Arc::new(PathTransform::compile(PathTransformConfig::default()).unwrap());

    struct DeleteFirstDestObserver {
        target: std::path::PathBuf,
    }
    impl TransferCommitObserver for DeleteFirstDestObserver {
        fn on_transfer_committed(&self, commit: &CommittedTransfer) {
            if commit.source_key.as_str() == "1.dng" {
                let _ = fs::remove_file(&self.target);
            }
        }
    }

    let eng_del = TransportEngine::new(TransportConfig::default(), None)
        .unwrap()
        .with_commit_observer(Arc::new(DeleteFirstDestObserver {
            target: md1.join("1.dng"),
        }));
    let mv_rep = eng_del
        .transfer_multi_source(MultiSourceTransferRequest {
            sources: vec![
                MultiSourceInput {
                    source: Arc::new(FileEndpoint::from_path(&ms1).unwrap()),
                    entries: None,
                },
                MultiSourceInput {
                    source: Arc::new(FileEndpoint::from_path(&ms2).unwrap()),
                    entries: None,
                },
            ],
            destinations: vec![Arc::new(FileEndpoint::from_path(&md1).unwrap())],
            transform: tx_plain.clone(),
            mode: TransferMode::Move,
            resume: false,
        })
        .unwrap();
    assert_eq!(mv_rep.files_failed, 0);
    assert_eq!(mv_rep.deduped_duplicates, 0);
    assert!(md1.join("2.dng").is_file());
    assert!(!ms1.join("1.dng").exists());
    assert!(!ms2.join("2.dng").exists());

    // 4. Watcher with emit_initial=false on an initially empty source directory marks it seeded
    // on the first sweep so a subsequently arriving file IS emitted on sweep 2.
    let empty_src = dir.path().join("empty_watch");
    let watch_dst = dir.path().join("watch_dst");
    fs::create_dir_all(&empty_src).unwrap();
    let seen = SeenStore::open(dir.path().join("watch_seen.sqlite")).unwrap();
    let spec = WatcherSpec {
        id: WatcherId::parse("w-empty-seed").unwrap(),
        name: "Empty Seed".into(),
        enabled: true,
        sources: vec![WatcherSource {
            location_id: LocationId::parse("loc-empty").unwrap(),
            subpath: None,
        }],
        trigger_mode: WatcherTriggerMode::Continuous,
        filter_mode: IngestFilterMode::QueueHumanFilter,
        quiescence_ms: 10,
        poll_interval_ms: 50,
        emit_initial: false,
        mode: TransferMode::Copy,
        dest_location_ids: vec![LocationId::parse("loc-dst").unwrap()],
        path_transform: PathTransformConfig::default(),
        stamp_ingest_tags: false,
        resource_preset: ResourcePreset::Balanced,
    };
    let w_inputs = [WatcherSourceInput {
        location_id: LocationId::parse("loc-empty").unwrap(),
        subpath: None,
        online: true,
        endpoint: Some(Arc::new(FileEndpoint::from_path(&empty_src).unwrap())),
    }];
    let w_dests: Vec<Arc<dyn DestEndpoint>> =
        vec![Arc::new(FileEndpoint::from_path(&watch_dst).unwrap())];
    let r1 = run_watcher_spec_once(&spec, &w_inputs, &w_dests, &eng, &seen, None).unwrap();
    assert!(r1.queued_for_filter.is_empty());
    fs::write(empty_src.join("ARRIVED.DNG"), b"NEW-ARRIVAL").unwrap();
    let r2 = run_watcher_spec_once(&spec, &w_inputs, &w_dests, &eng, &seen, None).unwrap();
    assert_eq!(r2.queued_for_filter.len(), 1);
    assert_eq!(r2.queued_for_filter[0].entry.key, "ARRIVED.DNG");
}

#[test]
fn destination_availability_staggered_mount_catchup_and_move_safety() {
    let dir = TempDir::new().unwrap();
    let src_dir = dir.path().join("card_src");
    let dst1_dir = dir.path().join("nvme_dst1");
    let dst2_dir = dir.path().join("nas_dst2_unmounted");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&dst1_dir).unwrap();
    // Intentionally do NOT create dst2_dir yet.

    let data_a = payload(128 * 1024, 0xCAFE_BABE);
    let hash_a = hash_bytes(&data_a);
    fs::write(src_dir.join("A.DNG"), &data_a).unwrap();

    let seen = SeenStore::open(dir.path().join("seen_dest_avail.sqlite")).unwrap();
    let eng = TransportEngine::new(TransportConfig::default(), Some(seen.clone())).unwrap();
    let loc_src = LocationId::parse("loc-card").unwrap();
    let loc_d1 = LocationId::parse("loc-d1").unwrap();
    let loc_d2 = LocationId::parse("loc-d2").unwrap();

    let spec = WatcherSpec {
        id: WatcherId::parse("w-dest-avail").unwrap(),
        name: "Staggered Dest Sync".into(),
        enabled: true,
        sources: vec![WatcherSource {
            location_id: loc_src.clone(),
            subpath: None,
        }],
        trigger_mode: WatcherTriggerMode::OnMount,
        filter_mode: IngestFilterMode::Immediate,
        quiescence_ms: 10,
        poll_interval_ms: 50,
        emit_initial: true,
        mode: TransferMode::Move,
        dest_location_ids: vec![loc_d1.clone(), loc_d2.clone()],
        path_transform: PathTransformConfig::default(),
        stamp_ingest_tags: false,
        resource_preset: ResourcePreset::Balanced,
    };

    let src_ep = Arc::new(FileEndpoint::from_path(&src_dir).unwrap());
    let d1_ep: Arc<dyn DestEndpoint> = Arc::new(FileEndpoint::from_path(&dst1_dir).unwrap());
    let d1_uri = d1_ep.uri().clone();
    let d2_uri = EndpointUri::parse(&format!("file://{}", dst2_dir.display())).unwrap();
    let src_inputs = [WatcherSourceInput {
        location_id: loc_src,
        subpath: None,
        online: true,
        endpoint: Some(src_ep),
    }];
    let mut tracker = WatcherMountTracker::new();

    // 1. Both destinations offline -> WaitingForLocation, no stub dirs created, source untouched.
    let all_offline_dests = [
        WatcherDestInput {
            location_id: loc_d1.clone(),
            uri: d1_uri.clone(),
            online: false,
            endpoint: None,
        },
        WatcherDestInput {
            location_id: loc_d2.clone(),
            uri: d2_uri.clone(),
            online: false,
            endpoint: None,
        },
    ];
    let r_wait = run_watcher_spec_with_dests(
        &spec,
        &src_inputs,
        &all_offline_dests,
        &eng,
        &seen,
        Some(&mut tracker),
    )
    .unwrap();
    assert_eq!(r_wait.run_state, WatcherRunState::WaitingForLocation);
    assert!(r_wait.transfer_report.is_none());
    assert!(src_dir.join("A.DNG").exists());
    assert!(!dst2_dir.exists());

    // 2. D1 online, D2 still offline -> A.DNG syncs to D1, D2 stub NOT created, Move does NOT delete source.
    assert!(!is_dest_path_available(&d2_uri));
    let partial_dests = [
        WatcherDestInput {
            location_id: loc_d1.clone(),
            uri: d1_uri.clone(),
            online: true,
            endpoint: Some(Arc::clone(&d1_ep)),
        },
        WatcherDestInput {
            location_id: loc_d2.clone(),
            uri: d2_uri.clone(),
            online: false,
            endpoint: None,
        },
    ];
    let r_d1 = run_watcher_spec_with_dests(
        &spec,
        &src_inputs,
        &partial_dests,
        &eng,
        &seen,
        Some(&mut tracker),
    )
    .unwrap();
    assert_eq!(r_d1.run_state, WatcherRunState::Active);
    assert_eq!(r_d1.transfer_report.as_ref().unwrap().files_succeeded, 1);
    assert_eq!(hash_file(&dst1_dir.join("A.DNG")).unwrap().0, hash_a);
    assert!(
        src_dir.join("A.DNG").exists(),
        "source must stay until all dests sync"
    );
    assert!(
        !dst2_dir.exists(),
        "offline destination must not create stub directory"
    );

    // 3. Steady state with D1 latched & D2 still offline -> no duplicate work, source still safe.
    let r_steady = run_watcher_spec_with_dests(
        &spec,
        &src_inputs,
        &partial_dests,
        &eng,
        &seen,
        Some(&mut tracker),
    )
    .unwrap();
    assert_eq!(r_steady.run_state, WatcherRunState::Active);
    assert!(r_steady.transfer_report.is_none());
    assert!(src_dir.join("A.DNG").exists());

    // 4. D2 becomes available -> OnMount detects destination transition, catches up D2,
    // skips already-synced D1, verifies blake3, and safely completes Move by removing source.
    fs::create_dir_all(&dst2_dir).unwrap();
    assert!(is_dest_path_available(&d2_uri));
    let d2_ep: Arc<dyn DestEndpoint> = Arc::new(FileEndpoint::from_path(&dst2_dir).unwrap());
    let both_online_dests = [
        WatcherDestInput {
            location_id: loc_d1,
            uri: d1_uri,
            online: true,
            endpoint: Some(d1_ep),
        },
        WatcherDestInput {
            location_id: loc_d2,
            uri: d2_uri,
            online: true,
            endpoint: Some(d2_ep),
        },
    ];
    let r_d2 = run_watcher_spec_with_dests(
        &spec,
        &src_inputs,
        &both_online_dests,
        &eng,
        &seen,
        Some(&mut tracker),
    )
    .unwrap();
    assert_eq!(r_d2.run_state, WatcherRunState::Active);
    let rep2 = r_d2.transfer_report.as_ref().unwrap();
    assert_eq!(rep2.files_succeeded, 1);
    assert_eq!(rep2.files_failed, 0);
    assert_eq!(
        rep2.files[0].destinations[0].status,
        TransferStatus::Skipped
    );
    assert_eq!(
        rep2.files[0].destinations[1].status,
        TransferStatus::Committed
    );
    assert_eq!(hash_file(&dst2_dir.join("A.DNG")).unwrap().0, hash_a);
    assert!(
        !src_dir.join("A.DNG").exists(),
        "Move should remove source once all destinations are online and verified"
    );
}

#[test]
fn continuous_watcher_syncs_files_when_destination_paths_become_available() {
    let dir = TempDir::new().unwrap();
    let src_dir = dir.path().join("live_src");
    let dst1_dir = dir.path().join("live_dst1");
    let dst2_dir = dir.path().join("live_dst2");
    fs::create_dir_all(&src_dir).unwrap();
    // Pre-existing file before watcher start (emit_initial = false -> skipped).
    fs::write(src_dir.join("PRE_EXISTING.DNG"), b"ignore-me").unwrap();

    let seen = SeenStore::open(dir.path().join("live_dest_seen.sqlite")).unwrap();
    let eng =
        Arc::new(TransportEngine::new(TransportConfig::default(), Some(seen.clone())).unwrap());
    let loc_src = LocationId::parse("loc-live-src").unwrap();
    let loc_d1 = LocationId::parse("loc-live-d1").unwrap();
    let loc_d2 = LocationId::parse("loc-live-d2").unwrap();

    let spec = WatcherSpec {
        id: WatcherId::parse("w-live-dest-catchup").unwrap(),
        name: "Live Dest Availability".into(),
        enabled: true,
        sources: vec![WatcherSource {
            location_id: loc_src.clone(),
            subpath: None,
        }],
        trigger_mode: WatcherTriggerMode::Continuous,
        filter_mode: IngestFilterMode::Immediate,
        quiescence_ms: 15,
        poll_interval_ms: 50,
        emit_initial: false,
        mode: TransferMode::Copy,
        dest_location_ids: vec![loc_d1.clone(), loc_d2.clone()],
        path_transform: PathTransformConfig::default(),
        stamp_ingest_tags: false,
        resource_preset: ResourcePreset::Balanced,
    };

    struct CountingSource {
        inner: Arc<FileEndpoint>,
        list_calls: Arc<AtomicUsize>,
    }
    impl SourceEndpoint for CountingSource {
        fn uri(&self) -> &EndpointUri {
            SourceEndpoint::uri(&*self.inner)
        }
        fn list(&self, if_none_match: Option<&str>) -> mudroom_core::Result<ListingResult> {
            self.list_calls.fetch_add(1, Ordering::Relaxed);
            self.inner.list(if_none_match)
        }
        fn stat(&self, key: &RelPath) -> mudroom_core::Result<Option<EntryMeta>> {
            SourceEndpoint::stat(&*self.inner, key)
        }
        fn open_stream(&self, key: &RelPath) -> mudroom_core::Result<OpenedStream> {
            self.inner.open_stream(key)
        }
        fn open_random(&self, key: &RelPath) -> mudroom_core::Result<Arc<dyn ByteSource>> {
            self.inner.open_random(key)
        }
        fn remove(&self, key: &RelPath) -> mudroom_core::Result<()> {
            self.inner.remove(key)
        }
    }

    let list_calls = Arc::new(AtomicUsize::new(0));
    let src_ep = Arc::new(CountingSource {
        inner: Arc::new(FileEndpoint::from_path(&src_dir).unwrap()),
        list_calls: Arc::clone(&list_calls),
    });
    let d1_uri = EndpointUri::parse(&format!("file://{}", dst1_dir.display())).unwrap();
    let d2_uri = EndpointUri::parse(&format!("file://{}", dst2_dir.display())).unwrap();
    let handle = Watcher::start_from_spec_with_dests(
        &spec,
        &[WatcherSourceInput {
            location_id: loc_src,
            subpath: None,
            online: true,
            endpoint: Some(src_ep),
        }],
        &[
            WatcherDestInput {
                location_id: loc_d1,
                uri: d1_uri,
                online: false,
                endpoint: None,
            },
            WatcherDestInput {
                location_id: loc_d2,
                uri: d2_uri,
                online: false,
                endpoint: None,
            },
        ],
        eng,
        seen,
    )
    .unwrap();

    // Write B.DNG while both destination paths are offline.
    let payload_b = payload(64 * 1024, 0x1234_5678);
    let hash_b = hash_bytes(&payload_b);
    fs::write(src_dir.join("B.DNG"), &payload_b).unwrap();

    let wait_res = handle
        .results()
        .recv_timeout(Duration::from_secs(3))
        .unwrap();
    assert_eq!(wait_res.run_state, WatcherRunState::WaitingForLocation);
    assert!(!dst1_dir.exists());
    assert!(!dst2_dir.exists());

    // Mount dst1 -> B.DNG should sync automatically to dst1 (and PRE_EXISTING stays skipped).
    fs::create_dir_all(&dst1_dir).unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if dst1_dir.join("B.DNG").exists()
            && hash_file(&dst1_dir.join("B.DNG")).ok().map(|h| h.0) == Some(hash_b)
        {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(hash_file(&dst1_dir.join("B.DNG")).unwrap().0, hash_b);
    assert!(!dst1_dir.join("PRE_EXISTING.DNG").exists());
    assert!(!dst2_dir.exists());

    // Verify Continuous dest-watch latched dst1 cleanly (no repeated poll_interval full-list loop).
    thread::sleep(Duration::from_millis(250));
    let calls_after_d1 = list_calls.load(Ordering::Relaxed);
    assert!(
        calls_after_d1 <= 2,
        "Continuous dest-watch must latch dst1 and not spin-poll list(); got {calls_after_d1}"
    );

    // Mount dst2 -> B.DNG should automatically catch up to dst2 as well.
    fs::create_dir_all(&dst2_dir).unwrap();
    let deadline2 = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline2 {
        if dst2_dir.join("B.DNG").exists()
            && hash_file(&dst2_dir.join("B.DNG")).ok().map(|h| h.0) == Some(hash_b)
        {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(hash_file(&dst2_dir.join("B.DNG")).unwrap().0, hash_b);
    assert!(!dst2_dir.join("PRE_EXISTING.DNG").exists());
    thread::sleep(Duration::from_millis(200));
    assert!(
        list_calls.load(Ordering::Relaxed) <= calls_after_d1 + 1,
        "Continuous dest-watch must latch dst2 too"
    );
    handle.stop();
}
