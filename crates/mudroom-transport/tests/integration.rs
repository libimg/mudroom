use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Cursor, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use libimg_core::{ImgError, ImgResult, IoErrorKind};
use libimg_io::{
    ByteRange, ByteSink, ByteSource, IoMeter, MemorySource, RangeCoalescer, read_vectored_coalesced,
};
use mudroom_core::{
    AssetId, CollisionPolicy, EndpointUri, EntryMeta, MAX_DEFAULT_THREADS, PathTransform,
    PathTransformConfig, RelPath, TextTransform, TransferError, TransferMode, TransferStatus,
    TransformStep, TransformTarget, TransportConfig, WatchEventKind,
};
use mudroom_transport::{
    BatchTransferRequest, CommitOutcome, DestEndpoint, FileEndpoint, HttpConfig, HttpEndpoint,
    HttpUploadMode, ListingResult, OpenedStream, RangeFallbackPolicy, SeenStore, SourceEndpoint,
    StagedSink, TransferRequest, TransportEngine, WatchConfig, Watcher, hash_bytes, hash_file,
};
use tempfile::TempDir;
use tiny_http::{Header, Method, Response, Server, StatusCode};

fn make_payload(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| ((i.wrapping_mul(31).wrapping_add(seed as usize)) & 0xff) as u8)
        .collect()
}

/// Build a minimal JPEG containing an APP1 EXIF TIFF IFD0 with `Model` (0x0110)
/// and `DateTime` (0x0132), followed by EOI.
fn build_jpeg_with_exif(model: &str, datetime: &str) -> Vec<u8> {
    let mut model_bytes = model.as_bytes().to_vec();
    model_bytes.push(0);
    let mut dt_bytes = datetime.as_bytes().to_vec();
    dt_bytes.push(0);

    // Little-endian TIFF header (8 bytes) + IFD0 (2 + 2*12 + 4 = 30 bytes) = 38 bytes.
    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"II");
    tiff.extend_from_slice(&42u16.to_le_bytes());
    tiff.extend_from_slice(&8u32.to_le_bytes()); // IFD0 offset
    tiff.extend_from_slice(&2u16.to_le_bytes()); // 2 entries

    let mut data_offset: u32 = 8 + 2 + 2 * 12 + 4;
    let mut trailing = Vec::new();

    for (tag, val) in [(0x0110u16, &model_bytes), (0x0132u16, &dt_bytes)] {
        tiff.extend_from_slice(&tag.to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes()); // ASCII
        tiff.extend_from_slice(&(val.len() as u32).to_le_bytes());
        if val.len() <= 4 {
            let mut inline = [0u8; 4];
            inline[..val.len()].copy_from_slice(val);
            tiff.extend_from_slice(&inline);
        } else {
            tiff.extend_from_slice(&data_offset.to_le_bytes());
            trailing.extend_from_slice(val);
            data_offset += val.len() as u32;
        }
    }
    tiff.extend_from_slice(&0u32.to_le_bytes()); // next IFD = 0
    tiff.extend_from_slice(&trailing);

    let mut app1 = Vec::new();
    app1.extend_from_slice(b"Exif\0\0");
    app1.extend_from_slice(&tiff);

    let mut jpg = Vec::new();
    jpg.extend_from_slice(&[0xFF, 0xD8]); // SOI
    jpg.extend_from_slice(&[0xFF, 0xE1]); // APP1
    jpg.extend_from_slice(&((app1.len() + 2) as u16).to_be_bytes());
    jpg.extend_from_slice(&app1);
    jpg.extend_from_slice(&[0xFF, 0xD9]); // EOI
    jpg
}

/// Wrapper around `FileEndpoint` counting `open_staged` calls and optionally
/// injecting per-chunk latency or a retryable mid-stream failure.
struct InstrumentedDest {
    inner: FileEndpoint,
    open_count: AtomicUsize,
    fail_writes: AtomicBool,
    chunk_delay: Duration,
}

impl InstrumentedDest {
    fn new(inner: FileEndpoint) -> Self {
        Self {
            inner,
            open_count: AtomicUsize::new(0),
            fail_writes: AtomicBool::new(false),
            chunk_delay: Duration::ZERO,
        }
    }

    fn with_delay(mut self, delay: Duration) -> Self {
        self.chunk_delay = delay;
        self
    }
}

impl DestEndpoint for InstrumentedDest {
    fn uri(&self) -> &EndpointUri {
        DestEndpoint::uri(&self.inner)
    }

    fn concurrency(&self) -> usize {
        DestEndpoint::concurrency(&self.inner)
    }

    fn stat(&self, key: &RelPath) -> Result<Option<EntryMeta>, TransferError> {
        DestEndpoint::stat(&self.inner, key)
    }

    fn open_staged(&self, hint_key: &RelPath) -> Result<Box<dyn StagedSink>, TransferError> {
        self.open_count.fetch_add(1, Ordering::SeqCst);
        let sink = self.inner.open_staged(hint_key)?;
        Ok(Box::new(InstrumentedSink {
            inner: sink,
            fail: self.fail_writes.load(Ordering::SeqCst),
            delay: self.chunk_delay,
            chunks: 0,
        }))
    }
}

struct InstrumentedSink {
    inner: Box<dyn StagedSink>,
    fail: bool,
    delay: Duration,
    chunks: usize,
}

impl ByteSink for InstrumentedSink {
    fn write_chunk(&mut self, chunk: &[u8]) -> ImgResult<()> {
        if !self.delay.is_zero() {
            thread::sleep(self.delay);
        }
        self.chunks += 1;
        if self.fail && self.chunks >= 2 {
            return Err(ImgError::IoError {
                io_kind: IoErrorKind::TimedOut,
                message: "simulated transient sink timeout".to_owned(),
                offset: Some(self.inner.bytes_written()),
            });
        }
        self.inner.write_chunk(chunk)
    }

    fn finish(&mut self) -> ImgResult<()> {
        if self.fail {
            return Err(ImgError::IoError {
                io_kind: IoErrorKind::TimedOut,
                message: "simulated transient finish timeout".to_owned(),
                offset: Some(self.inner.bytes_written()),
            });
        }
        self.inner.finish()
    }

    fn label(&self) -> &str {
        self.inner.label()
    }
}

impl StagedSink for InstrumentedSink {
    fn as_byte_sink(&mut self) -> &mut dyn ByteSink {
        self
    }

    fn bytes_written(&self) -> u64 {
        self.inner.bytes_written()
    }

    fn commit(
        self: Box<Self>,
        final_key: &RelPath,
        expected_bytes: u64,
        expected_hash: AssetId,
        collision: CollisionPolicy,
    ) -> Result<CommitOutcome, TransferError> {
        self.inner
            .commit(final_key, expected_bytes, expected_hash, collision)
    }

    fn abort(self: Box<Self>) {
        self.inner.abort();
    }
}

#[derive(Clone)]
struct StoredObj {
    data: Vec<u8>,
    etag: String,
    blake3_hdr: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RangeMode {
    Supported,
    AdvertiseNone,
    OmitAndIgnore,
}

struct ServerState {
    objects: BTreeMap<String, StoredObj>,
    version: u64,
    range_mode: RangeMode,
    mkcols: Vec<String>,
}

impl ServerState {
    fn listing_etag(&self) -> String {
        format!("\"list-v{}\"", self.version)
    }
}

struct LoopbackHttp {
    base_url: String,
    state: Arc<Mutex<ServerState>>,
    server: Arc<Server>,
    stop: Arc<AtomicBool>,
    range_requests: Arc<AtomicUsize>,
    full_gets: Arc<AtomicUsize>,
    not_modified: Arc<AtomicUsize>,
    range_bytes_served: Arc<AtomicUsize>,
    workers: Vec<JoinHandle<()>>,
}

impl LoopbackHttp {
    fn start(range_mode: RangeMode) -> Self {
        let server = Arc::new(Server::http("127.0.0.1:0").expect("bind tiny_http loopback"));
        let addr = server.server_addr().to_ip().expect("loopback ip");
        let base_url = format!("http://{addr}");
        let state = Arc::new(Mutex::new(ServerState {
            objects: BTreeMap::new(),
            version: 1,
            range_mode,
            mkcols: Vec::new(),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let range_requests = Arc::new(AtomicUsize::new(0));
        let full_gets = Arc::new(AtomicUsize::new(0));
        let not_modified = Arc::new(AtomicUsize::new(0));
        let range_bytes_served = Arc::new(AtomicUsize::new(0));

        let mut workers = Vec::new();
        for _ in 0..4 {
            let srv = Arc::clone(&server);
            let st = Arc::clone(&state);
            let stop_w = Arc::clone(&stop);
            let rr = Arc::clone(&range_requests);
            let fg = Arc::clone(&full_gets);
            let nm = Arc::clone(&not_modified);
            let rbs = Arc::clone(&range_bytes_served);
            workers.push(thread::spawn(move || {
                while !stop_w.load(Ordering::Acquire) {
                    let req = match srv.recv_timeout(Duration::from_millis(25)) {
                        Ok(Some(r)) => r,
                        Ok(None) => continue,
                        Err(_) => break,
                    };
                    handle_http_req(req, &st, &rr, &fg, &nm, &rbs);
                }
            }));
        }

        Self {
            base_url,
            state,
            server,
            stop,
            range_requests,
            full_gets,
            not_modified,
            range_bytes_served,
            workers,
        }
    }

    fn put(&self, key: &str, data: Vec<u8>, etag: &str) {
        let mut st = self.state.lock().unwrap();
        st.objects.insert(
            key.to_owned(),
            StoredObj {
                data,
                etag: etag.to_owned(),
                blake3_hdr: None,
            },
        );
        st.version += 1;
    }

    fn set_range_mode(&self, mode: RangeMode) {
        self.state.lock().unwrap().range_mode = mode;
    }

    fn get_obj(&self, key: &str) -> Option<StoredObj> {
        self.state.lock().unwrap().objects.get(key).cloned()
    }
}

impl Drop for LoopbackHttp {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        for _ in 0..self.workers.len() {
            self.server.unblock();
        }
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
    }
}

fn hdr(name: &str, val: &str) -> Header {
    Header::from_bytes(name.as_bytes(), val.as_bytes()).unwrap()
}

fn find_req_header<'a>(req: &'a tiny_http::Request, name: &'static str) -> Option<&'a str> {
    req.headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.as_str())
}

fn handle_http_req(
    mut req: tiny_http::Request,
    state: &Mutex<ServerState>,
    range_requests: &AtomicUsize,
    full_gets: &AtomicUsize,
    not_modified: &AtomicUsize,
    range_bytes_served: &AtomicUsize,
) {
    let raw_url = req.url().to_owned();
    let path = raw_url.split('?').next().unwrap_or(&raw_url);
    let key = path.trim_start_matches('/').to_owned();
    let method = req.method().clone();

    match method {
        Method::Get if key.is_empty() => {
            let inm = find_req_header(&req, "If-None-Match").map(str::to_owned);
            let st = state.lock().unwrap();
            let list_etag = st.listing_etag();
            if inm.as_deref() == Some(list_etag.as_str()) {
                not_modified.fetch_add(1, Ordering::SeqCst);
                let _ = req
                    .respond(Response::empty(StatusCode(304)).with_header(hdr("ETag", &list_etag)));
                return;
            }
            let entries: Vec<serde_json::Value> = st
                .objects
                .iter()
                .map(|(k, o)| {
                    serde_json::json!({
                        "key": k,
                        "size_bytes": o.data.len(),
                        "etag": o.etag,
                    })
                })
                .collect();
            let body = serde_json::to_vec(&serde_json::json!({ "entries": entries })).unwrap();
            drop(st);
            let _ = req.respond(
                Response::from_data(body)
                    .with_header(hdr("Content-Type", "application/json"))
                    .with_header(hdr("ETag", &list_etag)),
            );
        }
        Method::Head => {
            let st = state.lock().unwrap();
            let mode = st.range_mode;
            let Some(obj) = st.objects.get(&key).cloned() else {
                let _ = req.respond(Response::empty(StatusCode(404)));
                return;
            };
            drop(st);
            let mut resp = Response::empty(StatusCode(200))
                .with_header(hdr("ETag", &obj.etag))
                .with_header(hdr("Content-Length", &obj.data.len().to_string()))
                .with_chunked_threshold(usize::MAX);
            match mode {
                RangeMode::Supported => resp.add_header(hdr("Accept-Ranges", "bytes")),
                RangeMode::AdvertiseNone => resp.add_header(hdr("Accept-Ranges", "none")),
                RangeMode::OmitAndIgnore => {}
            }
            if let Some(ref b3) = obj.blake3_hdr {
                resp.add_header(hdr("X-Mudroom-Blake3", b3));
            }
            let _ = req.respond(resp);
        }
        Method::Get => {
            let range_hdr = find_req_header(&req, "Range").map(str::to_owned);
            let if_match = find_req_header(&req, "If-Match").map(str::to_owned);
            let st = state.lock().unwrap();
            let mode = st.range_mode;
            let Some(obj) = st.objects.get(&key).cloned() else {
                let _ = req.respond(Response::empty(StatusCode(404)));
                return;
            };
            drop(st);

            if let Some(expected) = if_match
                && expected != obj.etag
            {
                let _ = req.respond(Response::empty(StatusCode(412)));
                return;
            }

            if mode == RangeMode::Supported
                && let Some(rh) = range_hdr
                && let Some(spec) = rh.strip_prefix("bytes=")
                && let Some((s, e)) = spec.split_once('-')
            {
                let start: usize = s.parse().unwrap();
                let end: usize = e
                    .parse::<usize>()
                    .unwrap()
                    .min(obj.data.len().saturating_sub(1));
                if start >= obj.data.len() {
                    let _ =
                        req.respond(Response::empty(StatusCode(416)).with_header(hdr(
                            "Content-Range",
                            &format!("bytes */{}", obj.data.len()),
                        )));
                    return;
                }
                let slice = obj.data[start..=end].to_vec();
                range_requests.fetch_add(1, Ordering::SeqCst);
                range_bytes_served.fetch_add(slice.len(), Ordering::SeqCst);
                let cr = format!("bytes {start}-{end}/{}", obj.data.len());
                let _ = req.respond(
                    Response::from_data(slice)
                        .with_status_code(StatusCode(206))
                        .with_header(hdr("Content-Range", &cr))
                        .with_header(hdr("ETag", &obj.etag))
                        .with_header(hdr("Accept-Ranges", "bytes")),
                );
                return;
            }

            full_gets.fetch_add(1, Ordering::SeqCst);
            let mut resp = Response::from_data(obj.data).with_header(hdr("ETag", &obj.etag));
            if let Some(ref b3) = obj.blake3_hdr {
                resp.add_header(hdr("X-Mudroom-Blake3", b3));
            }
            let _ = req.respond(resp);
        }
        Method::Put | Method::Post => {
            let b3 = find_req_header(&req, "X-Mudroom-Blake3").map(str::to_owned);
            let mut body = Vec::new();
            req.as_reader().read_to_end(&mut body).unwrap();
            let mut st = state.lock().unwrap();
            st.version += 1;
            let etag = format!("\"obj-v{}\"", st.version);
            st.objects.insert(
                key,
                StoredObj {
                    data: body,
                    etag: etag.clone(),
                    blake3_hdr: b3,
                },
            );
            drop(st);
            let _ = req.respond(Response::empty(StatusCode(201)).with_header(hdr("ETag", &etag)));
        }
        Method::Delete => {
            let mut st = state.lock().unwrap();
            if st.objects.remove(&key).is_some() {
                st.version += 1;
                let _ = req.respond(Response::empty(StatusCode(204)));
            } else {
                let _ = req.respond(Response::empty(StatusCode(404)));
            }
        }
        Method::NonStandard(ref m) if m.as_str() == "MKCOL" => {
            state.lock().unwrap().mkcols.push(key);
            let _ = req.respond(Response::empty(StatusCode(201)));
        }
        Method::NonStandard(ref m) if m.as_str() == "MOVE" => {
            let dest = find_req_header(&req, "Destination")
                .unwrap_or("")
                .to_owned();
            let dest_key = url::Url::parse(&dest)
                .map(|u| u.path().trim_start_matches('/').to_owned())
                .unwrap_or_default();
            let mut st = state.lock().unwrap();
            if let Some(obj) = st.objects.remove(&key) {
                st.objects.insert(dest_key, obj);
                st.version += 1;
                let _ = req.respond(Response::empty(StatusCode(201)));
            } else {
                let _ = req.respond(Response::empty(StatusCode(404)));
            }
        }
        _ => {
            let _ = req.respond(Response::empty(StatusCode(405)));
        }
    }
}

#[test]
fn edge_case_1_watcher_quiescence_half_written_file() {
    let dir = TempDir::new().unwrap();
    let src_dir = dir.path().join("drop");
    let dst_dir = dir.path().join("archive");
    fs::create_dir_all(&src_dir).unwrap();

    let store = SeenStore::open(dir.path().join("mudroom.db")).unwrap();
    let source = Arc::new(FileEndpoint::from_path(&src_dir).unwrap());
    let dest: Arc<dyn DestEndpoint> = Arc::new(FileEndpoint::from_path(&dst_dir).unwrap());

    let watcher = Watcher::start_local(
        Arc::clone(&source),
        WatchConfig {
            quiescence: Duration::from_millis(300),
            check_interval: Duration::from_millis(20),
            ..WatchConfig::default()
        },
        store.clone(),
    )
    .unwrap();

    let full = make_payload(500_000, 7);
    let expected_hash = hash_bytes(&full);
    let file_path = src_dir.join("growing.dng");

    // Write first 100 KB; must NOT emit during the debounce window.
    fs::write(&file_path, &full[..100_000]).unwrap();
    assert!(
        watcher
            .events()
            .recv_timeout(Duration::from_millis(140))
            .is_err(),
        "watcher emitted half-written 100 KB file prematurely"
    );

    // Grow 100 KB -> 500 KB; quiescence timer must reset and still hold.
    {
        let mut f = OpenOptions::new().append(true).open(&file_path).unwrap();
        f.write_all(&full[100_000..]).unwrap();
        f.sync_all().unwrap();
    }
    assert!(
        watcher
            .events()
            .recv_timeout(Duration::from_millis(140))
            .is_err(),
        "watcher emitted before quiescence window reset elapsed"
    );

    // Now wait for stabilized 500 KB event and transfer bit-accurately.
    let ev = watcher
        .events()
        .recv_timeout(Duration::from_secs(3))
        .expect("expected stabilized watch event");
    assert_eq!(ev.kind, WatchEventKind::Created);
    assert_eq!(ev.entry.key, "growing.dng");
    assert_eq!(ev.entry.size_bytes, Some(500_000));

    let engine = TransportEngine::new(TransportConfig::default(), Some(store.clone())).unwrap();
    let transform = Arc::new(PathTransform::from_template("{stem}.{ext}").unwrap());
    let report = engine
        .transfer_one(TransferRequest {
            source,
            destinations: vec![dest],
            entry: ev.entry.clone(),
            transform,
            mode: TransferMode::Copy,
            sequence: 1,
            resume: true,
        })
        .unwrap();
    assert!(report.is_ok());
    assert_eq!(report.blake3, Some(expected_hash));
    let (dst_hash, dst_len) = hash_file(&dst_dir.join("growing.dng")).unwrap();
    assert_eq!(dst_len, 500_000);
    assert_eq!(dst_hash, expected_hash);

    watcher.mark_seen(&ev.entry, report.blake3).unwrap();
    assert_eq!(store.summary().unwrap().seen_entries, 1);
    watcher.stop();
}

#[test]
fn edge_case_2_multisink_slow_failing_dest_isolation_and_resume() {
    let dir = TempDir::new().unwrap();
    let src_dir = dir.path().join("src");
    let dst_a_dir = dir.path().join("dst_a");
    let dst_b_dir = dir.path().join("dst_b");
    fs::create_dir_all(&src_dir).unwrap();

    // 600 KiB spans multiple chunks (chunk_bytes = 64 KiB) so Dest B fails mid-stream.
    let payload = make_payload(600 * 1024, 19);
    let expected_hash = hash_bytes(&payload);
    fs::write(src_dir.join("R001.DNG"), &payload).unwrap();

    let store = SeenStore::open(dir.path().join("journal.db")).unwrap();
    let engine = TransportEngine::new(
        TransportConfig {
            header_probe_bytes: 64 * 1024,
            chunk_size: 64 * 1024,
            in_flight_chunks: 4,
            ..TransportConfig::default()
        },
        Some(store.clone()),
    )
    .unwrap();

    let source: Arc<dyn SourceEndpoint> = Arc::new(FileEndpoint::from_path(&src_dir).unwrap());
    let dest_a = Arc::new(InstrumentedDest::new(
        FileEndpoint::from_path(&dst_a_dir).unwrap(),
    ));
    let dest_b = Arc::new(
        InstrumentedDest::new(FileEndpoint::from_path(&dst_b_dir).unwrap())
            .with_delay(Duration::from_millis(10)),
    );
    dest_b.fail_writes.store(true, Ordering::SeqCst);

    // Use AutoSuffix + Move: duplicating Dest A would create R001_1.dng, and
    // premature Move would delete the source while Dest B is still failed.
    let transform = Arc::new(
        PathTransform::compile(PathTransformConfig {
            template: "{stem}.{ext_lower}".to_owned(),
            collision: CollisionPolicy::AutoSuffix,
            ..PathTransformConfig::default()
        })
        .unwrap(),
    );

    let r1 = engine
        .transfer_batch(BatchTransferRequest {
            source: Arc::clone(&source),
            destinations: vec![
                Arc::clone(&dest_a) as Arc<dyn DestEndpoint>,
                Arc::clone(&dest_b) as Arc<dyn DestEndpoint>,
            ],
            entries: None,
            transform: Arc::clone(&transform),
            mode: TransferMode::Move,
            resume: true,
        })
        .unwrap();

    assert_eq!(r1.files_failed, 1);
    assert!(!r1.files[0].source_removed);
    assert!(
        src_dir.join("R001.DNG").exists(),
        "source must survive partial failure"
    );
    assert_eq!(
        r1.files[0].destinations[0].status,
        TransferStatus::Committed
    );
    assert_eq!(r1.files[0].destinations[1].status, TransferStatus::Failed);
    assert!(r1.files[0].destinations[1].retryable);

    // Dest A is bit-accurate; Dest B has zero partial or leftover staging files.
    let (a_hash, a_len) = hash_file(&dst_a_dir.join("R001.dng")).unwrap();
    assert_eq!((a_hash, a_len), (expected_hash, payload.len() as u64));
    assert_eq!(fs::read_dir(&dst_b_dir).unwrap().count(), 0);
    assert_eq!(dest_a.open_count.load(Ordering::SeqCst), 1);
    assert_eq!(dest_b.open_count.load(Ordering::SeqCst), 1);

    let retryable = store.list_retryable_transfers().unwrap();
    assert_eq!(retryable.len(), 1);
    assert_eq!(&retryable[0].outcome.dest_uri, dest_b.uri());

    // Heal Dest B and resume: ONLY Dest B is opened/retried; Dest A is untouched.
    dest_b.fail_writes.store(false, Ordering::SeqCst);
    let r2 = engine
        .transfer_batch(BatchTransferRequest {
            source,
            destinations: vec![
                Arc::clone(&dest_a) as Arc<dyn DestEndpoint>,
                Arc::clone(&dest_b) as Arc<dyn DestEndpoint>,
            ],
            entries: None,
            transform,
            mode: TransferMode::Move,
            resume: true,
        })
        .unwrap();

    assert_eq!(r2.files_succeeded, 1);
    assert_eq!(r2.files[0].destinations[0].status, TransferStatus::Skipped);
    assert_eq!(
        r2.files[0].destinations[1].status,
        TransferStatus::Committed
    );
    assert!(r2.files[0].source_removed);
    assert!(!src_dir.join("R001.DNG").exists());

    assert_eq!(
        dest_a.open_count.load(Ordering::SeqCst),
        1,
        "Dest A must not be reopened"
    );
    assert_eq!(dest_b.open_count.load(Ordering::SeqCst), 2);
    assert_eq!(
        fs::read_dir(&dst_a_dir).unwrap().count(),
        1,
        "no duplicate in Dest A"
    );
    let (b_hash, b_len) = hash_file(&dst_b_dir.join("R001.dng")).unwrap();
    assert_eq!((b_hash, b_len), (expected_hash, payload.len() as u64));

    let summary = store.summary().unwrap();
    assert_eq!(summary.committed, 2);
    assert_eq!(summary.failed, 0);
}

#[test]
fn edge_case_3_path_traversal_and_malicious_exif_rejected_before_dest_open() {
    let dir = TempDir::new().unwrap();
    let src_dir = dir.path().join("src");
    let dst_dir = dir.path().join("dst");
    fs::create_dir_all(&src_dir).unwrap();

    let evil_rel = build_jpeg_with_exif("../../etc/passwd", "2026:12:29 10:20:30");
    let evil_abs = build_jpeg_with_exif("/abs/path", "2026:12:29 10:20:30");
    let good = build_jpeg_with_exif("RICOH GR IIIx", "2026:12:29 10:20:30");
    fs::write(src_dir.join("evil_rel.jpg"), &evil_rel).unwrap();
    fs::write(src_dir.join("evil_abs.jpg"), &evil_abs).unwrap();
    fs::write(src_dir.join("good.JPG"), &good).unwrap();

    let source: Arc<dyn SourceEndpoint> = Arc::new(FileEndpoint::from_path(&src_dir).unwrap());
    let dest = Arc::new(InstrumentedDest::new(
        FileEndpoint::from_path(&dst_dir).unwrap(),
    ));
    let engine = TransportEngine::new(TransportConfig::default(), None).unwrap();
    let transform = Arc::new(
        PathTransform::compile(PathTransformConfig {
            template: "{yyyy}/{mm}/{dd}/{camera}/{stem}_{blake3_8}.{ext_lower}".to_owned(),
            transforms: vec![TransformStep::new(
                TransformTarget::Camera,
                TextTransform::Slugify,
            )],
            ..PathTransformConfig::default()
        })
        .unwrap(),
    );

    for bad_key in [
        "../../etc/passwd",
        "/abs/path",
        "bad\0.jpg",
        "evil_rel.jpg",
        "evil_abs.jpg",
    ] {
        let err = engine
            .transfer_one(TransferRequest {
                source: Arc::clone(&source),
                destinations: vec![Arc::clone(&dest) as Arc<dyn DestEndpoint>],
                entry: EntryMeta::new(bad_key),
                transform: Arc::clone(&transform),
                mode: TransferMode::Copy,
                sequence: 1,
                resume: false,
            })
            .unwrap_err();
        assert!(
            matches!(err, TransferError::PathTraversal { .. }),
            "expected PathTraversal for {bad_key:?}, got {err:?}"
        );
    }
    assert_eq!(dest.open_count.load(Ordering::SeqCst), 0);
    assert!(
        !dst_dir.exists(),
        "no destination directory should have been created"
    );

    // Valid EXIF JPEG resolves date, slugified camera, and streaming {blake3_8}.
    let good_hash = hash_bytes(&good);
    let report = engine
        .transfer_one(TransferRequest {
            source,
            destinations: vec![Arc::clone(&dest) as Arc<dyn DestEndpoint>],
            entry: EntryMeta::new("good.JPG"),
            transform,
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert!(report.is_ok());
    let expected_rel = format!(
        "2026/12/29/ricoh-gr-iiix/good_{}.jpg",
        good_hash.short_hex_8()
    );
    assert_eq!(
        report.destinations[0].dest_key.as_ref().unwrap().as_str(),
        expected_rel
    );
    assert_eq!(
        hash_file(&dst_dir.join(&expected_rel)).unwrap().0,
        good_hash
    );
}

#[test]
fn edge_case_4_http_range_coalescing_no_range_fallback_and_etag_watcher_restart() {
    let srv = LoopbackHttp::start(RangeMode::Supported);
    let uri = EndpointUri::parse(&srv.base_url).unwrap();
    let payload = make_payload(128 * 1024, 3);
    srv.put("a.jpg", payload.clone(), "\"a-v1\"");

    // (a) Coalesced multi-range read merges two nearby spans into 1 HTTP 206 request.
    let ep = HttpEndpoint::new(uri.clone(), HttpConfig::default()).unwrap();
    let key_a = RelPath::parse("a.jpg").unwrap();
    let coalesced = ep.open_random(&key_a).unwrap();
    let meter = IoMeter::new();
    let slices = read_vectored_coalesced(
        &*coalesced,
        &[
            ByteRange::new(100, 200).unwrap(),
            ByteRange::new(1000, 150).unwrap(),
        ],
        &RangeCoalescer::http_range(),
        Some(&meter),
        None,
    )
    .unwrap();
    assert_eq!(slices[0], &payload[100..300]);
    assert_eq!(slices[1], &payload[1000..1150]);
    assert_eq!(srv.range_requests.load(Ordering::SeqCst), 1);
    assert_eq!(srv.range_bytes_served.load(Ordering::SeqCst), 1050);
    assert_eq!(meter.snapshot().coalesced_spans, 1);

    // (b) ETag changing mid-read fails explicitly (HTTP 412).
    srv.put("a.jpg", make_payload(128 * 1024, 4), "\"a-v2\"");
    let mut buf = [0u8; 64];
    let err = coalesced.read_at(0, &mut buf).unwrap_err();
    assert!(err.to_string().contains("ETag changed"), "got {err}");

    // (c) Server without Range: explicit failure vs bounded BufferFull fallback.
    for mode in [RangeMode::AdvertiseNone, RangeMode::OmitAndIgnore] {
        srv.set_range_mode(mode);
        let strict = HttpEndpoint::new(uri.clone(), HttpConfig::default()).unwrap();
        assert!(matches!(
            strict.open_random(&key_a),
            Err(TransferError::RangeUnsupported(_))
        ));

        let too_small = HttpEndpoint::new(
            uri.clone(),
            HttpConfig {
                range_fallback: RangeFallbackPolicy::BufferFull(1024),
                ..HttpConfig::default()
            },
        )
        .unwrap();
        assert!(matches!(
            too_small.open_random(&key_a),
            Err(TransferError::RangeUnsupported(_))
        ));

        let fallback = HttpEndpoint::new(
            uri.clone(),
            HttpConfig {
                range_fallback: RangeFallbackPolicy::BufferFull(256 * 1024),
                ..HttpConfig::default()
            },
        )
        .unwrap();
        let src = fallback.open_random(&key_a).unwrap();
        assert_eq!(src.len(), Some(128 * 1024));
        let mut tail = [0u8; 32];
        src.read_exact_at(128 * 1024 - 32, &mut tail).unwrap();
        assert_eq!(&tail[..], &make_payload(128 * 1024, 4)[128 * 1024 - 32..]);
    }

    // (d) Remote HTTP ETag watcher + durable SQLite restart + 304 + selective update.
    srv.set_range_mode(RangeMode::Supported);
    let b_v1 = make_payload(4096, 11);
    srv.put("b.jpg", b_v1.clone(), "\"b-v1\"");

    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("watch.db");
    let dst_dir = dir.path().join("dst");
    let transform = Arc::new(
        PathTransform::compile(PathTransformConfig {
            template: "{stem}.{ext}".to_owned(),
            collision: CollisionPolicy::Overwrite,
            ..PathTransformConfig::default()
        })
        .unwrap(),
    );
    let watch_cfg = WatchConfig {
        quiescence: Duration::from_millis(80),
        poll_interval: Duration::from_millis(40),
        ..WatchConfig::default()
    };

    {
        let store = SeenStore::open(&db_path).unwrap();
        let engine = TransportEngine::new(TransportConfig::default(), Some(store.clone())).unwrap();
        let src: Arc<dyn SourceEndpoint> =
            Arc::new(HttpEndpoint::new(uri.clone(), HttpConfig::default()).unwrap());
        let dst: Arc<dyn DestEndpoint> = Arc::new(FileEndpoint::from_path(&dst_dir).unwrap());
        let watcher = Watcher::start_remote(Arc::clone(&src), watch_cfg, store).unwrap();

        let mut seen_keys = Vec::new();
        for _ in 0..2 {
            let ev = watcher
                .events()
                .recv_timeout(Duration::from_secs(3))
                .unwrap();
            let rep = engine
                .transfer_one(TransferRequest {
                    source: Arc::clone(&src),
                    destinations: vec![Arc::clone(&dst)],
                    entry: ev.entry.clone(),
                    transform: Arc::clone(&transform),
                    mode: TransferMode::Copy,
                    sequence: 1,
                    resume: true,
                })
                .unwrap();
            assert!(rep.is_ok());
            watcher.mark_seen(&ev.entry, rep.blake3).unwrap();
            seen_keys.push(ev.entry.key);
        }
        seen_keys.sort();
        assert_eq!(seen_keys, vec!["a.jpg", "b.jpg"]);

        // Wait for at least one 304 Not Modified poll so listing ETag is persisted.
        let deadline = Instant::now() + Duration::from_secs(2);
        while srv.not_modified.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(srv.not_modified.load(Ordering::SeqCst) > 0);
        watcher.stop();
    }

    // Restart watcher against the reopened SQLite DB: unchanged files must NOT re-emit.
    let gets_before = srv.full_gets.load(Ordering::SeqCst);
    let store2 = SeenStore::open(&db_path).unwrap();
    let engine2 = TransportEngine::new(TransportConfig::default(), Some(store2.clone())).unwrap();
    let src2: Arc<dyn SourceEndpoint> =
        Arc::new(HttpEndpoint::new(uri, HttpConfig::default()).unwrap());
    let dst2: Arc<dyn DestEndpoint> = Arc::new(FileEndpoint::from_path(&dst_dir).unwrap());
    let watcher2 = Watcher::start_remote(Arc::clone(&src2), watch_cfg, store2).unwrap();

    assert!(
        watcher2
            .events()
            .recv_timeout(Duration::from_millis(250))
            .is_err(),
        "unchanged files must not re-emit after restart"
    );
    assert_eq!(srv.full_gets.load(Ordering::SeqCst), gets_before);

    // Mutate only b.jpg's ETag -> only b.jpg is emitted as Modified and copied.
    let b_v2 = make_payload(8192, 22);
    srv.put("b.jpg", b_v2.clone(), "\"b-v2\"");
    let ev = watcher2
        .events()
        .recv_timeout(Duration::from_secs(3))
        .expect("expected Modified event for b.jpg");
    assert_eq!(ev.kind, WatchEventKind::Modified);
    assert_eq!(ev.entry.key, "b.jpg");
    assert_eq!(ev.entry.etag.as_deref(), Some("\"b-v2\""));
    let rep = engine2
        .transfer_one(TransferRequest {
            source: src2,
            destinations: vec![dst2],
            entry: ev.entry.clone(),
            transform,
            mode: TransferMode::Copy,
            sequence: 1,
            resume: true,
        })
        .unwrap();
    assert!(rep.is_ok());
    watcher2.mark_seen(&ev.entry, rep.blake3).unwrap();
    assert_eq!(
        hash_file(&dst_dir.join("b.jpg")).unwrap().0,
        hash_bytes(&b_v2)
    );
    assert!(
        watcher2
            .events()
            .recv_timeout(Duration::from_millis(200))
            .is_err(),
        "a.jpg must not be re-emitted"
    );
    watcher2.stop();
}

/// In-memory `Sequential(1)` source that holds `bulk_00.bin` on a gate until
/// foreground requests have proven they complete ahead of all queued bulk work.
struct GatedSource {
    uri: EndpointUri,
    bulk_started: Mutex<bool>,
    bulk_started_cv: Condvar,
    release_bulk: Mutex<bool>,
    release_bulk_cv: Condvar,
    order: Mutex<Vec<String>>,
}

impl GatedSource {
    fn new() -> Self {
        Self {
            uri: EndpointUri::parse("file:///virtual-gated").unwrap(),
            bulk_started: Mutex::new(false),
            bulk_started_cv: Condvar::new(),
            release_bulk: Mutex::new(false),
            release_bulk_cv: Condvar::new(),
            order: Mutex::new(Vec::new()),
        }
    }

    fn wait_bulk_started(&self) {
        let mut g = self.bulk_started.lock().unwrap();
        while !*g {
            g = self.bulk_started_cv.wait(g).unwrap();
        }
    }

    fn release(&self) {
        *self.release_bulk.lock().unwrap() = true;
        self.release_bulk_cv.notify_all();
    }
}

impl SourceEndpoint for GatedSource {
    fn uri(&self) -> &EndpointUri {
        &self.uri
    }

    fn concurrency(&self) -> usize {
        1
    }

    fn list(&self, _if_none_match: Option<&str>) -> Result<ListingResult, TransferError> {
        Ok(ListingResult::Entries {
            entries: Vec::new(),
            etag: None,
        })
    }

    fn stat(&self, key: &RelPath) -> Result<Option<EntryMeta>, TransferError> {
        Ok(Some(EntryMeta {
            key: key.to_string(),
            size_bytes: Some(key.as_str().len() as u64),
            mtime_ns: None,
            etag: None,
            blake3: None,
        }))
    }

    fn open_stream(&self, key: &RelPath) -> Result<OpenedStream, TransferError> {
        if key.as_str() == "bulk_00.bin" {
            *self.bulk_started.lock().unwrap() = true;
            self.bulk_started_cv.notify_all();
            let mut rel = self.release_bulk.lock().unwrap();
            while !*rel {
                rel = self.release_bulk_cv.wait(rel).unwrap();
            }
        }
        self.order.lock().unwrap().push(key.to_string());
        let data = key.as_str().as_bytes().to_vec();
        Ok(OpenedStream {
            meta: EntryMeta {
                key: key.to_string(),
                size_bytes: Some(data.len() as u64),
                mtime_ns: None,
                etag: None,
                blake3: None,
            },
            reader: Box::new(Cursor::new(data)),
        })
    }

    fn open_random(&self, key: &RelPath) -> Result<Arc<dyn ByteSource>, TransferError> {
        self.order.lock().unwrap().push(format!("random:{key}"));
        Ok(Arc::new(MemorySource::from(
            key.as_str().as_bytes().to_vec(),
        )))
    }
}

#[test]
fn edge_case_5_foreground_preemption_during_saturated_bulk_batch() {
    let dir = TempDir::new().unwrap();
    let dst_dir = dir.path().join("dst");
    let engine = Arc::new(
        TransportEngine::new(
            TransportConfig {
                threads: Some(1),
                ..TransportConfig::default()
            },
            None,
        )
        .unwrap(),
    );
    let source = Arc::new(GatedSource::new());
    let dest: Arc<dyn DestEndpoint> = Arc::new(FileEndpoint::from_path(&dst_dir).unwrap());
    let transform = Arc::new(PathTransform::from_template("{stem}.{ext}").unwrap());

    let bulk_entries: Vec<EntryMeta> = (0..10)
        .map(|i| EntryMeta::new(format!("bulk_{i:02}.bin")))
        .collect();

    let eng_b = Arc::clone(&engine);
    let src_b: Arc<dyn SourceEndpoint> = source.clone();
    let dst_b = Arc::clone(&dest);
    let tx_b = Arc::clone(&transform);
    let batch_handle = thread::spawn(move || {
        eng_b
            .transfer_batch(BatchTransferRequest {
                source: src_b,
                destinations: vec![dst_b],
                entries: Some(bulk_entries),
                transform: tx_b,
                mode: TransferMode::Copy,
                resume: false,
            })
            .unwrap()
    });

    // Wait until bulk_00 is occupying the sole bulk worker & Sequential(1) slot,
    // and give the producer a moment to fill the bounded bulk queue (cap = 2).
    source.wait_bulk_started();
    thread::sleep(Duration::from_millis(50));

    // Both open_random and transfer_one must succeed immediately without deadlock
    // while bulk_00 is still blocked!
    let rand = engine
        .open_random(
            Arc::clone(&source) as Arc<dyn SourceEndpoint>,
            RelPath::parse("preview.bin").unwrap(),
        )
        .unwrap();
    let mut buf = vec![0u8; 11];
    rand.read_exact_at(0, &mut buf).unwrap();
    assert_eq!(&buf, b"preview.bin");

    let fg_rep = engine
        .transfer_one(TransferRequest {
            source: Arc::clone(&source) as Arc<dyn SourceEndpoint>,
            destinations: vec![dest],
            entry: EntryMeta::new("fg.bin"),
            transform,
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert!(fg_rep.is_ok());
    assert_eq!(fs::read(dst_dir.join("fg.bin")).unwrap(), b"fg.bin");

    // Release bulk gate and confirm all 10 bulk items complete behind foreground.
    source.release();
    let batch_rep = batch_handle.join().unwrap();
    assert_eq!(batch_rep.files_succeeded, 10);

    let order = source.order.lock().unwrap().clone();
    assert_eq!(order[0], "random:preview.bin");
    assert_eq!(order[1], "fg.bin");
    assert_eq!(order.len(), 12);
}

#[test]
fn http_put_webdav_move_and_stream_download() {
    let srv = LoopbackHttp::start(RangeMode::Supported);
    let uri = EndpointUri::parse(&srv.base_url).unwrap();
    let dir = TempDir::new().unwrap();
    let src_dir = dir.path().join("src");
    let dl_dir = dir.path().join("dl");
    fs::create_dir_all(&src_dir).unwrap();

    let payload = make_payload(256 * 1024, 99);
    let expected_hash = hash_bytes(&payload);
    fs::write(src_dir.join("big.bin"), &payload).unwrap();

    let engine = TransportEngine::new(TransportConfig::default(), None).unwrap();

    // Upload via WebDAV staged PUT + MKCOL + MOVE.
    let file_src: Arc<dyn SourceEndpoint> = Arc::new(FileEndpoint::from_path(&src_dir).unwrap());
    let webdav_dst: Arc<dyn DestEndpoint> = Arc::new(
        HttpEndpoint::new(
            uri.clone(),
            HttpConfig {
                upload_mode: HttpUploadMode::WebDavMove,
                webdav_mkcol: true,
                ..HttpConfig::default()
            },
        )
        .unwrap(),
    );
    let up = engine
        .transfer_batch(BatchTransferRequest {
            source: Arc::clone(&file_src),
            destinations: vec![webdav_dst],
            entries: None,
            transform: Arc::new(PathTransform::from_template("nested/dir/{stem}.{ext}").unwrap()),
            mode: TransferMode::Copy,
            resume: false,
        })
        .unwrap();
    assert_eq!(up.files_succeeded, 1, "upload failed: {up:?}");
    let stored = srv.get_obj("nested/dir/big.bin").expect("uploaded object");
    assert_eq!(stored.data, payload);
    assert_eq!(
        stored.blake3_hdr.as_deref(),
        Some(expected_hash.to_hex().as_str())
    );
    assert_eq!(
        srv.state.lock().unwrap().mkcols,
        vec!["nested/", "nested/dir/"]
    );

    // Also verify plain HTTP PUT + SkipIfSameHash using X-Mudroom-Blake3.
    let put_dst: Arc<dyn DestEndpoint> =
        Arc::new(HttpEndpoint::new(uri.clone(), HttpConfig::default()).unwrap());
    let put_rep = engine
        .transfer_one(TransferRequest {
            source: Arc::clone(&file_src),
            destinations: vec![put_dst],
            entry: EntryMeta::new("big.bin"),
            transform: Arc::new(PathTransform::from_template("nested/dir/{stem}.{ext}").unwrap()),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert_eq!(put_rep.destinations[0].status, TransferStatus::Skipped);

    // Download back via single-read streaming HTTP GET (striped reader moves to libimg-io).
    let gets_before = srv.full_gets.load(Ordering::SeqCst);
    let http_src: Arc<dyn SourceEndpoint> =
        Arc::new(HttpEndpoint::new(uri, HttpConfig::default()).unwrap());
    let file_dst: Arc<dyn DestEndpoint> = Arc::new(FileEndpoint::from_path(&dl_dir).unwrap());
    let dl = engine
        .transfer_batch(BatchTransferRequest {
            source: http_src,
            destinations: vec![file_dst],
            entries: None,
            transform: Arc::new(PathTransform::from_template("{src_dir}/{stem}.{ext}").unwrap()),
            mode: TransferMode::Copy,
            resume: false,
        })
        .unwrap();
    assert_eq!(dl.files_succeeded, 1, "download failed: {dl:?}");
    assert_eq!(srv.full_gets.load(Ordering::SeqCst) - gets_before, 1);
    assert_eq!(dl.total_bytes_read, payload.len() as u64);
    assert_eq!(
        hash_file(&dl_dir.join("nested/dir/big.bin")).unwrap().0,
        expected_hash
    );
}

#[test]
fn move_never_deletes_source_when_dest_resolves_to_same_object() {
    let dir = TempDir::new().unwrap();
    let photos = dir.path().join("photos");
    let sub = photos.join("2026");
    let backup = dir.path().join("backup");
    fs::create_dir_all(&sub).unwrap();

    let payload = make_payload(8192, 0x42);
    let expected = hash_bytes(&payload);
    fs::write(photos.join("a.dng"), &payload).unwrap();
    fs::write(sub.join("b.dng"), &payload).unwrap();

    let store = SeenStore::open(dir.path().join("journal.db")).unwrap();
    let engine = TransportEngine::new(TransportConfig::default(), Some(store.clone())).unwrap();

    let skip_tf = Arc::new(PathTransform::compile(PathTransformConfig::default()).unwrap());
    let overwrite_tf = Arc::new(
        PathTransform::compile(PathTransformConfig {
            collision: CollisionPolicy::Overwrite,
            ..PathTransformConfig::default()
        })
        .unwrap(),
    );

    // 1. Same directory with SkipIfSameHash.
    let rep = engine
        .transfer_batch(BatchTransferRequest {
            source: Arc::new(FileEndpoint::from_path(&photos).unwrap()),
            destinations: vec![Arc::new(FileEndpoint::from_path(&photos).unwrap())],
            entries: None,
            transform: Arc::clone(&skip_tf),
            mode: TransferMode::Move,
            resume: true,
        })
        .unwrap();
    assert_eq!(rep.files_succeeded, 2, "{rep:?}");
    assert!(rep.files.iter().all(|f| !f.source_removed));
    assert_eq!(hash_file(&photos.join("a.dng")).unwrap().0, expected);
    assert_eq!(hash_file(&sub.join("b.dng")).unwrap().0, expected);

    // 2. All-skipped resume branch (journal already has Skipped records).
    let rep_resume = engine
        .transfer_batch(BatchTransferRequest {
            source: Arc::new(FileEndpoint::from_path(&photos).unwrap()),
            destinations: vec![Arc::new(FileEndpoint::from_path(&photos).unwrap())],
            entries: None,
            transform: Arc::clone(&skip_tf),
            mode: TransferMode::Move,
            resume: true,
        })
        .unwrap();
    assert_eq!(rep_resume.files_succeeded, 2);
    assert!(
        rep_resume
            .files
            .iter()
            .all(|f| f.bytes_read == 0 && !f.source_removed)
    );
    assert_eq!(hash_file(&photos.join("a.dng")).unwrap().0, expected);

    // 3. Same directory with Overwrite (persists in place, must not unlink).
    let rep_ow = engine
        .transfer_batch(BatchTransferRequest {
            source: Arc::new(FileEndpoint::from_path(&photos).unwrap()),
            destinations: vec![Arc::new(FileEndpoint::from_path(&photos).unwrap())],
            entries: None,
            transform: Arc::clone(&overwrite_tf),
            mode: TransferMode::Move,
            resume: false,
        })
        .unwrap();
    assert_eq!(rep_ow.files_succeeded, 2);
    assert!(rep_ow.files.iter().all(|f| !f.source_removed));
    assert_eq!(hash_file(&photos.join("a.dng")).unwrap().0, expected);

    // 4. Single-file source moved into its own parent directory.
    let rep_single = engine
        .transfer_batch(BatchTransferRequest {
            source: Arc::new(FileEndpoint::from_path(photos.join("a.dng")).unwrap()),
            destinations: vec![Arc::new(FileEndpoint::from_path(&photos).unwrap())],
            entries: None,
            transform: Arc::clone(&skip_tf),
            mode: TransferMode::Move,
            resume: false,
        })
        .unwrap();
    assert_eq!(rep_single.files_succeeded, 1);
    assert!(!rep_single.files[0].source_removed);
    assert_eq!(hash_file(&photos.join("a.dng")).unwrap().0, expected);

    // 5. Overlapping template: /photos/2026 -> /photos with "2026/{stem}.{ext}".
    let overlap_tf = Arc::new(
        PathTransform::compile(PathTransformConfig {
            template: "2026/{stem}.{ext}".to_owned(),
            ..PathTransformConfig::default()
        })
        .unwrap(),
    );
    let rep_overlap = engine
        .transfer_batch(BatchTransferRequest {
            source: Arc::new(FileEndpoint::from_path(&sub).unwrap()),
            destinations: vec![Arc::new(FileEndpoint::from_path(&photos).unwrap())],
            entries: None,
            transform: overlap_tf,
            mode: TransferMode::Move,
            resume: false,
        })
        .unwrap();
    assert_eq!(rep_overlap.files_succeeded, 1);
    assert!(!rep_overlap.files[0].source_removed);
    assert_eq!(hash_file(&sub.join("b.dng")).unwrap().0, expected);

    // 6. Symlinked root pointing to the same directory.
    #[cfg(unix)]
    {
        let link = dir.path().join("photos_link");
        std::os::unix::fs::symlink(&photos, &link).unwrap();
        let rep_link = engine
            .transfer_batch(BatchTransferRequest {
                source: Arc::new(FileEndpoint::from_path(&link).unwrap()),
                destinations: vec![Arc::new(FileEndpoint::from_path(&photos).unwrap())],
                entries: None,
                transform: Arc::clone(&skip_tf),
                mode: TransferMode::Move,
                resume: false,
            })
            .unwrap();
        assert_eq!(rep_link.files_succeeded, 2);
        assert!(rep_link.files.iter().all(|f| !f.source_removed));
        assert_eq!(hash_file(&photos.join("a.dng")).unwrap().0, expected);
    }

    // 7. 1 -> 2 move (/photos -> /photos, /backup) keeps /photos and writes /backup.
    let rep_fanout = engine
        .transfer_batch(BatchTransferRequest {
            source: Arc::new(FileEndpoint::from_path(&photos).unwrap()),
            destinations: vec![
                Arc::new(FileEndpoint::from_path(&photos).unwrap()),
                Arc::new(FileEndpoint::from_path(&backup).unwrap()),
            ],
            entries: None,
            transform: Arc::clone(&skip_tf),
            mode: TransferMode::Move,
            resume: false,
        })
        .unwrap();
    assert_eq!(rep_fanout.files_succeeded, 2);
    assert!(rep_fanout.files.iter().all(|f| !f.source_removed));
    assert_eq!(hash_file(&photos.join("a.dng")).unwrap().0, expected);
    assert_eq!(hash_file(&backup.join("a.dng")).unwrap().0, expected);

    // 8. Same-URL HTTP move keeps the remote object intact.
    let srv = LoopbackHttp::start(RangeMode::Supported);
    srv.put("a.dng", payload.clone(), "\"v1\"");
    let http_uri = EndpointUri::parse(&srv.base_url).unwrap();
    let rep_http = engine
        .transfer_batch(BatchTransferRequest {
            source: Arc::new(HttpEndpoint::new(http_uri.clone(), HttpConfig::default()).unwrap()),
            destinations: vec![Arc::new(
                HttpEndpoint::new(http_uri, HttpConfig::default()).unwrap(),
            )],
            entries: None,
            transform: skip_tf,
            mode: TransferMode::Move,
            resume: false,
        })
        .unwrap();
    assert_eq!(rep_http.files_succeeded, 1, "{rep_http:?}");
    assert!(!rep_http.files[0].source_removed);
    assert_eq!(srv.get_obj("a.dng").unwrap().data, payload);
}

#[test]
fn move_resume_retransfers_deleted_dest_and_rejects_etag_drift() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let dst = dir.path().join("dst");
    fs::create_dir_all(&src).unwrap();
    let payload = make_payload(4096, 0x77);
    let expected = hash_bytes(&payload);
    fs::write(src.join("a.dng"), &payload).unwrap();

    let store = SeenStore::open(dir.path().join("j.db")).unwrap();
    let engine = TransportEngine::new(TransportConfig::default(), Some(store.clone())).unwrap();
    let tf = Arc::new(PathTransform::compile(PathTransformConfig::default()).unwrap());

    let cp = engine
        .transfer_batch(BatchTransferRequest {
            source: Arc::new(FileEndpoint::from_path(&src).unwrap()),
            destinations: vec![Arc::new(FileEndpoint::from_path(&dst).unwrap())],
            entries: None,
            transform: Arc::clone(&tf),
            mode: TransferMode::Copy,
            resume: true,
        })
        .unwrap();
    assert_eq!(cp.files_succeeded, 1);

    // Delete the destination copy after journaling, then run Move with resume.
    fs::remove_file(dst.join("a.dng")).unwrap();
    let mv = engine
        .transfer_batch(BatchTransferRequest {
            source: Arc::new(FileEndpoint::from_path(&src).unwrap()),
            destinations: vec![Arc::new(FileEndpoint::from_path(&dst).unwrap())],
            entries: None,
            transform: Arc::clone(&tf),
            mode: TransferMode::Move,
            resume: true,
        })
        .unwrap();
    assert_eq!(mv.files_succeeded, 1, "{mv:?}");
    assert_eq!(mv.files[0].bytes_read, payload.len() as u64);
    assert!(mv.files[0].source_removed);
    assert!(!src.join("a.dng").exists());
    assert_eq!(hash_file(&dst.join("a.dng")).unwrap().0, expected);

    // ETag drift between listed entry and open_stream() must return EtagChanged.
    let srv = LoopbackHttp::start(RangeMode::Supported);
    srv.put("drift.jpg", b"new-bytes".to_vec(), "\"v2\"");
    let http_uri = EndpointUri::parse(&srv.base_url).unwrap();
    let err = engine
        .transfer_one(TransferRequest {
            source: Arc::new(HttpEndpoint::new(http_uri, HttpConfig::default()).unwrap()),
            destinations: vec![Arc::new(FileEndpoint::from_path(&dst).unwrap())],
            entry: EntryMeta {
                key: "drift.jpg".to_owned(),
                size_bytes: Some(9),
                mtime_ns: None,
                etag: Some("\"v1\"".to_owned()),
                blake3: None,
            },
            transform: tf,
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap_err();
    assert!(
        matches!(err, TransferError::EtagChanged { .. }),
        "expected EtagChanged, got {err:?}"
    );
}

#[test]
fn local_watcher_detects_moved_in_directory_rename_and_symlink_root() {
    let dir = TempDir::new().unwrap();
    let real_drop = dir.path().join("drop_real");
    let staging = dir.path().join("staging_shoot");
    fs::create_dir_all(&real_drop).unwrap();
    fs::create_dir_all(&staging).unwrap();
    fs::write(staging.join("nested.jpg"), make_payload(1024, 9)).unwrap();

    #[cfg(unix)]
    let watch_path = {
        let link = dir.path().join("drop_link");
        std::os::unix::fs::symlink(&real_drop, &link).unwrap();
        link
    };
    #[cfg(not(unix))]
    let watch_path = real_drop.clone();

    let source = Arc::new(FileEndpoint::from_path(&watch_path).unwrap());
    let cursor = SeenStore::open_in_memory().unwrap();
    let watcher = Watcher::start_local(
        source,
        WatchConfig {
            quiescence: Duration::from_millis(60),
            check_interval: Duration::from_millis(15),
            emit_initial: true,
            ..WatchConfig::default()
        },
        cursor,
    )
    .unwrap();

    // Move a pre-populated directory into the watched root (only a dir event fires).
    fs::rename(&staging, real_drop.join("shoot")).unwrap();
    let ev = watcher
        .events()
        .recv_timeout(Duration::from_secs(3))
        .expect("moved-in directory file should be emitted");
    assert_eq!(ev.kind, WatchEventKind::Created);
    assert_eq!(ev.entry.key, "shoot/nested.jpg");
    assert_eq!(ev.entry.size_bytes, Some(1024));

    // Rename the file and confirm both Removed (old) and Created (new) arrive.
    fs::rename(
        real_drop.join("shoot/nested.jpg"),
        real_drop.join("shoot/renamed.jpg"),
    )
    .unwrap();
    let mut saw_removed = false;
    let mut saw_created = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while (!saw_removed || !saw_created) && Instant::now() < deadline {
        if let Ok(next) = watcher.events().recv_timeout(Duration::from_millis(100)) {
            if next.kind == WatchEventKind::Removed && next.entry.key == "shoot/nested.jpg" {
                saw_removed = true;
            }
            if next.kind == WatchEventKind::Created && next.entry.key == "shoot/renamed.jpg" {
                saw_created = true;
            }
        }
    }
    assert!(saw_removed, "expected Removed event for renamed-away file");
    assert!(saw_created, "expected Created event for renamed file");
    watcher.stop();
}

struct ScriptedRemoteSource {
    uri: EndpointUri,
    polls: AtomicUsize,
    delay: Duration,
    responses: Vec<ListingResult>,
}

impl SourceEndpoint for ScriptedRemoteSource {
    fn uri(&self) -> &EndpointUri {
        &self.uri
    }

    fn concurrency(&self) -> usize {
        1
    }

    fn list(&self, _if_none_match: Option<&str>) -> Result<ListingResult, TransferError> {
        let idx = self.polls.fetch_add(1, Ordering::SeqCst);
        if idx == 0 && !self.delay.is_zero() {
            thread::sleep(self.delay);
        }
        let chosen = self
            .responses
            .get(idx)
            .or_else(|| self.responses.last())
            .expect("non-empty scripted responses");
        Ok(chosen.clone())
    }

    fn stat(&self, _key: &RelPath) -> Result<Option<EntryMeta>, TransferError> {
        Ok(None)
    }

    fn open_stream(&self, key: &RelPath) -> Result<OpenedStream, TransferError> {
        Err(TransferError::NotFound(key.to_string()))
    }

    fn open_random(&self, key: &RelPath) -> Result<Arc<dyn ByteSource>, TransferError> {
        Err(TransferError::NotFound(key.to_string()))
    }
}

#[test]
fn remote_watcher_slow_list_respects_quiescence_and_initial_304_does_not_swallow() {
    let mk_entry = |key: &str, size: u64, etag: &str| EntryMeta {
        key: key.to_owned(),
        size_bytes: Some(size),
        mtime_ns: None,
        etag: Some(etag.to_owned()),
        blake3: None,
    };

    // (a) Poll 1 takes 110ms (> quiescence 50ms) and sees 100B; poll 2 sees 200B.
    //     100B must NOT be emitted prematurely on poll 1.
    let slow_src = Arc::new(ScriptedRemoteSource {
        uri: EndpointUri::parse("https://example.invalid/slow").unwrap(),
        polls: AtomicUsize::new(0),
        delay: Duration::from_millis(110),
        responses: vec![
            ListingResult::Entries {
                entries: vec![mk_entry("grow.dng", 100, "\"v1\"")],
                etag: Some("\"l1\"".to_owned()),
            },
            ListingResult::Entries {
                entries: vec![mk_entry("grow.dng", 200, "\"v2\"")],
                etag: Some("\"l2\"".to_owned()),
            },
            ListingResult::NotModified,
        ],
    });
    let w1 = Watcher::start_remote(
        slow_src,
        WatchConfig {
            quiescence: Duration::from_millis(50),
            poll_interval: Duration::from_millis(20),
            emit_initial: true,
            ..WatchConfig::default()
        },
        SeenStore::open_in_memory().unwrap(),
    )
    .unwrap();
    let ev1 = w1
        .events()
        .recv_timeout(Duration::from_secs(3))
        .expect("stable 200B entry should emit");
    assert_eq!(ev1.entry.key, "grow.dng");
    assert_eq!(
        ev1.entry.size_bytes,
        Some(200),
        "slow first list() must not bypass quiescence and emit 100B"
    );
    w1.stop();

    // (b) Initial 304 NotModified with emit_initial=false must NOT swallow the
    //     first subsequent 200 Entries response.
    let nm_src = Arc::new(ScriptedRemoteSource {
        uri: EndpointUri::parse("https://example.invalid/nm").unwrap(),
        polls: AtomicUsize::new(0),
        delay: Duration::ZERO,
        responses: vec![
            ListingResult::NotModified,
            ListingResult::Entries {
                entries: vec![mk_entry("new.jpg", 42, "\"n1\"")],
                etag: Some("\"l2\"".to_owned()),
            },
            ListingResult::NotModified,
        ],
    });
    let w2 = Watcher::start_remote(
        nm_src,
        WatchConfig {
            quiescence: Duration::from_millis(40),
            poll_interval: Duration::from_millis(20),
            emit_initial: false,
            ..WatchConfig::default()
        },
        SeenStore::open_in_memory().unwrap(),
    )
    .unwrap();
    let ev2 = w2
        .events()
        .recv_timeout(Duration::from_secs(3))
        .expect("new entry after initial 304 must be emitted");
    assert_eq!(ev2.entry.key, "new.jpg");
    assert_eq!(ev2.entry.size_bytes, Some(42));
    w2.stop();
}

#[test]
fn header_probe_skip_and_default_thread_cap() {
    let dir = TempDir::new().unwrap();
    let src_dir = dir.path().join("src");
    let dst_plain = dir.path().join("dst_plain");
    let dst_exif = dir.path().join("dst_exif");
    fs::create_dir_all(&src_dir).unwrap();
    let jpg = build_jpeg_with_exif("RICOH GR IV", "2026:12:29 12:00:00");
    fs::write(src_dir.join("shot.jpg"), &jpg).unwrap();

    let engine = TransportEngine::new(TransportConfig::default(), None).unwrap();
    assert!(engine.threads() >= 1 && engine.threads() <= MAX_DEFAULT_THREADS);

    let src: Arc<dyn SourceEndpoint> = Arc::new(FileEndpoint::from_path(&src_dir).unwrap());
    let plain = engine
        .transfer_one(TransferRequest {
            source: Arc::clone(&src),
            destinations: vec![Arc::new(FileEndpoint::from_path(&dst_plain).unwrap())],
            entry: EntryMeta::new("shot.jpg"),
            transform: Arc::new(PathTransform::from_template("{src_dir}/{stem}.{ext}").unwrap()),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert!(plain.is_ok());
    assert!(
        !plain.header_probed,
        "non-EXIF template must skip HeaderRing probe"
    );
    assert_eq!(fs::read(dst_plain.join("shot.jpg")).unwrap(), jpg);

    let exif = engine
        .transfer_one(TransferRequest {
            source: src,
            destinations: vec![Arc::new(FileEndpoint::from_path(&dst_exif).unwrap())],
            entry: EntryMeta::new("shot.jpg"),
            transform: Arc::new(PathTransform::from_template("{yyyy}/{stem}.{ext}").unwrap()),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert!(exif.is_ok());
    assert!(exif.header_probed, "EXIF template must probe header");
    assert_eq!(fs::read(dst_exif.join("2026/shot.jpg")).unwrap(), jpg);
}

#[test]
fn local_watcher_emit_initial_false_seeds_and_dir_removal_emits_removed() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("watch");
    let outside = dir.path().join("outside");
    let sub = root.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(root.join("existing.jpg"), b"old").unwrap();
    fs::write(sub.join("inside.jpg"), b"nested").unwrap();

    let src = Arc::new(FileEndpoint::from_path(&root).unwrap());
    let w = Watcher::start_local(
        src,
        WatchConfig {
            quiescence: Duration::from_millis(60),
            check_interval: Duration::from_millis(15),
            emit_initial: false,
            ..WatchConfig::default()
        },
        SeenStore::open_in_memory().unwrap(),
    )
    .unwrap();

    // Pre-existing files must not emit Created, even when a new dir triggers a rescan.
    assert!(w.events().recv_timeout(Duration::from_millis(180)).is_err());
    let incoming = dir.path().join("incoming");
    fs::create_dir_all(&incoming).unwrap();
    fs::write(incoming.join("fresh.jpg"), b"new").unwrap();
    fs::rename(&incoming, root.join("incoming")).unwrap();

    let ev = w.events().recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(
        (ev.kind, ev.entry.key.as_str()),
        (WatchEventKind::Created, "incoming/fresh.jpg")
    );
    assert!(
        w.events().recv_timeout(Duration::from_millis(150)).is_err(),
        "rescan must not emit pre-existing seeded files"
    );

    // Moving a tracked subdirectory away must emit Removed for its nested file.
    fs::rename(&sub, &outside).unwrap();
    let rm = w.events().recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(
        (rm.kind, rm.entry.key.as_str()),
        (WatchEventKind::Removed, "sub/inside.jpg")
    );
    w.stop();
}

#[test]
fn move_rejects_size_drift_and_preserves_source_on_resume() {
    let dir = TempDir::new().unwrap();
    let src_dir = dir.path().join("src");
    let dst_a_dir = dir.path().join("dst_a");
    let dst_b_dir = dir.path().join("dst_b");
    fs::create_dir_all(&src_dir).unwrap();
    let src_file = src_dir.join("a.dng");
    let v1 = make_payload(1000, 1);
    let v2 = make_payload(500, 2);
    fs::write(&src_file, &v1).unwrap();

    let store = SeenStore::open(dir.path().join("j.db")).unwrap();
    let engine = TransportEngine::new(TransportConfig::default(), Some(store.clone())).unwrap();
    let src: Arc<dyn SourceEndpoint> = Arc::new(FileEndpoint::from_path(&src_dir).unwrap());
    let dst_a: Arc<dyn DestEndpoint> = Arc::new(FileEndpoint::from_path(&dst_a_dir).unwrap());
    let dst_b: Arc<dyn DestEndpoint> = Arc::new(FileEndpoint::from_path(&dst_b_dir).unwrap());
    let tx = Arc::new(PathTransform::from_template("{stem}.{ext}").unwrap());

    // Complete dest A with the original 1,000 B snapshot.
    let listed = src
        .stat(&RelPath::parse("a.dng").unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(listed.size_bytes, Some(1000));
    let r1 = engine
        .transfer_one(TransferRequest {
            source: Arc::clone(&src),
            destinations: vec![Arc::clone(&dst_a)],
            entry: listed.clone(),
            transform: Arc::clone(&tx),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert!(r1.is_ok());

    // Source shrinks to 500 B between list()/resume check and open_stream().
    fs::write(&src_file, &v2).unwrap();
    let err = engine
        .transfer_one(TransferRequest {
            source: src,
            destinations: vec![dst_a, dst_b],
            entry: listed,
            transform: tx,
            mode: TransferMode::Move,
            sequence: 1,
            resume: true,
        })
        .unwrap_err();
    assert!(matches!(err, TransferError::SizeMismatch(_)), "got {err:?}");
    assert!(err.is_retryable());
    assert_eq!(fs::read(&src_file).unwrap(), v2, "source must be preserved");
    assert_eq!(fs::read(dst_a_dir.join("a.dng")).unwrap(), v1);
    assert!(
        !dst_b_dir.join("a.dng").exists(),
        "dest B must not commit drifted bytes"
    );
    assert_eq!(store.list_retryable_transfers().unwrap().len(), 1);
}

#[test]
fn plan_resume_preserves_sequence_numbers_matching_transfer_batch() {
    let dir = TempDir::new().unwrap();
    let src_dir = dir.path().join("src");
    let dst_dir = dir.path().join("dst");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(src_dir.join("a.jpg"), b"aaaa").unwrap();
    fs::write(src_dir.join("b.jpg"), b"bbbbbb").unwrap();

    let store = SeenStore::open(dir.path().join("j.db")).unwrap();
    let engine = TransportEngine::new(TransportConfig::default(), Some(store)).unwrap();
    let src: Arc<dyn SourceEndpoint> = Arc::new(FileEndpoint::from_path(&src_dir).unwrap());
    let dst: Arc<dyn DestEndpoint> = Arc::new(FileEndpoint::from_path(&dst_dir).unwrap());
    let tx = Arc::new(PathTransform::from_template("{seq:03}.{ext}").unwrap());

    let a_meta = src
        .stat(&RelPath::parse("a.jpg").unwrap())
        .unwrap()
        .unwrap();
    let r = engine
        .transfer_one(TransferRequest {
            source: Arc::clone(&src),
            destinations: vec![Arc::clone(&dst)],
            entry: a_meta,
            transform: Arc::clone(&tx),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert!(r.is_ok());

    let plan = engine
        .plan(
            &*src,
            &[dst.uri().clone()],
            &tx,
            TransferMode::Copy,
            true,
            false,
        )
        .unwrap();
    assert_eq!(plan.items.len(), 1);
    assert_eq!(plan.items[0].source_entry.key, "b.jpg");
    assert_eq!(plan.items[0].destinations[0].dest_key.as_str(), "002.jpg");
    assert_eq!(plan.total_known_bytes, 6);
    assert_eq!(plan.skipped.len(), 1);

    let batch = engine
        .transfer_batch(BatchTransferRequest {
            source: src,
            destinations: vec![dst],
            entries: None,
            transform: tx,
            mode: TransferMode::Copy,
            resume: true,
        })
        .unwrap();
    assert_eq!(batch.files_succeeded, 2);
    assert_eq!(fs::read(dst_dir.join("001.jpg")).unwrap(), b"aaaa");
    assert_eq!(fs::read(dst_dir.join("002.jpg")).unwrap(), b"bbbbbb");
}
