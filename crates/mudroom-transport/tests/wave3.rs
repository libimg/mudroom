use std::fs;
use std::io::{self, BufWriter, Cursor, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use libimg_io::{ByteSource, MemorySource};
use mudroom_core::{
    AssetId, CollisionPolicy, DEFAULT_TEMPLATE, EndpointUri, EntryMeta, FastCopyMode,
    PathTransform, PathTransformConfig, RelPath, TransferError, TransferMethod, TransferMode,
    TransferStatus, TransportConfig,
};
use mudroom_transport::{
    BatchTransferRequest, CancellationToken, FileEndpoint, HttpConfig, HttpEndpoint, ListingResult,
    OpenedStream, STAGING_PREFIX, SeenStore, SourceEndpoint, TransferRequest, TransportEngine,
    hash_bytes, hash_file,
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
