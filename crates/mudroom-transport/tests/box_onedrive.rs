use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use mudroom_core::{
    BoxConfig, CollisionPolicy, EndpointUri, EntryMeta, OneDriveConfig, PathTransform,
    PathTransformConfig, RelPath, TransferError, TransferMethod, TransferMode, TransportConfig,
    WatchEvent, WatchEventKind, percent_decode_utf8,
};
use mudroom_transport::{
    BatchTransferRequest, BoxEndpoint, CancellationToken, CloudOptions, CommitOutcome,
    DestEndpoint, FileEndpoint, ListingResult, OAuth2Credentials, OneDriveEndpoint, SeenStore,
    SourceEndpoint, TokenProvider, TransferRequest, TransportEngine, WatchConfig, Watcher,
    hash_bytes,
};
use serde_json::{Value, json};
use sha1::{Digest as _, Sha1};
use sha2::Sha256;
use tempfile::TempDir;
use tiny_http::{Header, Method, Request, Response, Server};

fn payload(len: usize, mut s: u64) -> Vec<u8> {
    let mut out = vec![0u8; len];
    for c in out.chunks_mut(8) {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        let b = s.to_le_bytes();
        c.copy_from_slice(&b[..c.len()]);
    }
    out
}

fn sha1_bytes(data: &[u8]) -> [u8; 20] {
    Sha1::digest(data).into()
}

fn sha1_hex(data: &[u8]) -> String {
    hex(&sha1_bytes(data))
}

fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn hdr_val<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    req.headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str())
}

fn mk_hdr(k: &str, v: &str) -> Header {
    Header::from_bytes(k.as_bytes(), v.as_bytes()).unwrap()
}

fn split_url(raw: &str) -> (String, HashMap<String, String>) {
    let (path, q) = raw.split_once('?').unwrap_or((raw, ""));
    let mut params = HashMap::new();
    for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
        params.insert(k.into_owned(), v.into_owned());
    }
    (path.to_owned(), params)
}

fn read_body(req: &mut Request) -> Vec<u8> {
    let mut out = Vec::new();
    req.as_reader().read_to_end(&mut out).unwrap();
    out
}

fn respond_json(req: Request, status: u16, body: &Value, extra: &[(&str, &str)]) {
    let bytes = serde_json::to_vec(body).unwrap();
    let mut r = Response::from_data(bytes)
        .with_status_code(status)
        .with_header(mk_hdr("Content-Type", "application/json"));
    for &(k, v) in extra {
        r = r.with_header(mk_hdr(k, v));
    }
    let _ = req.respond(r);
}

fn respond_empty(req: Request, status: u16, extra: &[(&str, &str)]) {
    let mut r = Response::empty(status);
    for &(k, v) in extra {
        r = r.with_header(mk_hdr(k, v));
    }
    let _ = req.respond(r);
}

fn parse_range_hdr(s: &str, len: usize) -> Option<(usize, usize)> {
    let (a, b) = s.trim().strip_prefix("bytes=")?.split_once('-')?;
    let start: usize = a.parse().ok()?;
    let end: usize = b.parse().ok()?;
    if start > end || start >= len {
        return None;
    }
    Some((start, end.min(len - 1)))
}

fn parse_content_range_hdr(s: &str) -> (usize, usize, usize) {
    let (span, tot) = s
        .trim()
        .strip_prefix("bytes ")
        .unwrap()
        .split_once('/')
        .unwrap();
    let (a, b) = span.split_once('-').unwrap();
    (a.parse().unwrap(), b.parse().unwrap(), tot.parse().unwrap())
}

struct TestServer {
    server: Arc<Server>,
    url: String,
    stop: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
}

impl TestServer {
    fn spawn<F>(threads: usize, handler: F) -> Self
    where
        F: Fn(Request) + Send + Sync + 'static,
    {
        let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        let url = format!("http://127.0.0.1:{}", addr.port());
        let stop = Arc::new(AtomicBool::new(false));
        let h = Arc::new(handler);
        let mut workers = Vec::with_capacity(threads);
        for _ in 0..threads {
            let (sv, st, hf) = (Arc::clone(&server), Arc::clone(&stop), Arc::clone(&h));
            workers.push(thread::spawn(move || {
                while !st.load(Ordering::Acquire) {
                    match sv.recv() {
                        Ok(req) => hf(req),
                        Err(_) => break,
                    }
                }
            }));
        }
        Self {
            server,
            url,
            stop,
            workers,
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        for _ in 0..self.workers.len() {
            self.server.unblock();
        }
        let mut panicked = false;
        for w in self.workers.drain(..) {
            if w.join().is_err() {
                panicked = true;
            }
        }
        if panicked && !thread::panicking() {
            panic!("mock TestServer worker thread panicked");
        }
    }
}

fn test_opts() -> CloudOptions {
    CloudOptions {
        timeout: Duration::from_secs(5),
        max_retries: 0,
        retry_base: Duration::from_millis(5),
        ..Default::default()
    }
}

fn stage_and_commit(
    dest: &dyn DestEndpoint,
    key: &str,
    data: &[u8],
    col: CollisionPolicy,
) -> Result<CommitOutcome, TransferError> {
    stage_and_commit_with(dest, key, data, col, None)
}

fn stage_and_commit_with(
    dest: &dyn DestEndpoint,
    key: &str,
    data: &[u8],
    col: CollisionPolicy,
    cancel: Option<&CancellationToken>,
) -> Result<CommitOutcome, TransferError> {
    let rel = RelPath::parse(key).unwrap();
    let mut sink = dest.open_staged_with(&rel, true, cancel)?;
    if !data.is_empty() {
        sink.write_chunk(data).unwrap();
    }
    sink.finish().unwrap();
    sink.commit(&rel, data.len() as u64, hash_bytes(data), col)
}

fn passthrough_tx(col: CollisionPolicy) -> Arc<PathTransform> {
    Arc::new(
        PathTransform::compile(PathTransformConfig {
            template: mudroom_core::DEFAULT_TEMPLATE.into(),
            collision: col,
            ..Default::default()
        })
        .unwrap(),
    )
}

fn recv_events(
    rx: &crossbeam_channel::Receiver<WatchEvent>,
    want: usize,
    timeout: Duration,
) -> Vec<WatchEvent> {
    let deadline = Instant::now() + timeout;
    let mut out = Vec::new();
    while out.len() < want {
        let rem = deadline.saturating_duration_since(Instant::now());
        assert!(
            !rem.is_zero(),
            "timed out waiting for {want} events, got {out:?}"
        );
        if let Ok(ev) = rx.recv_timeout(rem.min(Duration::from_millis(100))) {
            out.push(ev);
        }
    }
    out
}

fn wait_for_saved_etag(store: &SeenStore, uri: &EndpointUri, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(et) = store.get_source_etag(uri).unwrap() {
            return et;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for saved etag"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn parse_multipart(ct: &str, body: &[u8]) -> (Value, Vec<u8>) {
    let boundary = ct.split("boundary=").nth(1).unwrap().trim();
    let delim = format!("--{boundary}").into_bytes();
    let mut parts = Vec::new();
    let mut pos = 0;
    while let Some(rel) = body[pos..].windows(delim.len()).position(|w| w == delim) {
        parts.push(pos + rel);
        pos += rel + delim.len();
    }
    let mut attrs = None;
    let mut file = None;
    for w in parts.windows(2) {
        let seg = &body[w[0] + delim.len()..w[1]];
        let seg = seg.strip_prefix(b"\r\n").unwrap();
        let seg = seg.strip_suffix(b"\r\n").unwrap();
        let split = seg.windows(4).position(|x| x == b"\r\n\r\n").unwrap();
        let head = std::str::from_utf8(&seg[..split]).unwrap();
        let data = &seg[split + 4..];
        if head.contains("name=\"attributes\"") {
            attrs = Some(serde_json::from_slice(data).unwrap());
        } else if head.contains("name=\"file\"") {
            file = Some(data.to_vec());
        }
    }
    (attrs.expect("attributes part"), file.expect("file part"))
}

// ============================================================================
// Mock Box (API + separate-origin Upload + separate-origin CDN)
// ============================================================================

#[derive(Clone)]
struct MockBoxFolder {
    id: String,
    parent: Option<String>,
    name: String,
}

#[derive(Clone)]
struct MockBoxFile {
    id: String,
    parent: String,
    name: String,
    data: Vec<u8>,
    etag: Option<String>,
    sha1: Option<String>,
    modified_at: String,
    cdn_override: Option<Vec<u8>>,
}

struct MockBoxSession {
    parent: String,
    name: String,
    existing_id: Option<String>,
    size: usize,
    buf: Vec<u8>,
    parts: Vec<(String, usize, usize, String)>,
    part_count: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DriftMode {
    None,
    Header206,
    Status412,
}

struct MockBoxState {
    next_id: u64,
    valid_token: String,
    folders: BTreeMap<String, MockBoxFolder>,
    files: BTreeMap<String, MockBoxFile>,
    sessions: HashMap<String, MockBoxSession>,
    aborted_sessions: Vec<String>,
    events: Vec<(u64, String)>,
    stream_pos: u64,
    events_gone_once: bool,
    repeat_marker: bool,
    part_size: usize,
    fail_part_index: Option<usize>,
    fail_commit_status: Option<u16>,
    commit_202_once: bool,
    evil_upload_part_url: Option<String>,
    cancel_after_part: Option<(usize, CancellationToken)>,
    drift_mode: DriftMode,
    drift_after_range: usize,
    range_calls: usize,
    list_calls: usize,
    cdn_calls: usize,
    folder_conflicts: usize,
    empty_conflict_body: bool,
    force_409_on_first_mkdir: Option<String>,
    api_auths: Vec<Option<String>>,
    upload_auths: Vec<Option<String>>,
    cdn_auths: Vec<Option<String>>,
    cdn_url: String,
    upload_url: String,
}

impl MockBoxState {
    fn new(token: &str) -> Self {
        let mut folders = BTreeMap::new();
        folders.insert(
            "0".into(),
            MockBoxFolder {
                id: "0".into(),
                parent: None,
                name: "All Files".into(),
            },
        );
        Self {
            next_id: 100,
            valid_token: token.into(),
            folders,
            files: BTreeMap::new(),
            sessions: HashMap::new(),
            aborted_sessions: Vec::new(),
            events: Vec::new(),
            stream_pos: 10,
            events_gone_once: false,
            repeat_marker: false,
            part_size: 4096,
            fail_part_index: None,
            fail_commit_status: None,
            commit_202_once: false,
            evil_upload_part_url: None,
            cancel_after_part: None,
            drift_mode: DriftMode::None,
            drift_after_range: 1,
            range_calls: 0,
            list_calls: 0,
            cdn_calls: 0,
            folder_conflicts: 0,
            empty_conflict_body: false,
            force_409_on_first_mkdir: None,
            api_auths: Vec::new(),
            upload_auths: Vec::new(),
            cdn_auths: Vec::new(),
            cdn_url: String::new(),
            upload_url: String::new(),
        }
    }

    fn alloc_id(&mut self) -> String {
        let id = self.next_id;
        self.next_id += 1;
        id.to_string()
    }

    fn push_event(&mut self, kind: &str) {
        self.stream_pos += 1;
        self.events.push((self.stream_pos, kind.into()));
    }

    fn mkdir_p(&mut self, path: &str) -> String {
        let mut cur = "0".to_owned();
        for seg in path.split('/').filter(|s| !s.is_empty()) {
            if let Some(f) = self
                .folders
                .values()
                .find(|f| f.parent.as_deref() == Some(&cur) && f.name == seg)
            {
                cur = f.id.clone();
            } else {
                let id = self.alloc_id();
                self.folders.insert(
                    id.clone(),
                    MockBoxFolder {
                        id: id.clone(),
                        parent: Some(cur),
                        name: seg.into(),
                    },
                );
                cur = id;
            }
        }
        cur
    }

    fn put_file(&mut self, path: &str, data: Vec<u8>, etag: Option<&str>) -> String {
        let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
        let parent = self.mkdir_p(dir);
        let sh = sha1_hex(&data);
        if let Some(existing) = self
            .files
            .values_mut()
            .find(|f| f.parent == parent && f.name == name)
        {
            existing.data = data;
            existing.etag = etag.map(str::to_owned);
            existing.sha1 = Some(sh);
            existing.cdn_override = None;
            let id = existing.id.clone();
            self.push_event("ITEM_MODIFY");
            return id;
        }
        let id = self.alloc_id();
        self.files.insert(
            id.clone(),
            MockBoxFile {
                id: id.clone(),
                parent,
                name: name.into(),
                data,
                etag: etag.map(str::to_owned),
                sha1: Some(sh),
                modified_at: "2026-12-29T12:00:00Z".into(),
                cdn_override: None,
            },
        );
        self.push_event("ITEM_UPLOAD");
        id
    }

    fn children_json(&self, fid: &str) -> Vec<Value> {
        let mut out: Vec<(String, Value)> = Vec::new();
        for f in self.folders.values() {
            if f.parent.as_deref() == Some(fid) {
                out.push((
                    f.name.clone(),
                    json!({ "id": f.id, "type": "folder", "name": f.name }),
                ));
            }
        }
        for f in self.files.values() {
            if f.parent == fid {
                out.push((
                    f.name.clone(),
                    json!({
                        "id": f.id,
                        "type": "file",
                        "name": f.name,
                        "size": f.data.len(),
                        "etag": f.etag,
                        "sha1": f.sha1,
                        "modified_at": f.modified_at,
                    }),
                ));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out.into_iter().map(|(_, v)| v).collect()
    }
}

struct MockBox {
    state: Arc<Mutex<MockBoxState>>,
    api: TestServer,
    upload: TestServer,
    _cdn: TestServer,
}

impl MockBox {
    fn start(token: &str) -> Self {
        let state = Arc::new(Mutex::new(MockBoxState::new(token)));

        let s_cdn = Arc::clone(&state);
        let cdn = TestServer::spawn(4, move |req| {
            let (path, _) = split_url(req.url());
            let id = path.strip_prefix("/dl/").unwrap_or("").to_owned();
            let auth = hdr_val(&req, "authorization").map(str::to_owned);
            let range = hdr_val(&req, "range").map(str::to_owned);
            let if_match = hdr_val(&req, "if-match").map(str::to_owned);
            let (data, etag, drift) = {
                let mut st = s_cdn.lock().unwrap();
                st.cdn_calls += 1;
                st.cdn_auths.push(auth);
                let Some(f) = st.files.get(&id).cloned() else {
                    return respond_empty(req, 404, &[]);
                };
                let mut drift = DriftMode::None;
                if range.is_some() {
                    st.range_calls += 1;
                    if st.drift_mode != DriftMode::None && st.range_calls > st.drift_after_range {
                        drift = st.drift_mode;
                    }
                }
                let bytes = f.cdn_override.unwrap_or(f.data);
                (bytes, f.etag, drift)
            };
            if drift == DriftMode::Status412 {
                return respond_empty(req, 412, &[]);
            }
            let eff_etag = if drift == DriftMode::Header206 {
                Some("drifted-etag".to_owned())
            } else {
                etag
            };
            if drift == DriftMode::None
                && let (Some(im), Some(et)) = (&if_match, &eff_etag)
                && im != et
            {
                return respond_empty(req, 412, &[]);
            }
            if let Some(rh) = range {
                let Some((s, e)) = parse_range_hdr(&rh, data.len()) else {
                    let cr = format!("bytes */{}", data.len());
                    return respond_empty(req, 416, &[("Content-Range", &cr)]);
                };
                let mut r = Response::from_data(data[s..=e].to_vec())
                    .with_status_code(206)
                    .with_header(mk_hdr(
                        "Content-Range",
                        &format!("bytes {s}-{e}/{}", data.len()),
                    ));
                if let Some(et) = &eff_etag {
                    r = r.with_header(mk_hdr("ETag", et));
                }
                let _ = req.respond(r);
            } else {
                let mut r = Response::from_data(data).with_status_code(200);
                if let Some(et) = &eff_etag {
                    r = r.with_header(mk_hdr("ETag", et));
                }
                let _ = req.respond(r);
            }
        });

        let s_up = Arc::clone(&state);
        let upload = TestServer::spawn(4, move |mut req| {
            let (path, _) = split_url(req.url());
            let method = req.method().clone();
            let auth = hdr_val(&req, "authorization").map(str::to_owned);
            {
                let mut st = s_up.lock().unwrap();
                st.upload_auths.push(auth.clone());
                if auth.as_deref() != Some(&format!("Bearer {}", st.valid_token)) {
                    let _ = read_body(&mut req);
                    return respond_empty(req, 401, &[]);
                }
            }
            if method == Method::Post
                && (path == "/2.0/files/content"
                    || (path.starts_with("/2.0/files/") && path.ends_with("/content")))
            {
                let existing_id = path
                    .strip_prefix("/2.0/files/")
                    .and_then(|s| s.strip_suffix("/content"))
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let ct = hdr_val(&req, "content-type").unwrap().to_owned();
                let body = read_body(&mut req);
                let (attrs, data) = parse_multipart(&ct, &body);
                let name = attrs["name"].as_str().unwrap().to_owned();
                let mut st = s_up.lock().unwrap();
                let sh = sha1_hex(&data);
                let id = if let Some(eid) = existing_id {
                    let new_et = format!("v{}", st.next_id);
                    st.next_id += 1;
                    let Some(f) = st.files.get_mut(&eid) else {
                        return respond_empty(req, 404, &[]);
                    };
                    f.name = name;
                    f.data = data.clone();
                    f.sha1 = Some(sh.clone());
                    f.etag = Some(new_et);
                    st.push_event("ITEM_MODIFY");
                    eid
                } else {
                    let parent = attrs["parent"]["id"].as_str().unwrap().to_owned();
                    if let Some(ex) = st
                        .files
                        .values()
                        .find(|f| f.parent == parent && f.name == name)
                    {
                        let body = json!({
                            "context_info": { "conflicts": { "type": "file", "id": ex.id } }
                        });
                        return respond_json(req, 409, &body, &[]);
                    }
                    let id = st.alloc_id();
                    st.files.insert(
                        id.clone(),
                        MockBoxFile {
                            id: id.clone(),
                            parent,
                            name,
                            data: data.clone(),
                            etag: Some(format!("v{id}")),
                            sha1: Some(sh.clone()),
                            modified_at: "2026-12-29T12:00:00Z".into(),
                            cdn_override: None,
                        },
                    );
                    st.push_event("ITEM_UPLOAD");
                    id
                };
                return respond_json(
                    req,
                    201,
                    &json!({ "entries": [{ "id": id, "size": data.len(), "sha1": sh }] }),
                    &[],
                );
            }
            if method == Method::Post
                && (path == "/2.0/files/upload_sessions"
                    || (path.starts_with("/2.0/files/") && path.ends_with("/upload_sessions")))
            {
                let existing_id = path
                    .strip_prefix("/2.0/files/")
                    .and_then(|s| s.strip_suffix("/upload_sessions"))
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let v: Value = serde_json::from_slice(&read_body(&mut req)).unwrap();
                let name = v["file_name"].as_str().unwrap().to_owned();
                let size = v["file_size"].as_u64().unwrap() as usize;
                let mut st = s_up.lock().unwrap();
                let parent = if let Some(eid) = &existing_id {
                    let Some(f) = st.files.get(eid) else {
                        return respond_empty(req, 404, &[]);
                    };
                    f.parent.clone()
                } else {
                    let p = v["folder_id"].as_str().unwrap().to_owned();
                    if let Some(ex) = st.files.values().find(|f| f.parent == p && f.name == name) {
                        return respond_json(
                            req,
                            409,
                            &json!({ "context_info": { "conflicts": { "type": "file", "id": ex.id } } }),
                            &[],
                        );
                    }
                    p
                };
                let sid = format!("sess-{}", st.alloc_id());
                let base = format!("{}/2.0/files/upload_sessions/{sid}", st.upload_url);
                let up_url = st
                    .evil_upload_part_url
                    .take()
                    .unwrap_or_else(|| base.clone());
                let part_size = st.part_size;
                st.sessions.insert(
                    sid.clone(),
                    MockBoxSession {
                        parent,
                        name,
                        existing_id,
                        size,
                        buf: vec![0u8; size],
                        parts: Vec::new(),
                        part_count: 0,
                    },
                );
                return respond_json(
                    req,
                    201,
                    &json!({
                        "id": sid,
                        "part_size": part_size,
                        "session_endpoints": {
                            "upload_part": up_url,
                            "commit": format!("{base}/commit"),
                            "abort": base,
                        }
                    }),
                    &[],
                );
            }
            if let Some(rest) = path.strip_prefix("/2.0/files/upload_sessions/") {
                if method == Method::Post
                    && let Some(sid) = rest.strip_suffix("/commit")
                {
                    let digest = hdr_val(&req, "digest").unwrap_or("").to_owned();
                    let body: Value = serde_json::from_slice(&read_body(&mut req)).unwrap();
                    let mut st = s_up.lock().unwrap();
                    if st.commit_202_once {
                        st.commit_202_once = false;
                        return respond_empty(req, 202, &[("Retry-After", "0")]);
                    }
                    if let Some(code) = st.fail_commit_status.take() {
                        return respond_empty(req, code, &[]);
                    }
                    let Some(sess) = st.sessions.remove(sid) else {
                        return respond_empty(req, 404, &[]);
                    };
                    let exp_digest = format!("sha={}", BASE64.encode(sha1_bytes(&sess.buf)));
                    assert_eq!(digest, exp_digest, "box commit whole-file Digest mismatch");
                    let got_parts = body["parts"].as_array().unwrap();
                    assert_eq!(got_parts.len(), sess.parts.len());
                    let sh = sha1_hex(&sess.buf);
                    let len = sess.buf.len();
                    let id = if let Some(eid) = sess.existing_id {
                        let new_et = format!("v{}", st.next_id);
                        st.next_id += 1;
                        let f = st.files.get_mut(&eid).unwrap();
                        f.name = sess.name;
                        f.data = sess.buf;
                        f.sha1 = Some(sh.clone());
                        f.etag = Some(new_et);
                        st.push_event("ITEM_MODIFY");
                        eid
                    } else {
                        let id = st.alloc_id();
                        st.files.insert(
                            id.clone(),
                            MockBoxFile {
                                id: id.clone(),
                                parent: sess.parent,
                                name: sess.name,
                                data: sess.buf,
                                etag: Some(format!("v{id}")),
                                sha1: Some(sh.clone()),
                                modified_at: "2026-12-29T12:00:00Z".into(),
                                cdn_override: None,
                            },
                        );
                        st.push_event("ITEM_UPLOAD");
                        id
                    };
                    return respond_json(
                        req,
                        201,
                        &json!({ "entries": [{ "id": id, "size": len, "sha1": sh }] }),
                        &[],
                    );
                }
                if method == Method::Put {
                    let digest = hdr_val(&req, "digest").unwrap_or("").to_owned();
                    let cr = hdr_val(&req, "content-range").unwrap().to_owned();
                    let data = read_body(&mut req);
                    let (s, e, tot) = parse_content_range_hdr(&cr);
                    assert_eq!(e - s + 1, data.len());
                    let exp_digest = format!("sha={}", BASE64.encode(sha1_bytes(&data)));
                    assert_eq!(digest, exp_digest, "box part Digest mismatch");
                    let mut st = s_up.lock().unwrap();
                    let fail_idx = st.fail_part_index;
                    let cancel_cfg = st.cancel_after_part.clone();
                    let Some(sess) = st.sessions.get_mut(rest) else {
                        return respond_empty(req, 404, &[]);
                    };
                    assert_eq!(tot, sess.size);
                    sess.part_count += 1;
                    let idx = sess.part_count;
                    if fail_idx == Some(idx) {
                        st.fail_part_index = None;
                        return respond_empty(req, 500, &[]);
                    }
                    sess.buf[s..=e].copy_from_slice(&data);
                    let pid = format!("p{idx}");
                    let sh = sha1_hex(&data);
                    sess.parts.push((pid.clone(), s, data.len(), sh.clone()));
                    if let Some((ci, tok)) = cancel_cfg
                        && ci == idx
                    {
                        st.cancel_after_part = None;
                        tok.cancel();
                    }
                    return respond_json(
                        req,
                        200,
                        &json!({ "part": { "part_id": pid, "offset": s, "size": data.len(), "sha1": sh } }),
                        &[],
                    );
                }
                if method == Method::Delete {
                    let mut st = s_up.lock().unwrap();
                    st.sessions.remove(rest);
                    st.aborted_sessions.push(rest.to_owned());
                    return respond_empty(req, 204, &[]);
                }
            }
            respond_empty(req, 404, &[]);
        });

        let s_api = Arc::clone(&state);
        let api = TestServer::spawn(8, move |mut req| {
            let (path, q) = split_url(req.url());
            let method = req.method().clone();
            let auth = hdr_val(&req, "authorization").map(str::to_owned);
            {
                let mut st = s_api.lock().unwrap();
                st.api_auths.push(auth.clone());
                if auth.as_deref() != Some(&format!("Bearer {}", st.valid_token)) {
                    let _ = read_body(&mut req);
                    return respond_empty(req, 401, &[]);
                }
            }
            if method == Method::Get && path == "/2.0/events" {
                let mut st = s_api.lock().unwrap();
                let pos = q
                    .get("stream_position")
                    .map(String::as_str)
                    .unwrap_or("now");
                if pos == "now" {
                    return respond_json(
                        req,
                        200,
                        &json!({ "next_stream_position": st.stream_pos, "entries": [] }),
                        &[],
                    );
                }
                if st.events_gone_once {
                    st.events_gone_once = false;
                    return respond_empty(req, 410, &[]);
                }
                let since: u64 = pos.parse().unwrap_or(0);
                let entries: Vec<Value> = st
                    .events
                    .iter()
                    .filter(|(p, _)| *p > since)
                    .map(|(_, k)| json!({ "event_type": k }))
                    .collect();
                return respond_json(
                    req,
                    200,
                    &json!({ "next_stream_position": st.stream_pos, "entries": entries }),
                    &[],
                );
            }
            if method == Method::Get
                && let Some(fid) = path
                    .strip_prefix("/2.0/folders/")
                    .and_then(|s| s.strip_suffix("/items"))
            {
                let mut st = s_api.lock().unwrap();
                st.list_calls += 1;
                if !st.folders.contains_key(fid) {
                    return respond_empty(req, 404, &[]);
                }
                let all = st.children_json(fid);
                let limit: usize = q.get("limit").and_then(|s| s.parse().ok()).unwrap_or(1000);
                if st.repeat_marker {
                    return respond_json(
                        req,
                        200,
                        &json!({ "entries": [], "next_marker": "stuck" }),
                        &[],
                    );
                }
                if q.get("usemarker").map(String::as_str) == Some("true") {
                    let start: usize = q
                        .get("marker")
                        .and_then(|m| m.strip_prefix("m"))
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    let end = (start + limit).min(all.len());
                    let next = (end < all.len()).then(|| format!("m{end}"));
                    return respond_json(
                        req,
                        200,
                        &json!({ "entries": &all[start..end], "next_marker": next }),
                        &[],
                    );
                }
                let off: usize = q.get("offset").and_then(|s| s.parse().ok()).unwrap_or(0);
                let end = (off + limit).min(all.len());
                return respond_json(
                    req,
                    200,
                    &json!({
                        "entries": &all[off..end],
                        "offset": off,
                        "total_count": all.len(),
                    }),
                    &[],
                );
            }
            if method == Method::Post && path == "/2.0/folders" {
                let v: Value = serde_json::from_slice(&read_body(&mut req)).unwrap();
                let name = v["name"].as_str().unwrap().to_owned();
                let parent = v["parent"]["id"].as_str().unwrap().to_owned();
                let mut st = s_api.lock().unwrap();
                if st.force_409_on_first_mkdir.as_deref() == Some(name.as_str()) {
                    st.force_409_on_first_mkdir = None;
                    let id = st.alloc_id();
                    st.folders.insert(
                        id.clone(),
                        MockBoxFolder {
                            id: id.clone(),
                            parent: Some(parent.clone()),
                            name: name.clone(),
                        },
                    );
                }
                if let Some(ex) = st
                    .folders
                    .values()
                    .find(|f| f.parent.as_deref() == Some(&parent) && f.name == name)
                    .cloned()
                {
                    st.folder_conflicts += 1;
                    let body = if st.empty_conflict_body {
                        json!({ "type": "error", "status": 409, "code": "item_name_in_use" })
                    } else {
                        json!({
                            "type": "error",
                            "status": 409,
                            "context_info": { "conflicts": { "type": "folder", "id": ex.id, "name": ex.name } }
                        })
                    };
                    return respond_json(req, 409, &body, &[]);
                }
                let id = st.alloc_id();
                st.folders.insert(
                    id.clone(),
                    MockBoxFolder {
                        id: id.clone(),
                        parent: Some(parent),
                        name: name.clone(),
                    },
                );
                return respond_json(
                    req,
                    201,
                    &json!({ "id": id, "type": "folder", "name": name }),
                    &[],
                );
            }
            if method == Method::Get
                && let Some(fid) = path
                    .strip_prefix("/2.0/files/")
                    .and_then(|s| s.strip_suffix("/content"))
            {
                let st = s_api.lock().unwrap();
                if !st.files.contains_key(fid) {
                    return respond_empty(req, 404, &[]);
                }
                let loc = format!("{}/dl/{fid}?sig=secret-cdn-sig", st.cdn_url);
                return respond_empty(req, 302, &[("Location", &loc)]);
            }
            if method == Method::Delete
                && let Some(fid) = path.strip_prefix("/2.0/files/")
            {
                let mut st = s_api.lock().unwrap();
                if st.files.remove(fid).is_some() {
                    st.push_event("ITEM_TRASH");
                    return respond_empty(req, 204, &[]);
                }
                return respond_empty(req, 404, &[]);
            }
            respond_empty(req, 404, &[]);
        });

        {
            let mut st = state.lock().unwrap();
            st.cdn_url = cdn.url.clone();
            st.upload_url = upload.url.clone();
        }
        Self {
            state,
            api,
            upload,
            _cdn: cdn,
        }
    }

    fn cfg(&self) -> BoxConfig {
        BoxConfig {
            endpoint: Some(self.api.url.clone()),
            upload_endpoint: Some(self.upload.url.clone()),
            ..Default::default()
        }
    }

    fn ep(&self, uri: &str, cfg: &BoxConfig, tok: TokenProvider) -> BoxEndpoint {
        BoxEndpoint::with_token(EndpointUri::parse(uri).unwrap(), cfg, test_opts(), tok).unwrap()
    }
}

// ============================================================================
// Mock OneDrive (Graph API + separate-origin CDN + separate-origin Upload)
// ============================================================================

#[derive(Clone)]
struct MockOdFile {
    id: String,
    drive: String,
    path: String,
    data: Vec<u8>,
    e_tag: Option<String>,
    c_tag: Option<String>,
    sha256: Option<String>,
    quick_xor: Option<String>,
}

struct MockOdSession {
    drive: String,
    path: String,
    behavior: String,
    buf: Vec<u8>,
    total: Option<usize>,
    chunks: usize,
}

struct MockOdState {
    next_id: u64,
    valid_token: String,
    files: BTreeMap<(String, String), MockOdFile>,
    sessions: HashMap<String, MockOdSession>,
    aborted_sessions: Vec<String>,
    deltas: Vec<(u64, String, Value)>,
    delta_seq: u64,
    delta_gone_once: bool,
    evil_next_link: Option<String>,
    evil_delta_link: Option<String>,
    page_size: usize,
    fail_chunk_index: Option<usize>,
    final_chunk_202_once: bool,
    cancel_after_chunk: Option<(usize, CancellationToken)>,
    drift_mode: DriftMode,
    drift_after_range: usize,
    range_calls: usize,
    children_calls: usize,
    cdn_calls: usize,
    graph_auths: Vec<Option<String>>,
    cdn_auths: Vec<Option<String>>,
    upload_auths: Vec<Option<String>>,
    graph_url: String,
    cdn_url: String,
    upload_url: String,
}

impl MockOdState {
    fn new(token: &str) -> Self {
        Self {
            next_id: 500,
            valid_token: token.into(),
            files: BTreeMap::new(),
            sessions: HashMap::new(),
            aborted_sessions: Vec::new(),
            deltas: Vec::new(),
            delta_seq: 1,
            delta_gone_once: false,
            evil_next_link: None,
            evil_delta_link: None,
            page_size: 2,
            fail_chunk_index: None,
            final_chunk_202_once: false,
            cancel_after_chunk: None,
            drift_mode: DriftMode::None,
            drift_after_range: 1,
            range_calls: 0,
            children_calls: 0,
            cdn_calls: 0,
            graph_auths: Vec::new(),
            cdn_auths: Vec::new(),
            upload_auths: Vec::new(),
            graph_url: String::new(),
            cdn_url: String::new(),
            upload_url: String::new(),
        }
    }

    fn alloc_id(&mut self) -> String {
        let id = self.next_id;
        self.next_id += 1;
        format!("od-{id}")
    }

    fn file_json(f: &MockOdFile) -> Value {
        let (dir, name) = f.path.rsplit_once('/').unwrap_or(("", &f.path));
        let ppath = if dir.is_empty() {
            "/drive/root:".to_owned()
        } else {
            format!("/drive/root:/{dir}")
        };
        json!({
            "id": f.id,
            "name": name,
            "size": f.data.len(),
            "eTag": f.e_tag,
            "cTag": f.c_tag,
            "lastModifiedDateTime": "2026-12-29T15:30:00Z",
            "parentReference": { "path": ppath },
            "file": {
                "hashes": {
                    "sha256Hash": f.sha256,
                    "quickXorHash": f.quick_xor,
                }
            }
        })
    }

    fn put_file(&mut self, drive: &str, path: &str, data: Vec<u8>, e_tag: Option<&str>) -> String {
        let key = (drive.to_owned(), path.to_owned());
        let sh = sha256_hex(&data);
        let id = self
            .files
            .get(&key)
            .map(|f| f.id.clone())
            .unwrap_or_else(|| self.alloc_id());
        let f = MockOdFile {
            id: id.clone(),
            drive: drive.into(),
            path: path.into(),
            data,
            e_tag: e_tag.map(str::to_owned),
            c_tag: None,
            sha256: Some(sh),
            quick_xor: None,
        };
        let j = Self::file_json(&f);
        self.files.insert(key, f);
        self.delta_seq += 1;
        self.deltas.push((self.delta_seq, drive.into(), j));
        id
    }

    fn delete_file(&mut self, drive: &str, path: &str) -> bool {
        let Some(f) = self.files.remove(&(drive.to_owned(), path.to_owned())) else {
            return false;
        };
        self.delta_seq += 1;
        self.deltas.push((
            self.delta_seq,
            drive.into(),
            json!({ "id": f.id, "deleted": { "state": "deleted" } }),
        ));
        true
    }

    fn folder_exists(&self, drive: &str, dir: &str) -> bool {
        if dir.is_empty() {
            return true;
        }
        let pfx = format!("{dir}/");
        self.files
            .keys()
            .any(|(d, p)| d == drive && p.starts_with(&pfx))
    }

    fn children_json(&self, drive: &str, dir: &str) -> Vec<Value> {
        let pfx = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        let mut out: BTreeMap<String, Value> = BTreeMap::new();
        for f in self.files.values() {
            if f.drive != drive {
                continue;
            }
            let Some(rest) = f.path.strip_prefix(&pfx) else {
                continue;
            };
            if let Some((sub, _)) = rest.split_once('/') {
                let fid = format!("dir:{dir}/{sub}");
                out.entry(sub.to_owned()).or_insert_with(
                    || json!({ "id": fid, "name": sub, "folder": { "childCount": 1 } }),
                );
            } else {
                out.insert(rest.to_owned(), Self::file_json(f));
            }
        }
        out.into_values().collect()
    }
}

fn parse_od_route(path: &str) -> Option<(String, String, Option<String>)> {
    let (drive, rest) = if let Some(r) = path.strip_prefix("/me/drive/") {
        ("me".to_owned(), r)
    } else {
        let r = path.strip_prefix("/drives/")?;
        let (d, tail) = r.split_once('/')?;
        (percent_decode_utf8(d).ok()?, tail)
    };
    if let Some(id) = rest.strip_prefix("items/") {
        return Some((
            drive,
            percent_decode_utf8(id).ok()?,
            Some("item-by-id".into()),
        ));
    }
    if rest == "root" {
        return Some((drive, String::new(), None));
    }
    if let Some(act) = rest.strip_prefix("root/") {
        return Some((drive, String::new(), Some(act.to_owned())));
    }
    let after = rest.strip_prefix("root:/")?;
    let (enc_path, action) = match after.split_once(":/") {
        Some((p, a)) => (p, Some(a.to_owned())),
        None => (after, None),
    };
    let dec = enc_path
        .split('/')
        .map(percent_decode_utf8)
        .collect::<Result<Vec<_>, _>>()
        .ok()?
        .join("/");
    Some((drive, dec, action))
}

struct MockOneDrive {
    state: Arc<Mutex<MockOdState>>,
    graph: TestServer,
    _cdn: TestServer,
    _upload: TestServer,
}

impl MockOneDrive {
    fn start(token: &str) -> Self {
        let state = Arc::new(Mutex::new(MockOdState::new(token)));

        let s_cdn = Arc::clone(&state);
        let cdn = TestServer::spawn(4, move |req| {
            let (path, _) = split_url(req.url());
            let id = path.strip_prefix("/dl/").unwrap_or("").to_owned();
            let auth = hdr_val(&req, "authorization").map(str::to_owned);
            let range = hdr_val(&req, "range").map(str::to_owned);
            let (data, etag, drift) = {
                let mut st = s_cdn.lock().unwrap();
                st.cdn_calls += 1;
                st.cdn_auths.push(auth);
                let Some(f) = st.files.values().find(|f| f.id == id).cloned() else {
                    return respond_empty(req, 404, &[]);
                };
                let mut drift = DriftMode::None;
                if range.is_some() {
                    st.range_calls += 1;
                    if st.drift_mode != DriftMode::None && st.range_calls > st.drift_after_range {
                        drift = st.drift_mode;
                    }
                }
                (f.data, f.e_tag, drift)
            };
            if drift == DriftMode::Status412 {
                return respond_empty(req, 412, &[]);
            }
            let eff_etag = if drift == DriftMode::Header206 {
                Some("\"od-drifted\"".to_owned())
            } else {
                etag
            };
            if let Some(rh) = range {
                let Some((s, e)) = parse_range_hdr(&rh, data.len()) else {
                    let cr = format!("bytes */{}", data.len());
                    return respond_empty(req, 416, &[("Content-Range", &cr)]);
                };
                let mut r = Response::from_data(data[s..=e].to_vec())
                    .with_status_code(206)
                    .with_header(mk_hdr(
                        "Content-Range",
                        &format!("bytes {s}-{e}/{}", data.len()),
                    ));
                if let Some(et) = &eff_etag {
                    r = r.with_header(mk_hdr("ETag", et));
                }
                let _ = req.respond(r);
            } else {
                let mut r = Response::from_data(data).with_status_code(200);
                if let Some(et) = &eff_etag {
                    r = r.with_header(mk_hdr("ETag", et));
                }
                let _ = req.respond(r);
            }
        });

        let s_up = Arc::clone(&state);
        let upload = TestServer::spawn(4, move |mut req| {
            let (path, _) = split_url(req.url());
            let sid = path.strip_prefix("/up/").unwrap_or("").to_owned();
            let auth = hdr_val(&req, "authorization").map(str::to_owned);
            let method = req.method().clone();
            if method == Method::Delete {
                let mut st = s_up.lock().unwrap();
                st.upload_auths.push(auth);
                st.sessions.remove(&sid);
                st.aborted_sessions.push(sid);
                return respond_empty(req, 204, &[]);
            }
            if method == Method::Put {
                let cr = hdr_val(&req, "content-range").unwrap().to_owned();
                let data = read_body(&mut req);
                let (s, e, tot) = parse_content_range_hdr(&cr);
                assert_eq!(e - s + 1, data.len());
                let mut st = s_up.lock().unwrap();
                st.upload_auths.push(auth.clone());
                if auth.is_some() {
                    return respond_empty(req, 401, &[]);
                }
                let fail_idx = st.fail_chunk_index;
                let cancel_cfg = st.cancel_after_chunk.clone();
                let Some(sess) = st.sessions.get_mut(&sid) else {
                    return respond_empty(req, 404, &[]);
                };
                if sess.total.is_none() {
                    sess.total = Some(tot);
                    sess.buf = vec![0u8; tot];
                }
                assert_eq!(sess.total, Some(tot));
                sess.chunks += 1;
                let idx = sess.chunks;
                if fail_idx == Some(idx) {
                    st.fail_chunk_index = None;
                    return respond_empty(req, 500, &[]);
                }
                sess.buf[s..=e].copy_from_slice(&data);
                if let Some((ci, tok)) = cancel_cfg
                    && ci == idx
                {
                    st.cancel_after_chunk = None;
                    tok.cancel();
                }
                if e + 1 < tot {
                    return respond_json(
                        req,
                        202,
                        &json!({ "nextExpectedRanges": [format!("{}-", e + 1)] }),
                        &[],
                    );
                }
                if st.final_chunk_202_once {
                    st.final_chunk_202_once = false;
                    return respond_json(req, 202, &json!({ "nextExpectedRanges": ["0-0"] }), &[]);
                }
                let sess = st.sessions.remove(&sid).unwrap();
                let exists = st
                    .files
                    .contains_key(&(sess.drive.clone(), sess.path.clone()));
                if exists && sess.behavior == "fail" {
                    return respond_empty(req, 409, &[]);
                }
                let et = format!("\"e{}\"", st.next_id);
                st.next_id += 1;
                let len = sess.buf.len();
                let id = st.put_file(&sess.drive, &sess.path, sess.buf, Some(&et));
                return respond_json(req, 201, &json!({ "id": id, "size": len, "eTag": et }), &[]);
            }
            respond_empty(req, 404, &[]);
        });

        let s_g = Arc::clone(&state);
        let graph = TestServer::spawn(4, move |mut req| {
            let (path, q) = split_url(req.url());
            let method = req.method().clone();
            let auth = hdr_val(&req, "authorization").map(str::to_owned);
            {
                let mut st = s_g.lock().unwrap();
                st.graph_auths.push(auth.clone());
                if auth.as_deref() != Some(&format!("Bearer {}", st.valid_token)) {
                    let _ = read_body(&mut req);
                    return respond_empty(req, 401, &[]);
                }
            }
            let Some((drive, rel, action)) = parse_od_route(&path) else {
                return respond_empty(req, 404, &[]);
            };
            match (method, action.as_deref()) {
                (Method::Get, Some("children")) => {
                    let mut st = s_g.lock().unwrap();
                    st.children_calls += 1;
                    if !st.folder_exists(&drive, &rel) {
                        return respond_empty(req, 404, &[]);
                    }
                    let all = st.children_json(&drive, &rel);
                    let skip: usize = q.get("skip").and_then(|s| s.parse().ok()).unwrap_or(0);
                    let end = (skip + st.page_size).min(all.len());
                    let next = if let Some(evil) = st.evil_next_link.take() {
                        Some(evil)
                    } else {
                        (end < all.len()).then(|| format!("{}{path}?skip={end}", st.graph_url))
                    };
                    let mut body = json!({ "value": &all[skip..end] });
                    if let Some(n) = next {
                        body["@odata.nextLink"] = Value::String(n);
                    }
                    respond_json(req, 200, &body, &[]);
                }
                (Method::Get, Some("delta")) => {
                    let mut st = s_g.lock().unwrap();
                    let tok = q.get("token").map(String::as_str).unwrap_or("latest");
                    if tok == "latest" {
                        if !st.folder_exists(&drive, &rel) {
                            return respond_empty(req, 404, &[]);
                        }
                        let dl = st.evil_delta_link.take().unwrap_or_else(|| {
                            format!("{}{path}?token={}", st.graph_url, st.delta_seq)
                        });
                        return respond_json(
                            req,
                            200,
                            &json!({ "value": [], "@odata.deltaLink": dl }),
                            &[],
                        );
                    }
                    if st.delta_gone_once {
                        st.delta_gone_once = false;
                        return respond_empty(req, 410, &[]);
                    }
                    let since: u64 = tok.parse().unwrap_or(0);
                    let vals: Vec<Value> = st
                        .deltas
                        .iter()
                        .filter(|(seq, d, _)| *seq > since && d == &drive)
                        .map(|(_, _, v)| v.clone())
                        .collect();
                    let dl = format!("{}{path}?token={}", st.graph_url, st.delta_seq);
                    respond_json(
                        req,
                        200,
                        &json!({ "value": vals, "@odata.deltaLink": dl }),
                        &[],
                    );
                }
                (Method::Get, None) => {
                    let st = s_g.lock().unwrap();
                    if let Some(f) = st.files.get(&(drive.clone(), rel.clone())) {
                        respond_json(req, 200, &MockOdState::file_json(f), &[]);
                    } else if st.folder_exists(&drive, &rel) {
                        let name = rel.rsplit('/').next().unwrap_or("root");
                        respond_json(
                            req,
                            200,
                            &json!({ "id": format!("fld:{rel}"), "name": name, "folder": {} }),
                            &[],
                        );
                    } else {
                        respond_empty(req, 404, &[]);
                    }
                }
                (Method::Get, Some("content")) => {
                    let st = s_g.lock().unwrap();
                    let Some(f) = st.files.get(&(drive, rel)) else {
                        return respond_empty(req, 404, &[]);
                    };
                    let loc = format!("{}/dl/{}?tempauth=secret-od-cdn", st.cdn_url, f.id);
                    respond_empty(req, 302, &[("Location", &loc)]);
                }
                (Method::Put, Some("content")) => {
                    let behavior = q
                        .get("@microsoft.graph.conflictBehavior")
                        .map(String::as_str)
                        .unwrap_or("replace");
                    let data = read_body(&mut req);
                    let mut st = s_g.lock().unwrap();
                    if behavior == "fail" && st.files.contains_key(&(drive.clone(), rel.clone())) {
                        return respond_empty(req, 409, &[]);
                    }
                    let et = format!("\"e{}\"", st.next_id);
                    st.next_id += 1;
                    let len = data.len();
                    let id = st.put_file(&drive, &rel, data, Some(&et));
                    respond_json(req, 201, &json!({ "id": id, "size": len, "eTag": et }), &[]);
                }
                (Method::Post, Some("createUploadSession")) => {
                    let v: Value = serde_json::from_slice(&read_body(&mut req)).unwrap();
                    let behavior = v["item"]["@microsoft.graph.conflictBehavior"]
                        .as_str()
                        .unwrap_or("fail")
                        .to_owned();
                    let mut st = s_g.lock().unwrap();
                    if behavior == "fail" && st.files.contains_key(&(drive.clone(), rel.clone())) {
                        return respond_empty(req, 409, &[]);
                    }
                    let sid = st.alloc_id();
                    let up_url = format!("{}/up/{sid}?tempauth=secret-up-tok", st.upload_url);
                    st.sessions.insert(
                        sid,
                        MockOdSession {
                            drive,
                            path: rel,
                            behavior,
                            buf: Vec::new(),
                            total: None,
                            chunks: 0,
                        },
                    );
                    respond_json(req, 200, &json!({ "uploadUrl": up_url }), &[]);
                }
                (Method::Delete, Some("item-by-id")) => {
                    let mut st = s_g.lock().unwrap();
                    let found = st
                        .files
                        .iter()
                        .find(|((d, _), f)| d == &drive && f.id == rel)
                        .map(|((_, p), _)| p.clone());
                    if let Some(p) = found {
                        st.delete_file(&drive, &p);
                        respond_empty(req, 204, &[]);
                    } else {
                        respond_empty(req, 404, &[]);
                    }
                }
                (Method::Delete, None) => {
                    let mut st = s_g.lock().unwrap();
                    if st.delete_file(&drive, &rel) {
                        respond_empty(req, 204, &[]);
                    } else if st.folder_exists(&drive, &rel) {
                        // Mirror Graph: DELETE on a folder path wipes the entire subtree.
                        let pfx = format!("{rel}/");
                        st.files.retain(|(d, p), _| {
                            !(d == &drive && (rel.is_empty() || p.starts_with(&pfx)))
                        });
                        respond_empty(req, 204, &[]);
                    } else {
                        respond_empty(req, 404, &[]);
                    }
                }
                _ => respond_empty(req, 404, &[]),
            }
        });

        {
            let mut st = state.lock().unwrap();
            st.graph_url = graph.url.clone();
            st.cdn_url = cdn.url.clone();
            st.upload_url = upload.url.clone();
        }
        Self {
            state,
            graph,
            _cdn: cdn,
            _upload: upload,
        }
    }

    fn cfg(&self) -> OneDriveConfig {
        OneDriveConfig {
            endpoint: Some(self.graph.url.clone()),
            ..Default::default()
        }
    }

    fn ep(&self, uri: &str, cfg: &OneDriveConfig, tok: TokenProvider) -> OneDriveEndpoint {
        OneDriveEndpoint::with_token(EndpointUri::parse(uri).unwrap(), cfg, test_opts(), tok)
            .unwrap()
    }
}

// ============================================================================
// Tests
// ============================================================================

#[test]
fn box_pagination_marker_and_offset_and_stat_and_remove() {
    let bx = MockBox::start("box-tok");
    let no_etag_sha1 = sha1_hex(b"no-etag");
    {
        let mut st = bx.state.lock().unwrap();
        st.put_file("Photos/2026/a.jpg", b"aaa".to_vec(), Some("1"));
        st.put_file("Photos/2026/b.jpg", b"bbb".to_vec(), Some("2"));
        st.put_file("Photos/2026/c.jpg", b"no-etag".to_vec(), None);
        st.put_file("Photos/2026/sub/d.dng", b"dddd".to_vec(), Some("4"));
        st.put_file("Photos/2026/sub/e.dng", b"eeee".to_vec(), Some("5"));
        st.put_file("Photos/2026/.mudroom-part-1", b"tmp".to_vec(), Some("9"));
    }
    let auth = TokenProvider::bearer("box-tok").unwrap();
    for (uri_str, use_marker) in [
        ("box://0/Photos/2026", true),
        ("box://root/Photos/2026", false),
    ] {
        let mut cfg = bx.cfg();
        cfg.page_limit = 2;
        cfg.use_marker = use_marker;
        let ep = bx.ep(uri_str, &cfg, auth.clone());
        let ListingResult::Entries { entries, etag } = ep.list(None).unwrap() else {
            panic!("expected entries");
        };
        assert!(
            etag.as_deref()
                .is_some_and(|e| e.starts_with("box-stream:"))
        );
        let keys: Vec<_> = entries.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(keys, ["a.jpg", "b.jpg", "c.jpg", "sub/d.dng", "sub/e.dng"]);
        assert_eq!(entries[0].mtime_ns, Some(1_798_545_600_000_000_000));
        assert_eq!(entries[2].etag.as_deref(), Some(no_etag_sha1.as_str()));
    }

    let ep = BoxEndpoint::from_lookup(
        EndpointUri::parse("box://0/Photos/2026").unwrap(),
        &BoxConfig::default(),
        test_opts(),
        &|k| match k {
            "MUDROOM_BOX_TOKEN" => Some("box-tok".into()),
            "MUDROOM_BOX_ENDPOINT" => Some(bx.api.url.clone()),
            "MUDROOM_BOX_UPLOAD_ENDPOINT" => Some(bx.upload.url.clone()),
            _ => None,
        },
    )
    .unwrap();
    let k = RelPath::parse("sub/d.dng").unwrap();
    assert_eq!(
        SourceEndpoint::stat(&ep, &k).unwrap().unwrap().size_bytes,
        Some(4)
    );
    assert!(
        SourceEndpoint::stat(&ep, &RelPath::parse("missing.jpg").unwrap())
            .unwrap()
            .is_none()
    );
    ep.remove(&k).unwrap();
    assert!(matches!(ep.remove(&k), Err(TransferError::NotFound(_))));

    let missing_ep = bx.ep("box://0/DoesNotExist", &bx.cfg(), auth);
    let ListingResult::Entries { entries, .. } = missing_ep.list(None).unwrap() else {
        panic!("expected empty entries");
    };
    assert!(entries.is_empty());

    bx.state.lock().unwrap().repeat_marker = true;
    assert!(ep.list(None).is_err());
}

#[test]
fn box_redirect_cdn_strips_auth_and_striped_range_and_etag_sha1_drift() {
    let bx = MockBox::start("box-secret-token");
    let big = payload(20 * 1024, 0x1234_5678);
    let big_id;
    let small_id;
    {
        let mut st = bx.state.lock().unwrap();
        big_id = st.put_file("Photos/big.dng", big.clone(), Some("e1"));
        small_id = st.put_file("Photos/small.jpg", b"hello-box".to_vec(), Some("s1"));
        st.put_file("Photos/empty.bin", Vec::new(), Some("z0"));
    }
    let auth = TokenProvider::bearer("box-secret-token").unwrap();
    let ep = Arc::new(bx.ep("box://0/Photos", &bx.cfg(), auth));
    assert_eq!(
        ep.open_random_checked(&RelPath::parse("big.dng").unwrap(), None)
            .unwrap()
            .etag
            .as_deref(),
        Some("e1")
    );
    let tmp = TempDir::new().unwrap();
    let dst = Arc::new(FileEndpoint::from_path(tmp.path()).unwrap());
    let eng = TransportEngine::new(
        TransportConfig {
            chunk_size: 4096,
            stripe_threshold_bytes: 4096,
            threads: Some(4),
            ..Default::default()
        },
        None,
    )
    .unwrap();

    // Striped transfer over 302 -> separate-origin CDN.
    let rep = eng
        .transfer_one(TransferRequest {
            source: ep.clone(),
            destinations: vec![dst.clone()],
            entry: EntryMeta {
                key: "big.dng".into(),
                size_bytes: Some(big.len() as u64),
                etag: Some("e1".into()),
                ..Default::default()
            },
            transform: passthrough_tx(CollisionPolicy::Fail),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert!(rep.is_ok());
    assert_eq!(rep.method, Some(TransferMethod::Striped));
    assert_eq!(rep.blake3, Some(hash_bytes(&big)));

    // Empty file open_random.
    let empty_src = ep
        .open_random(&RelPath::parse("empty.bin").unwrap())
        .unwrap();
    assert_eq!(empty_src.len(), Some(0));

    // Mid-StripedReader ETag drift (206 changed ETag and 412).
    for (mode, out_name) in [(DriftMode::Header206, "d1"), (DriftMode::Status412, "d2")] {
        let out_dir = tmp.path().join(out_name);
        std::fs::create_dir(&out_dir).unwrap();
        let d = Arc::new(FileEndpoint::from_path(&out_dir).unwrap());
        {
            let mut st = bx.state.lock().unwrap();
            st.range_calls = 0;
            st.drift_mode = mode;
            st.drift_after_range = 1;
        }
        let err = eng
            .transfer_one(TransferRequest {
                source: ep.clone(),
                destinations: vec![d],
                entry: EntryMeta {
                    key: "big.dng".into(),
                    size_bytes: Some(big.len() as u64),
                    etag: Some("e1".into()),
                    ..Default::default()
                },
                transform: passthrough_tx(CollisionPolicy::Fail),
                mode: TransferMode::Copy,
                sequence: 1,
                resume: false,
            })
            .unwrap_err();
        assert!(matches!(err, TransferError::EtagChanged(_)), "got {err:?}");
        assert!(!out_dir.join("big.dng").exists());
    }

    // sha1 drift on open_random_checked (same etag, different sha1).
    {
        let mut st = bx.state.lock().unwrap();
        st.drift_mode = DriftMode::None;
        st.files.get_mut(&big_id).unwrap().sha1 = Some("0".repeat(40));
    }
    let err = ep
        .open_random_checked(&RelPath::parse("big.dng").unwrap(), Some("e1"))
        .err()
        .expect("expected sha1 drift error");
    assert!(matches!(err, TransferError::EtagChanged(_)), "got {err:?}");

    // sha1 drift on open_stream when CDN serves tampered bytes with same ETag.
    bx.state
        .lock()
        .unwrap()
        .files
        .get_mut(&small_id)
        .unwrap()
        .cdn_override = Some(b"tampered!".to_vec());
    let err = eng
        .transfer_one(TransferRequest {
            source: ep,
            destinations: vec![dst],
            entry: EntryMeta {
                key: "small.jpg".into(),
                size_bytes: Some(9),
                etag: Some("s1".into()),
                ..Default::default()
            },
            transform: passthrough_tx(CollisionPolicy::Fail),
            mode: TransferMode::Copy,
            sequence: 2,
            resume: false,
        })
        .unwrap_err();
    assert!(matches!(err, TransferError::EtagChanged(_)), "got {err:?}");
    assert!(!tmp.path().join("small.jpg").exists());

    // CDN NEVER received Authorization header; API always did.
    let st = bx.state.lock().unwrap();
    assert!(st.cdn_calls >= 6);
    assert!(
        st.cdn_auths.iter().all(Option::is_none),
        "CDN saw auth: {:?}",
        st.cdn_auths
    );
    assert!(
        st.api_auths
            .iter()
            .all(|a| a.as_deref() == Some("Bearer box-secret-token"))
    );
}

#[test]
fn box_uploads_small_chunked_202_abort_cancel_and_collisions() {
    let bx = MockBox::start("box-up-tok");
    let evil_hits = Arc::new(AtomicUsize::new(0));
    let eh = Arc::clone(&evil_hits);
    let evil = TestServer::spawn(1, move |req| {
        eh.fetch_add(1, Ordering::SeqCst);
        respond_empty(req, 200, &[]);
    });

    let auth = TokenProvider::bearer("box-up-tok").unwrap();
    let mut cfg = bx.cfg();
    cfg.chunk_threshold_bytes = 4096;
    let ep = bx.ep("box://0/Out", &cfg, auth.clone());

    // Small + 0-byte + unicode/space filename.
    assert_eq!(
        stage_and_commit(&ep, "empty.bin", b"", CollisionPolicy::Fail).unwrap(),
        CommitOutcome::Committed(RelPath::parse("empty.bin").unwrap(), 0)
    );
    assert_eq!(
        stage_and_commit(
            &ep,
            "nested/my café.jpg",
            b"small-bytes",
            CollisionPolicy::Fail
        )
        .unwrap(),
        CommitOutcome::Committed(RelPath::parse("nested/my café.jpg").unwrap(), 11)
    );

    // Chunked upload (3 parts: 4096 + 4096 + 1808) with 202 Accepted retry on commit.
    let big = payload(10_000, 0x99);
    bx.state.lock().unwrap().commit_202_once = true;
    assert_eq!(
        stage_and_commit(&ep, "big.dng", &big, CollisionPolicy::Fail).unwrap(),
        CommitOutcome::Committed(RelPath::parse("big.dng").unwrap(), 10_000)
    );
    assert!(bx.state.lock().unwrap().aborted_sessions.is_empty());

    // Mid-part 500 -> DELETE abort.
    bx.state.lock().unwrap().fail_part_index = Some(2);
    assert!(matches!(
        stage_and_commit(&ep, "fail_part.dng", &big, CollisionPolicy::Fail),
        Err(TransferError::Http(500, _))
    ));
    assert_eq!(bx.state.lock().unwrap().aborted_sessions.len(), 1);
    assert!(
        SourceEndpoint::stat(&ep, &RelPath::parse("fail_part.dng").unwrap())
            .unwrap()
            .is_none()
    );

    // Commit 503 -> DELETE abort.
    bx.state.lock().unwrap().fail_commit_status = Some(503);
    assert!(matches!(
        stage_and_commit(&ep, "fail_commit.dng", &big, CollisionPolicy::Fail),
        Err(TransferError::Http(503, _))
    ));
    assert_eq!(bx.state.lock().unwrap().aborted_sessions.len(), 2);

    // Cancellation mid-session via open_staged_with -> Cancelled + DELETE abort.
    let cancel = CancellationToken::new();
    bx.state.lock().unwrap().cancel_after_part = Some((1, cancel.clone()));
    assert!(matches!(
        stage_and_commit_with(
            &ep,
            "cancelled.dng",
            &big,
            CollisionPolicy::Fail,
            Some(&cancel)
        ),
        Err(TransferError::Cancelled(_))
    ));
    assert_eq!(bx.state.lock().unwrap().aborted_sessions.len(), 3);

    // Transient mid-part 500 succeeds when max_retries = 1 (no abort).
    let retry_ep = BoxEndpoint::with_token(
        EndpointUri::parse("box://0/Out").unwrap(),
        &cfg,
        CloudOptions {
            max_retries: 1,
            ..test_opts()
        },
        auth,
    )
    .unwrap();
    bx.state.lock().unwrap().fail_part_index = Some(2);
    assert_eq!(
        stage_and_commit(&retry_ep, "retried.dng", &big, CollisionPolicy::Fail).unwrap(),
        CommitOutcome::Committed(RelPath::parse("retried.dng").unwrap(), 10_000)
    );
    assert_eq!(bx.state.lock().unwrap().aborted_sessions.len(), 3);

    // Cross-origin session_endpoints.upload_part -> rejected, zero evil hits, default abort called.
    bx.state.lock().unwrap().evil_upload_part_url = Some(format!("{}/steal", evil.url));
    assert!(matches!(
        stage_and_commit(&ep, "evil.dng", &big, CollisionPolicy::Fail),
        Err(TransferError::InvalidUri(_))
    ));
    assert_eq!(evil_hits.load(Ordering::SeqCst), 0);
    assert_eq!(bx.state.lock().unwrap().aborted_sessions.len(), 4);

    // CollisionPolicy: Fail, SkipIfSameHash (same + fast-path diff), AutoSuffix, Overwrite.
    assert!(matches!(
        stage_and_commit(
            &ep,
            "nested/my café.jpg",
            b"small-bytes",
            CollisionPolicy::Fail
        ),
        Err(TransferError::Collision(_))
    ));
    let cdn_before = bx.state.lock().unwrap().cdn_calls;
    assert!(matches!(
        stage_and_commit(
            &ep,
            "nested/my café.jpg",
            b"other-bytes",
            CollisionPolicy::SkipIfSameHash
        ),
        Err(TransferError::Collision(_))
    ));
    assert_eq!(
        bx.state.lock().unwrap().cdn_calls,
        cdn_before,
        "sha1 mismatch skipped download"
    );
    assert_eq!(
        stage_and_commit(
            &ep,
            "nested/my café.jpg",
            b"small-bytes",
            CollisionPolicy::SkipIfSameHash
        )
        .unwrap(),
        CommitOutcome::SkippedSameHash(RelPath::parse("nested/my café.jpg").unwrap())
    );
    assert_eq!(
        stage_and_commit(
            &ep,
            "nested/my café.jpg",
            b"v2",
            CollisionPolicy::AutoSuffix
        )
        .unwrap(),
        CommitOutcome::Committed(RelPath::parse("nested/my café_1.jpg").unwrap(), 2)
    );
    assert_eq!(
        stage_and_commit(
            &ep,
            "nested/my café.jpg",
            b"v3",
            CollisionPolicy::AutoSuffix
        )
        .unwrap(),
        CommitOutcome::Committed(RelPath::parse("nested/my café_2.jpg").unwrap(), 2)
    );
    assert_eq!(
        stage_and_commit(
            &ep,
            "nested/my café.jpg",
            b"replaced",
            CollisionPolicy::Overwrite
        )
        .unwrap(),
        CommitOutcome::Committed(RelPath::parse("nested/my café.jpg").unwrap(), 8)
    );
    let big2 = payload(9_000, 0x777);
    assert_eq!(
        stage_and_commit(&ep, "big.dng", &big2, CollisionPolicy::Overwrite).unwrap(),
        CommitOutcome::Committed(RelPath::parse("big.dng").unwrap(), 9_000)
    );
    assert_eq!(
        SourceEndpoint::stat(&ep, &RelPath::parse("big.dng").unwrap())
            .unwrap()
            .unwrap()
            .size_bytes,
        Some(9_000)
    );
}

#[test]
fn box_concurrent_folder_creation_and_409_recovery() {
    for empty_body in [false, true] {
        let bx = MockBox::start("box-tok");
        {
            let mut st = bx.state.lock().unwrap();
            st.empty_conflict_body = empty_body;
            st.force_409_on_first_mkdir = Some("new_a".into());
        }
        let auth = TokenProvider::bearer("box-tok").unwrap();
        let barrier = Arc::new(Barrier::new(8));
        thread::scope(|sc| {
            for i in 0..8 {
                let cfg = bx.cfg();
                let tok = auth.clone();
                let bar = Arc::clone(&barrier);
                sc.spawn(move || {
                    let ep = BoxEndpoint::with_token(
                        EndpointUri::parse("box://0/new_a").unwrap(),
                        &cfg,
                        test_opts(),
                        tok,
                    )
                    .unwrap();
                    bar.wait();
                    stage_and_commit(
                        &ep,
                        &format!("new_b/f{i}.jpg"),
                        format!("data-{i}").as_bytes(),
                        CollisionPolicy::Fail,
                    )
                    .unwrap();
                });
            }
        });
        let st = bx.state.lock().unwrap();
        assert!(
            st.folder_conflicts >= 1,
            "expected 409 recovery (empty={empty_body})"
        );
        assert_eq!(st.folders.values().filter(|f| f.name == "new_a").count(), 1);
        assert_eq!(st.folders.values().filter(|f| f.name == "new_b").count(), 1);
        assert_eq!(st.files.len(), 8);
    }
}

#[test]
fn box_events_watcher_polling_and_restart() {
    let bx = MockBox::start("box-tok");
    let a_id = bx
        .state
        .lock()
        .unwrap()
        .put_file("Watch/a.jpg", b"v1".to_vec(), Some("1"));
    let auth = TokenProvider::bearer("box-tok").unwrap();
    let uri = EndpointUri::parse("box://0/Watch").unwrap();
    let store = SeenStore::open_in_memory().unwrap();
    let wcfg = WatchConfig {
        quiescence: Duration::from_millis(20),
        poll_interval: Duration::from_millis(30),
        check_interval: Duration::from_millis(10),
        ..Default::default()
    };

    let ep = Arc::new(bx.ep(uri.as_str(), &bx.cfg(), auth.clone()));
    let h = Watcher::start_remote(ep.clone(), wcfg, store.clone()).unwrap();
    let evs = recv_events(h.events(), 1, Duration::from_secs(5));
    assert_eq!(
        (evs[0].kind, evs[0].entry.key.as_str()),
        (WatchEventKind::Created, "a.jpg")
    );
    h.mark_seen(&evs[0].entry, None).unwrap();
    let saved = wait_for_saved_etag(&store, &uri, Duration::from_secs(5));
    assert!(saved.starts_with("box-stream:"));

    // Irrelevant event -> NotModified and zero folder re-lists.
    let list_before = {
        let mut st = bx.state.lock().unwrap();
        st.push_event("ITEM_DOWNLOAD");
        st.list_calls
    };
    assert_eq!(ep.list(Some(&saved)).unwrap(), ListingResult::NotModified);
    assert_eq!(bx.state.lock().unwrap().list_calls, list_before);

    // Add b.jpg and modify a.jpg.
    {
        let mut st = bx.state.lock().unwrap();
        st.put_file("Watch/b.jpg", b"bbb".to_vec(), Some("1"));
        st.put_file("Watch/a.jpg", b"v22".to_vec(), Some("2"));
    }
    let mut evs = recv_events(h.events(), 2, Duration::from_secs(5));
    evs.sort_by(|x, y| x.entry.key.cmp(&y.entry.key));
    assert_eq!(
        (evs[0].kind, evs[0].entry.key.as_str()),
        (WatchEventKind::Modified, "a.jpg")
    );
    assert_eq!(
        (evs[1].kind, evs[1].entry.key.as_str()),
        (WatchEventKind::Created, "b.jpg")
    );
    for ev in &evs {
        h.mark_seen(&ev.entry, None).unwrap();
    }

    // Delete a.jpg -> Removed.
    {
        let mut st = bx.state.lock().unwrap();
        st.files.remove(&a_id);
        st.push_event("ITEM_TRASH");
    }
    let evs = recv_events(h.events(), 1, Duration::from_secs(5));
    assert_eq!(
        (evs[0].kind, evs[0].entry.key.as_str()),
        (WatchEventKind::Removed, "a.jpg")
    );
    h.mark_removed("a.jpg").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let expected_pos = format!("box-stream:{}", bx.state.lock().unwrap().stream_pos);
    while store.get_source_etag(&uri).unwrap().as_deref() != Some(expected_pos.as_str()) {
        assert!(Instant::now() < deadline, "etag did not advance");
        thread::sleep(Duration::from_millis(20));
    }
    h.stop();

    // Restart with fresh endpoint + same SeenStore: no dupes, detects c.jpg.
    let ep2 = Arc::new(bx.ep(uri.as_str(), &bx.cfg(), auth));
    let h2 = Watcher::start_remote(ep2.clone(), wcfg, store).unwrap();
    assert!(
        h2.events()
            .recv_timeout(Duration::from_millis(120))
            .is_err()
    );
    bx.state
        .lock()
        .unwrap()
        .put_file("Watch/c.jpg", b"ccc".to_vec(), Some("1"));
    let evs = recv_events(h2.events(), 1, Duration::from_secs(5));
    assert_eq!(
        (evs[0].kind, evs[0].entry.key.as_str()),
        (WatchEventKind::Created, "c.jpg")
    );
    h2.stop();

    // 410 Gone triggers full resync.
    bx.state.lock().unwrap().events_gone_once = true;
    let ListingResult::Entries { entries, .. } = ep2.list(Some("box-stream:1")).unwrap() else {
        panic!("expected resync entries");
    };
    assert_eq!(entries.len(), 2);
}

#[test]
fn onedrive_pagination_drives_hashes_redirect_striped_and_etag_drift() {
    let od = MockOneDrive::start("od-secret-token");
    let evil_hits = Arc::new(AtomicUsize::new(0));
    let eh = Arc::clone(&evil_hits);
    let evil = TestServer::spawn(1, move |req| {
        eh.fetch_add(1, Ordering::SeqCst);
        respond_empty(req, 200, &[]);
    });
    let big = payload(20 * 1024, 0xabcd);
    let sha_only_hex = sha256_hex(b"sha-only");
    {
        let mut st = od.state.lock().unwrap();
        st.put_file("me", "Photos/2026/a.jpg", b"aaa".to_vec(), Some("\"e1\""));
        st.put_file("me", "Photos/2026/b.jpg", b"bbb".to_vec(), None);
        st.files
            .get_mut(&("me".into(), "Photos/2026/b.jpg".into()))
            .unwrap()
            .c_tag = Some("c-tag-b".into());
        st.put_file("me", "Photos/2026/c.jpg", b"sha-only".to_vec(), None);
        st.put_file("me", "Photos/2026/d.jpg", b"qxor".to_vec(), None);
        let df = st
            .files
            .get_mut(&("me".into(), "Photos/2026/d.jpg".into()))
            .unwrap();
        df.sha256 = None;
        df.quick_xor = Some("qxor-hash-d".into());
        st.put_file(
            "me",
            "Photos/2026/sub/big.dng",
            big.clone(),
            Some("\"big1\""),
        );
        st.put_file(
            "me",
            "Photos/2026/.mudroom-part-x",
            b"tmp".to_vec(),
            Some("\"t\""),
        );
        st.put_file(
            "b!AbCd_123",
            "Archive/raw.dng",
            b"drv".to_vec(),
            Some("\"d1\""),
        );
    }

    let auth = TokenProvider::bearer("od-secret-token").unwrap();
    let ep = Arc::new(
        OneDriveEndpoint::from_lookup(
            EndpointUri::parse("onedrive://me/Photos/2026").unwrap(),
            &OneDriveConfig::default(),
            test_opts(),
            &|k| match k {
                "MUDROOM_ONEDRIVE_TOKEN" => Some("od-secret-token".into()),
                "MUDROOM_ONEDRIVE_ENDPOINT" => Some(od.graph.url.clone()),
                _ => None,
            },
        )
        .unwrap(),
    );
    assert_eq!(
        ep.open_random_checked(&RelPath::parse("sub/big.dng").unwrap(), None)
            .unwrap()
            .etag
            .as_deref(),
        Some("\"big1\"")
    );
    let ListingResult::Entries { entries, etag } = ep.list(None).unwrap() else {
        panic!("expected entries");
    };
    assert!(etag.as_deref().is_some_and(|e| e.starts_with("od-delta:")));
    let keys: Vec<_> = entries.iter().map(|e| e.key.as_str()).collect();
    assert_eq!(keys, ["a.jpg", "b.jpg", "c.jpg", "d.jpg", "sub/big.dng"]);
    assert_eq!(entries[0].etag.as_deref(), Some("\"e1\""));
    assert_eq!(entries[1].etag.as_deref(), Some("\"c-tag-b\""));
    assert_eq!(
        entries[2].etag.as_deref(),
        Some(format!("\"{sha_only_hex}\"").as_str())
    );
    assert_eq!(entries[3].etag.as_deref(), Some("\"qxor-hash-d\""));
    assert!(entries[0].mtime_ns.is_some());

    // Explicit drives/<id> URI.
    let drv_ep = od.ep(
        "onedrive://drives/b!AbCd_123/Archive",
        &od.cfg(),
        auth.clone(),
    );
    assert_eq!(
        SourceEndpoint::stat(&drv_ep, &RelPath::parse("raw.dng").unwrap())
            .unwrap()
            .unwrap()
            .size_bytes,
        Some(3)
    );
    drv_ep.remove(&RelPath::parse("raw.dng").unwrap()).unwrap();
    assert!(matches!(
        drv_ep.remove(&RelPath::parse("raw.dng").unwrap()),
        Err(TransferError::NotFound(_))
    ));

    // Missing prefix -> empty.
    let miss = od.ep("onedrive://me/Nope", &od.cfg(), auth);
    let ListingResult::Entries { entries, .. } = miss.list(None).unwrap() else {
        panic!("expected empty");
    };
    assert!(entries.is_empty());

    // Cross-origin @odata.nextLink rejected fail-closed.
    od.state.lock().unwrap().evil_next_link = Some(format!("{}/next", evil.url));
    assert!(matches!(ep.list(None), Err(TransferError::InvalidUri(_))));
    assert_eq!(evil_hits.load(Ordering::SeqCst), 0);

    // StripedReader over 302 -> separate-origin CDN.
    let tmp = TempDir::new().unwrap();
    let dst = Arc::new(FileEndpoint::from_path(tmp.path()).unwrap());
    let eng = TransportEngine::new(
        TransportConfig {
            chunk_size: 4096,
            stripe_threshold_bytes: 4096,
            threads: Some(4),
            ..Default::default()
        },
        None,
    )
    .unwrap();
    let rep = eng
        .transfer_one(TransferRequest {
            source: ep.clone(),
            destinations: vec![dst],
            entry: EntryMeta {
                key: "sub/big.dng".into(),
                size_bytes: Some(big.len() as u64),
                etag: Some("\"big1\"".into()),
                ..Default::default()
            },
            transform: passthrough_tx(CollisionPolicy::Fail),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert_eq!(rep.method, Some(TransferMethod::Striped));
    assert_eq!(rep.blake3, Some(hash_bytes(&big)));

    // Mid-StripedReader ETag drift (206 + 412).
    for (mode, dir) in [(DriftMode::Header206, "d1"), (DriftMode::Status412, "d2")] {
        let out = tmp.path().join(dir);
        std::fs::create_dir(&out).unwrap();
        {
            let mut st = od.state.lock().unwrap();
            st.range_calls = 0;
            st.drift_mode = mode;
            st.drift_after_range = 1;
        }
        let err = eng
            .transfer_one(TransferRequest {
                source: ep.clone(),
                destinations: vec![Arc::new(FileEndpoint::from_path(&out).unwrap())],
                entry: EntryMeta {
                    key: "sub/big.dng".into(),
                    size_bytes: Some(big.len() as u64),
                    etag: Some("\"big1\"".into()),
                    ..Default::default()
                },
                transform: passthrough_tx(CollisionPolicy::Fail),
                mode: TransferMode::Copy,
                sequence: 1,
                resume: false,
            })
            .unwrap_err();
        assert!(matches!(err, TransferError::EtagChanged(_)), "got {err:?}");
        assert!(!out.join("sub/big.dng").exists());
    }

    let st = od.state.lock().unwrap();
    assert!(st.cdn_calls >= 5);
    assert!(
        st.cdn_auths.iter().all(Option::is_none),
        "CDN saw auth: {:?}",
        st.cdn_auths
    );
}

#[test]
fn onedrive_uploads_small_chunked_no_auth_abort_cancel_and_collisions() {
    let od = MockOneDrive::start("od-up-tok");
    let auth = TokenProvider::bearer("od-up-tok").unwrap();
    let mut cfg = od.cfg();
    cfg.chunk_threshold_bytes = 4096;
    cfg.chunk_size_bytes = 4096;
    let ep = od.ep("onedrive://me/Out", &cfg, auth);

    // Small + 0-byte + spaces/unicode.
    assert_eq!(
        stage_and_commit(&ep, "empty.bin", b"", CollisionPolicy::Fail).unwrap(),
        CommitOutcome::Committed(RelPath::parse("empty.bin").unwrap(), 0)
    );
    assert_eq!(
        stage_and_commit(
            &ep,
            "sub/my photo.jpg",
            b"hello-1234",
            CollisionPolicy::Fail
        )
        .unwrap(),
        CommitOutcome::Committed(RelPath::parse("sub/my photo.jpg").unwrap(), 10)
    );

    // Chunked upload (3 chunks: 4096 + 4096 + 1808) -> separate-origin pre-auth uploadUrl.
    let big = payload(10_000, 0x42);
    assert_eq!(
        stage_and_commit(&ep, "big.dng", &big, CollisionPolicy::Fail).unwrap(),
        CommitOutcome::Committed(RelPath::parse("big.dng").unwrap(), 10_000)
    );
    assert_eq!(
        od.state.lock().unwrap().files[&("me".into(), "Out/big.dng".into())].data,
        big
    );

    // Mid-chunk 500 -> DELETE abort + redacted error URL.
    od.state.lock().unwrap().fail_chunk_index = Some(2);
    let err = stage_and_commit(&ep, "fail.dng", &big, CollisionPolicy::Fail).unwrap_err();
    assert!(matches!(err, TransferError::Http(500, _)));
    assert!(
        !err.to_string().contains("secret-up-tok"),
        "leaked token: {err}"
    );
    assert!(!err.to_string().contains("tempauth"));
    assert_eq!(od.state.lock().unwrap().aborted_sessions.len(), 1);
    assert!(
        SourceEndpoint::stat(&ep, &RelPath::parse("fail.dng").unwrap())
            .unwrap()
            .is_none()
    );

    // Final chunk 202 (incomplete) -> DELETE abort.
    od.state.lock().unwrap().final_chunk_202_once = true;
    assert!(matches!(
        stage_and_commit(&ep, "incomplete.dng", &big, CollisionPolicy::Fail),
        Err(TransferError::Http(202, _))
    ));
    assert_eq!(od.state.lock().unwrap().aborted_sessions.len(), 2);

    // Cancellation mid-session via open_staged_with -> Cancelled + DELETE abort.
    let cancel = CancellationToken::new();
    od.state.lock().unwrap().cancel_after_chunk = Some((1, cancel.clone()));
    assert!(matches!(
        stage_and_commit_with(
            &ep,
            "cancel.dng",
            &big,
            CollisionPolicy::Fail,
            Some(&cancel)
        ),
        Err(TransferError::Cancelled(_))
    ));
    assert_eq!(od.state.lock().unwrap().aborted_sessions.len(), 3);

    // CollisionPolicy: Fail, SkipIfSameHash (fast-path sha256 diff + same), AutoSuffix, Overwrite.
    assert!(matches!(
        stage_and_commit(
            &ep,
            "sub/my photo.jpg",
            b"hello-1234",
            CollisionPolicy::Fail
        ),
        Err(TransferError::Collision(_))
    ));
    let cdn_before = od.state.lock().unwrap().cdn_calls;
    assert!(matches!(
        stage_and_commit(
            &ep,
            "sub/my photo.jpg",
            b"world-5678",
            CollisionPolicy::SkipIfSameHash
        ),
        Err(TransferError::Collision(_))
    ));
    assert_eq!(od.state.lock().unwrap().cdn_calls, cdn_before);
    assert_eq!(
        stage_and_commit(
            &ep,
            "sub/my photo.jpg",
            b"hello-1234",
            CollisionPolicy::SkipIfSameHash
        )
        .unwrap(),
        CommitOutcome::SkippedSameHash(RelPath::parse("sub/my photo.jpg").unwrap())
    );
    assert_eq!(
        stage_and_commit(&ep, "sub/my photo.jpg", b"v2", CollisionPolicy::AutoSuffix).unwrap(),
        CommitOutcome::Committed(RelPath::parse("sub/my photo_1.jpg").unwrap(), 2)
    );
    assert_eq!(
        stage_and_commit(&ep, "sub/my photo.jpg", b"new", CollisionPolicy::Overwrite).unwrap(),
        CommitOutcome::Committed(RelPath::parse("sub/my photo.jpg").unwrap(), 3)
    );

    // Pre-authenticated uploadUrl server NEVER received Authorization.
    let st = od.state.lock().unwrap();
    assert!(!st.upload_auths.is_empty());
    assert!(
        st.upload_auths.iter().all(Option::is_none),
        "uploadUrl saw auth: {:?}",
        st.upload_auths
    );
}

#[test]
fn onedrive_delta_watcher_incremental_410_and_restart() {
    let od = MockOneDrive::start("od-tok");
    od.state
        .lock()
        .unwrap()
        .put_file("me", "Watch/a.jpg", b"v1".to_vec(), Some("\"1\""));
    let auth = TokenProvider::bearer("od-tok").unwrap();
    let uri = EndpointUri::parse("onedrive://me/Watch").unwrap();
    let store = SeenStore::open_in_memory().unwrap();
    let wcfg = WatchConfig {
        quiescence: Duration::from_millis(20),
        poll_interval: Duration::from_millis(30),
        check_interval: Duration::from_millis(10),
        ..Default::default()
    };

    let ep = Arc::new(od.ep(uri.as_str(), &od.cfg(), auth.clone()));
    let h = Watcher::start_remote(ep.clone(), wcfg, store.clone()).unwrap();
    let evs = recv_events(h.events(), 1, Duration::from_secs(5));
    assert_eq!(
        (evs[0].kind, evs[0].entry.key.as_str()),
        (WatchEventKind::Created, "a.jpg")
    );
    h.mark_seen(&evs[0].entry, None).unwrap();
    let saved = wait_for_saved_etag(&store, &uri, Duration::from_secs(5));
    assert!(saved.starts_with("od-delta:"));

    let children_before = od.state.lock().unwrap().children_calls;
    assert_eq!(ep.list(Some(&saved)).unwrap(), ListingResult::NotModified);
    assert_eq!(od.state.lock().unwrap().children_calls, children_before);

    // Incremental delta: add b.jpg, sub/c.jpg, modify a.jpg — zero extra /children calls!
    {
        let mut st = od.state.lock().unwrap();
        st.put_file("me", "Watch/b.jpg", b"bbb".to_vec(), Some("\"1\""));
        st.put_file("me", "Watch/sub/c.jpg", b"ccc".to_vec(), Some("\"1\""));
        st.put_file("me", "Watch/a.jpg", b"v22".to_vec(), Some("\"2\""));
    }
    let mut evs = recv_events(h.events(), 3, Duration::from_secs(5));
    evs.sort_by(|x, y| x.entry.key.cmp(&y.entry.key));
    assert_eq!(
        (evs[0].kind, evs[0].entry.key.as_str()),
        (WatchEventKind::Modified, "a.jpg")
    );
    assert_eq!(
        (evs[1].kind, evs[1].entry.key.as_str()),
        (WatchEventKind::Created, "b.jpg")
    );
    assert_eq!(
        (evs[2].kind, evs[2].entry.key.as_str()),
        (WatchEventKind::Created, "sub/c.jpg")
    );
    for ev in &evs {
        h.mark_seen(&ev.entry, None).unwrap();
    }

    // Incremental delete of a.jpg — still zero extra /children calls!
    od.state.lock().unwrap().delete_file("me", "Watch/a.jpg");
    let evs = recv_events(h.events(), 1, Duration::from_secs(5));
    assert_eq!(
        (evs[0].kind, evs[0].entry.key.as_str()),
        (WatchEventKind::Removed, "a.jpg")
    );
    h.mark_removed("a.jpg").unwrap();
    assert_eq!(
        od.state.lock().unwrap().children_calls,
        children_before,
        "delta should apply incrementally without /children rescan"
    );

    let want_suffix = format!("token={}", od.state.lock().unwrap().delta_seq);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !store
        .get_source_etag(&uri)
        .unwrap()
        .is_some_and(|e| e.ends_with(&want_suffix))
    {
        assert!(Instant::now() < deadline, "deltaLink did not advance");
        thread::sleep(Duration::from_millis(20));
    }
    h.stop();

    // Restart with fresh endpoint + same SeenStore.
    let ep2 = Arc::new(od.ep(uri.as_str(), &od.cfg(), auth));
    let h2 = Watcher::start_remote(ep2.clone(), wcfg, store).unwrap();
    assert!(
        h2.events()
            .recv_timeout(Duration::from_millis(120))
            .is_err()
    );
    od.state
        .lock()
        .unwrap()
        .put_file("me", "Watch/d.jpg", b"ddd".to_vec(), Some("\"1\""));
    let evs = recv_events(h2.events(), 1, Duration::from_secs(5));
    assert_eq!(
        (evs[0].kind, evs[0].entry.key.as_str()),
        (WatchEventKind::Created, "d.jpg")
    );
    h2.stop();

    // 410 Gone resync + cross-origin deltaLink rejection.
    od.state.lock().unwrap().delta_gone_once = true;
    let ListingResult::Entries { entries, .. } = ep2.list(Some(&saved)).unwrap() else {
        panic!("expected 410 resync");
    };
    assert_eq!(entries.len(), 3);
    assert!(matches!(
        ep2.list(Some("od-delta:http://127.0.0.1:1/evil?token=1")),
        Err(TransferError::InvalidUri(_))
    ));
    od.state.lock().unwrap().evil_delta_link = Some("http://127.0.0.1:1/evil?token=2".into());
    assert!(matches!(ep2.list(None), Err(TransferError::InvalidUri(_))));
}

#[test]
fn cross_provider_box_to_onedrive_isolation_and_oauth2_refresh() {
    let bx = MockBox::start("box-access-1");
    let od = MockOneDrive::start("od-access-1");
    let big = payload(12_000, 0x5555);
    {
        let mut st = bx.state.lock().unwrap();
        st.put_file("In/small.jpg", b"tiny".to_vec(), Some("b1"));
        st.put_file("In/big.dng", big.clone(), Some("b2"));
    }

    let box_rts = Arc::new(Mutex::new(Vec::<String>::new()));
    let br = Arc::clone(&box_rts);
    let box_oauth = TestServer::spawn(2, move |mut req| {
        assert!(hdr_val(&req, "authorization").is_none());
        let body = String::from_utf8(read_body(&mut req)).unwrap();
        let p: HashMap<String, String> = url::form_urlencoded::parse(body.as_bytes())
            .into_owned()
            .collect();
        assert_eq!(p["grant_type"], "refresh_token");
        assert_eq!(p["client_id"], "box-cid");
        assert_eq!(p["client_secret"], "box-csec");
        let rt = p["refresh_token"].clone();
        br.lock().unwrap().push(rt.clone());
        match rt.as_str() {
            "box-rt-1" => respond_json(
                req,
                200,
                &json!({ "access_token": "box-access-1", "expires_in": 3600, "refresh_token": "box-rt-2" }),
                &[],
            ),
            "box-rt-2" => respond_json(
                req,
                200,
                &json!({ "access_token": "box-access-2", "expires_in": 3600, "refresh_token": "box-rt-3" }),
                &[],
            ),
            _ => respond_empty(req, 400, &[]),
        }
    });

    let od_refreshes = Arc::new(AtomicUsize::new(0));
    let odr = Arc::clone(&od_refreshes);
    let od_oauth = TestServer::spawn(2, move |mut req| {
        assert!(hdr_val(&req, "authorization").is_none());
        let body = String::from_utf8(read_body(&mut req)).unwrap();
        let p: HashMap<String, String> = url::form_urlencoded::parse(body.as_bytes())
            .into_owned()
            .collect();
        assert_eq!(p["client_id"], "od-cid");
        assert_eq!(p["client_secret"], "od-csec");
        assert_eq!(p["refresh_token"], "od-rt-1");
        assert_eq!(p["scope"], "Files.ReadWrite offline_access");
        odr.fetch_add(1, Ordering::SeqCst);
        respond_json(
            req,
            200,
            &json!({ "access_token": "od-access-1", "expires_in": 3600 }),
            &[],
        );
    });

    let box_rcfg = OAuth2Credentials {
        token_url: format!("{}/oauth2/token", box_oauth.url),
        client_id: "box-cid".into(),
        client_secret: "box-csec".into(),
        refresh_token: "box-rt-1".into(),
        scope: None,
        expiry_margin: Duration::from_secs(60),
    };
    let dbg = format!("{box_rcfg:?}");
    assert!(!dbg.contains("box-csec") && !dbg.contains("box-rt-1"));
    let box_auth = TokenProvider::oauth2(box_rcfg, Duration::from_secs(5)).unwrap();
    let od_auth = TokenProvider::oauth2(
        OAuth2Credentials {
            token_url: format!("{}/token", od_oauth.url),
            client_id: "od-cid".into(),
            client_secret: "od-csec".into(),
            refresh_token: "od-rt-1".into(),
            scope: Some("Files.ReadWrite offline_access".into()),
            expiry_margin: Duration::from_secs(60),
        },
        Duration::from_secs(5),
    )
    .unwrap();

    let mut bcfg = bx.cfg();
    bcfg.chunk_threshold_bytes = 4096;
    let mut ocfg = od.cfg();
    ocfg.chunk_threshold_bytes = 4096;
    ocfg.chunk_size_bytes = 4096;

    let box_in = Arc::new(bx.ep("box://0/In", &bcfg, box_auth.clone()));
    let od_out = Arc::new(od.ep("onedrive://me/Out", &ocfg, od_auth));
    let eng = TransportEngine::new(
        TransportConfig {
            chunk_size: 4096,
            stripe_threshold_bytes: 4096,
            threads: Some(4),
            ..Default::default()
        },
        None,
    )
    .unwrap();

    // Move box://0/In -> onedrive://me/Out (fetches box-access-1 via box-rt-1, rotates to box-rt-2).
    let rep = eng
        .transfer_batch(BatchTransferRequest {
            source: box_in,
            destinations: vec![od_out.clone()],
            entries: None,
            transform: passthrough_tx(CollisionPolicy::Fail),
            mode: TransferMode::Move,
            resume: false,
        })
        .unwrap();
    assert_eq!((rep.files_succeeded, rep.files_failed), (2, 0));
    assert!(bx.state.lock().unwrap().files.is_empty());

    // Rotate Box token on server -> copy back onedrive://me/Out -> box://0/Back uses rotated box-rt-2.
    bx.state.lock().unwrap().valid_token = "box-access-2".into();
    let box_back = Arc::new(bx.ep("box://0/Back", &bcfg, box_auth));
    let rep2 = eng
        .transfer_batch(BatchTransferRequest {
            source: od_out,
            destinations: vec![box_back],
            entries: None,
            transform: passthrough_tx(CollisionPolicy::Fail),
            mode: TransferMode::Copy,
            resume: false,
        })
        .unwrap();
    assert_eq!((rep2.files_succeeded, rep2.files_failed), (2, 0));
    assert_eq!(*box_rts.lock().unwrap(), vec!["box-rt-1", "box-rt-2"]);
    assert_eq!(od_refreshes.load(Ordering::SeqCst), 1);

    // Strict cross-provider credential isolation.
    let bst = bx.state.lock().unwrap();
    for a in bst.api_auths.iter().chain(&bst.upload_auths) {
        let s = a.as_deref().unwrap_or("");
        assert!(!s.contains("od-"), "Box saw OneDrive token: {s}");
        assert!(s.starts_with("Bearer box-"), "unexpected Box auth: {s}");
    }
    assert!(bst.cdn_auths.iter().all(Option::is_none));
    let ost = od.state.lock().unwrap();
    for a in &ost.graph_auths {
        let s = a.as_deref().unwrap_or("");
        assert!(!s.contains("box-"), "OneDrive saw Box token: {s}");
        assert_eq!(s, "Bearer od-access-1");
    }
    assert!(ost.cdn_auths.iter().all(Option::is_none));
    assert!(ost.upload_auths.iter().all(Option::is_none));
}

#[test]
fn malformed_commit_and_chunk_acks_fail_closed_and_abort() {
    // Box: empty 200 OK commit, empty entries commit, and short part ack all fail + DELETE abort.
    let mode = Arc::new(Mutex::new("empty_commit"));
    let aborts = Arc::new(AtomicUsize::new(0));
    let (m, ab) = (Arc::clone(&mode), Arc::clone(&aborts));
    let box_srv = TestServer::spawn(2, move |mut req| {
        let (path, _) = split_url(req.url());
        let _ = read_body(&mut req);
        let cur = *m.lock().unwrap();
        match (req.method().clone(), path.as_str()) {
            (Method::Get, "/2.0/events") => {
                respond_json(
                    req,
                    200,
                    &json!({ "next_stream_position": 1, "entries": [] }),
                    &[],
                );
            }
            (Method::Get, "/2.0/folders/0/items") => {
                if cur == "bad_list" {
                    respond_json(req, 200, &json!({}), &[]);
                } else {
                    respond_json(req, 200, &json!({ "entries": [] }), &[]);
                }
            }
            (Method::Post, "/2.0/files/upload_sessions") => {
                respond_json(req, 201, &json!({ "id": "s1", "part_size": 4096 }), &[]);
            }
            (Method::Put, "/2.0/files/upload_sessions/s1") => {
                let sz = if cur == "short_part" { 100 } else { 4096 };
                respond_json(
                    req,
                    200,
                    &json!({ "part": { "part_id": "p1", "offset": 0, "size": sz } }),
                    &[],
                );
            }
            (Method::Post, "/2.0/files/upload_sessions/s1/commit") => match cur {
                "empty_commit" => respond_empty(req, 200, &[]),
                _ => respond_json(req, 201, &json!({ "entries": [] }), &[]),
            },
            (Method::Delete, "/2.0/files/upload_sessions/s1") => {
                ab.fetch_add(1, Ordering::SeqCst);
                respond_empty(req, 204, &[]);
            }
            _ => respond_empty(req, 404, &[]),
        }
    });
    let bep = BoxEndpoint::with_token(
        EndpointUri::parse("box://0").unwrap(),
        &BoxConfig {
            endpoint: Some(box_srv.url.clone()),
            upload_endpoint: Some(box_srv.url.clone()),
            chunk_threshold_bytes: 4096,
            ..Default::default()
        },
        test_opts(),
        TokenProvider::bearer("t").unwrap(),
    )
    .unwrap();
    let one_part = payload(4096, 1);
    for (i, case) in ["empty_commit", "empty_entries", "short_part"]
        .into_iter()
        .enumerate()
    {
        *mode.lock().unwrap() = case;
        let err = stage_and_commit(&bep, "x.bin", &one_part, CollisionPolicy::Fail).unwrap_err();
        assert!(err.is_retryable(), "{case}: {err:?}");
        assert_eq!(aborts.load(Ordering::SeqCst), i + 1, "{case} did not abort");
    }
    *mode.lock().unwrap() = "bad_list";
    assert!(bep.list(None).is_err());

    // OneDrive: missing/short 202 nextExpectedRanges, empty 200 OK final PUT, and {} listing.
    let od_mode = Arc::new(Mutex::new("missing_ack"));
    let od_aborts = Arc::new(AtomicUsize::new(0));
    let od_url_cell = Arc::new(Mutex::new(String::new()));
    let (om, oab, ouc) = (
        Arc::clone(&od_mode),
        Arc::clone(&od_aborts),
        Arc::clone(&od_url_cell),
    );
    let od_srv = TestServer::spawn(2, move |mut req| {
        let (path, _) = split_url(req.url());
        let cr = hdr_val(&req, "content-range").map(str::to_owned);
        let _ = read_body(&mut req);
        let cur = *om.lock().unwrap();
        match (req.method().clone(), path.as_str()) {
            (Method::Get, "/me/drive/root/delta") => {
                let base = ouc.lock().unwrap().clone();
                respond_json(
                    req,
                    200,
                    &json!({ "value": [], "@odata.deltaLink": format!("{base}/me/drive/root/delta?token=1") }),
                    &[],
                );
            }
            (Method::Get, "/me/drive/root/children") => respond_json(req, 200, &json!({}), &[]),
            (Method::Post, "/me/drive/root:/x.bin:/createUploadSession") => {
                let base = ouc.lock().unwrap().clone();
                respond_json(
                    req,
                    200,
                    &json!({ "uploadUrl": format!("{base}/up/s1") }),
                    &[],
                );
            }
            (Method::Put, "/up/s1") => {
                let (_, e, tot) = parse_content_range_hdr(cr.as_deref().unwrap());
                if e + 1 < tot {
                    match cur {
                        "missing_ack" => {
                            respond_json(req, 202, &json!({ "nextExpectedRanges": [] }), &[])
                        }
                        "omitted_ack" => respond_json(req, 202, &json!({}), &[]),
                        "short_ack" => {
                            respond_json(req, 202, &json!({ "nextExpectedRanges": ["100-"] }), &[])
                        }
                        "ahead_ack" => {
                            respond_json(req, 202, &json!({ "nextExpectedRanges": ["4500-"] }), &[])
                        }
                        "garbage_end_ack" => respond_json(
                            req,
                            202,
                            &json!({ "nextExpectedRanges": ["4096-garbage"] }),
                            &[],
                        ),
                        "oob_end_ack" => respond_json(
                            req,
                            202,
                            &json!({ "nextExpectedRanges": ["4096-5000"] }),
                            &[],
                        ),
                        _ => respond_json(
                            req,
                            202,
                            &json!({ "nextExpectedRanges": [format!("{}-", e + 1)] }),
                            &[],
                        ),
                    }
                } else {
                    match cur {
                        "empty_final" => respond_empty(req, 200, &[]),
                        _ => respond_json(req, 201, &json!({}), &[]),
                    }
                }
            }
            (Method::Delete, "/up/s1") => {
                oab.fetch_add(1, Ordering::SeqCst);
                respond_empty(req, 204, &[]);
            }
            _ => respond_empty(req, 404, &[]),
        }
    });
    *od_url_cell.lock().unwrap() = od_srv.url.clone();
    let oep = OneDriveEndpoint::with_token(
        EndpointUri::parse("onedrive://me").unwrap(),
        &OneDriveConfig {
            endpoint: Some(od_srv.url.clone()),
            chunk_threshold_bytes: 4096,
            chunk_size_bytes: 4096,
            ..Default::default()
        },
        test_opts(),
        TokenProvider::bearer("t").unwrap(),
    )
    .unwrap();
    let two_parts = payload(5000, 2);
    for (i, case) in [
        "missing_ack",
        "omitted_ack",
        "short_ack",
        "ahead_ack",
        "garbage_end_ack",
        "oob_end_ack",
        "empty_final",
        "missing_id",
    ]
    .into_iter()
    .enumerate()
    {
        *od_mode.lock().unwrap() = case;
        let err = stage_and_commit(&oep, "x.bin", &two_parts, CollisionPolicy::Fail).unwrap_err();
        assert!(err.is_retryable(), "{case}: {err:?}");
        assert_eq!(
            od_aborts.load(Ordering::SeqCst),
            i + 1,
            "{case} did not abort"
        );
    }
    assert!(oep.list(None).is_err());
}

#[test]
fn self_move_aliases_preserve_source() {
    let eng = TransportEngine::new(TransportConfig::default(), None).unwrap();
    let data = payload(2048, 77);

    // box://root/a%2Bb -> box://0/a+b must NOT delete the only copy on Move.
    let bx = MockBox::start("box-tok");
    bx.state
        .lock()
        .unwrap()
        .put_file("a+b/keep.jpg", data.clone(), Some("1"));
    let bcfg = bx.cfg();
    let bsrc = Arc::new(bx.ep(
        "box://root/a%2Bb",
        &bcfg,
        TokenProvider::bearer("box-tok").unwrap(),
    ));
    let bdst = Arc::new(bx.ep(
        "box://0/a+b",
        &bcfg,
        TokenProvider::bearer("box-tok").unwrap(),
    ));
    for pol in [CollisionPolicy::SkipIfSameHash, CollisionPolicy::Overwrite] {
        let rep = eng
            .transfer_batch(BatchTransferRequest {
                source: Arc::clone(&bsrc) as Arc<dyn SourceEndpoint>,
                destinations: vec![Arc::clone(&bdst) as Arc<dyn DestEndpoint>],
                entries: None,
                transform: passthrough_tx(pol),
                mode: TransferMode::Move,
                resume: false,
            })
            .unwrap();
        assert_eq!((rep.files_succeeded, rep.files_failed), (1, 0), "{pol:?}");
        assert!(!rep.files[0].source_removed, "{pol:?}");
        assert!(
            SourceEndpoint::stat(bsrc.as_ref(), &RelPath::parse("keep.jpg").unwrap())
                .unwrap()
                .is_some()
        );
    }

    // onedrive://drv1/a%2Bb -> onedrive://drives/drv1/a+b must NOT delete the only copy on Move.
    let od = MockOneDrive::start("od-tok");
    od.state
        .lock()
        .unwrap()
        .put_file("drv1", "a+b/keep.jpg", data, Some("\"1\""));
    let ocfg = od.cfg();
    let osrc = Arc::new(od.ep(
        "onedrive://drv1/a%2Bb",
        &ocfg,
        TokenProvider::bearer("od-tok").unwrap(),
    ));
    let odst = Arc::new(od.ep(
        "onedrive://drives/drv1/a+b",
        &ocfg,
        TokenProvider::bearer("od-tok").unwrap(),
    ));
    for pol in [CollisionPolicy::SkipIfSameHash, CollisionPolicy::Overwrite] {
        let rep = eng
            .transfer_batch(BatchTransferRequest {
                source: Arc::clone(&osrc) as Arc<dyn SourceEndpoint>,
                destinations: vec![Arc::clone(&odst) as Arc<dyn DestEndpoint>],
                entries: None,
                transform: passthrough_tx(pol),
                mode: TransferMode::Move,
                resume: false,
            })
            .unwrap();
        assert_eq!((rep.files_succeeded, rep.files_failed), (1, 0), "{pol:?}");
        assert!(!rep.files[0].source_removed, "{pol:?}");
        assert!(
            SourceEndpoint::stat(osrc.as_ref(), &RelPath::parse("keep.jpg").unwrap())
                .unwrap()
                .is_some()
        );
    }
}

#[test]
fn stream_status_etag_quoting_and_folder_remove_guards() {
    let eng = TransportEngine::new(TransportConfig::default(), None).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let dst = Arc::new(FileEndpoint::from_path(tmp.path()).unwrap());

    // Box: web_link "a/b" ignored (P2.1), quoted expected ETag accepted (P3.3),
    // 202/204/206 and Content-Length mismatch rejected without deleting source on Move (P1.2).
    let box_mode = Arc::new(Mutex::new("202"));
    let box_deletes = Arc::new(AtomicUsize::new(0));
    let (bm, bd) = (Arc::clone(&box_mode), Arc::clone(&box_deletes));
    let box_srv = TestServer::spawn(2, move |req| {
        let (path, _) = split_url(req.url());
        let cur = *bm.lock().unwrap();
        match (req.method().clone(), path.as_str()) {
            (Method::Get, "/2.0/events") => respond_json(
                req,
                200,
                &json!({ "next_stream_position": 1, "entries": [] }),
                &[],
            ),
            (Method::Get, "/2.0/folders/0/items") => respond_json(
                req,
                200,
                &json!({ "entries": [
                    { "type": "web_link", "id": "w1", "name": "a/b" },
                    { "type": "file", "id": "f1", "name": "a.bin", "size": 5, "etag": "e1" }
                ] }),
                &[],
            ),
            (Method::Get, "/2.0/files/f1/content") => match cur {
                "202" => respond_empty(req, 202, &[("Retry-After", "1")]),
                "204" => respond_empty(req, 204, &[]),
                "206" => respond_empty(req, 206, &[]),
                _ => respond_empty(req, 200, &[("ETag", "\"e1\"")]),
            },
            (Method::Delete, "/2.0/files/f1") => {
                bd.fetch_add(1, Ordering::SeqCst);
                respond_empty(req, 204, &[]);
            }
            _ => respond_empty(req, 404, &[]),
        }
    });
    let bep = Arc::new(
        BoxEndpoint::with_token(
            EndpointUri::parse("box://0").unwrap(),
            &BoxConfig {
                endpoint: Some(box_srv.url.clone()),
                upload_endpoint: Some(box_srv.url.clone()),
                ..Default::default()
            },
            test_opts(),
            TokenProvider::bearer("bt").unwrap(),
        )
        .unwrap(),
    );
    let ListingResult::Entries { entries, .. } = bep.list(None).unwrap() else {
        panic!("expected entries");
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].key, "a.bin");
    let key = RelPath::parse("a.bin").unwrap();
    assert!(bep.open_random_checked(&key, Some("\"e1\"")).is_ok());

    let err = bep.open_stream(&key).err().unwrap();
    assert!(
        err.is_retryable() && !matches!(err, TransferError::EtagChanged(_)),
        "{err:?}"
    );
    let mv = eng.transfer_one(TransferRequest {
        source: bep.clone(),
        destinations: vec![dst.clone()],
        entry: EntryMeta {
            key: "a.bin".into(),
            ..Default::default()
        },
        transform: passthrough_tx(CollisionPolicy::Fail),
        mode: TransferMode::Move,
        sequence: 1,
        resume: false,
    });
    if let Ok(r) = &mv {
        assert!(!r.is_ok() && !r.source_removed, "{r:?}");
    }
    assert_eq!(box_deletes.load(Ordering::SeqCst), 0);
    assert!(!tmp.path().join("a.bin").exists());
    for (m, code) in [("204", 204), ("206", 206)] {
        *box_mode.lock().unwrap() = m;
        assert!(
            matches!(bep.open_stream(&key).err(), Some(TransferError::Http(c, _)) if c == code)
        );
    }
    *box_mode.lock().unwrap() = "short_200";
    assert!(matches!(
        bep.open_stream(&key).err(),
        Some(TransferError::SizeMismatch(_))
    ));

    // OneDrive: 501 /delta fallback (P2.2), package "a/b" ignored (P2.1), unquoted JSON eTag vs
    // quoted CDN ETag + cTag-only item with unrelated CDN ETag (P1.1), 202/204/206 rejected (P1.2),
    // transient 503 retry on redirected CDN hop with zero auth (P3.2), and non-file/folder remove
    // refused while file remove deletes by /items/{id} (P1.3).
    let cdn_calls = Arc::new(AtomicUsize::new(0));
    let cdn_auths = Arc::new(Mutex::new(Vec::new()));
    let (cc, ca) = (Arc::clone(&cdn_calls), Arc::clone(&cdn_auths));
    let cdn = TestServer::spawn(2, move |req| {
        ca.lock()
            .unwrap()
            .push(hdr_val(&req, "authorization").map(str::to_owned));
        let (path, _) = split_url(req.url());
        if path == "/a" {
            if cc.fetch_add(1, Ordering::SeqCst) == 0 {
                return respond_empty(req, 503, &[]);
            }
            let r = Response::from_data(b"hello".to_vec()).with_header(mk_hdr("ETag", "\"a1\""));
            let _ = req.respond(r);
        } else {
            let r =
                Response::from_data(b"world".to_vec()).with_header(mk_hdr("ETag", "\"cdn-99\""));
            let _ = req.respond(r);
        }
    });
    let od_mode = Arc::new(Mutex::new("ok"));
    let deleted_paths = Arc::new(Mutex::new(Vec::new()));
    let (om, dp, cdn_url) = (
        Arc::clone(&od_mode),
        Arc::clone(&deleted_paths),
        cdn.url.clone(),
    );
    let od_srv = TestServer::spawn(2, move |req| {
        let (path, _) = split_url(req.url());
        let cur = *om.lock().unwrap();
        let a_json = json!({
            "id": "id-a", "name": "a.jpg", "size": 5, "eTag": "a1",
            "lastModifiedDateTime": "2026-01-02T03:04:05Z", "file": {}
        });
        let c_json = json!({
            "id": "id-c", "name": "c.jpg", "size": 5, "cTag": "ct1",
            "lastModifiedDateTime": "2026-01-02T03:04:05Z", "file": {}
        });
        match (req.method().clone(), path.as_str()) {
            (Method::Get, "/me/drive/root/delta") => respond_empty(req, 501, &[]),
            (Method::Get, "/me/drive/root/children") => respond_json(
                req,
                200,
                &json!({ "value": [
                    { "id": "pkg1", "name": "a/b", "package": { "type": "oneNote" } },
                    a_json,
                    c_json
                ] }),
                &[],
            ),
            (Method::Get, "/me/drive/root:/a.jpg") => respond_json(req, 200, &a_json, &[]),
            (Method::Get, "/me/drive/root:/c.jpg") => respond_json(req, 200, &c_json, &[]),
            (Method::Get, "/me/drive/root:/note.one") => respond_json(
                req,
                200,
                &json!({ "id": "pkg2", "name": "note.one", "package": { "type": "oneNote" } }),
                &[],
            ),
            (Method::Get, "/me/drive/root:/a.jpg:/content") => match cur {
                "202" => respond_empty(req, 202, &[("Retry-After", "1")]),
                "204" => respond_empty(req, 204, &[]),
                "206" => respond_empty(req, 206, &[]),
                _ => respond_empty(req, 302, &[("Location", &format!("{cdn_url}/a"))]),
            },
            (Method::Get, "/me/drive/root:/c.jpg:/content") => {
                respond_empty(req, 302, &[("Location", &format!("{cdn_url}/c"))])
            }
            (Method::Delete, p) => {
                dp.lock().unwrap().push(p.to_owned());
                respond_empty(req, 204, &[]);
            }
            _ => respond_empty(req, 404, &[]),
        }
    });
    let mut opts = test_opts();
    opts.max_retries = 1;
    let oep = Arc::new(
        OneDriveEndpoint::with_token(
            EndpointUri::parse("onedrive://me").unwrap(),
            &OneDriveConfig {
                endpoint: Some(od_srv.url.clone()),
                ..Default::default()
            },
            opts,
            TokenProvider::bearer("ot").unwrap(),
        )
        .unwrap(),
    );
    let ListingResult::Entries { entries, etag } = oep.list(None).unwrap() else {
        panic!("expected entries");
    };
    assert!(etag.is_none());
    assert_eq!(
        entries
            .iter()
            .map(|e| (e.key.as_str(), e.etag.as_deref()))
            .collect::<Vec<_>>(),
        vec![("a.jpg", Some("\"a1\"")), ("c.jpg", Some("\"ct1\""))]
    );
    let a_key = RelPath::parse("a.jpg").unwrap();
    assert!(oep.open_random_checked(&a_key, Some("a1")).is_ok());
    assert!(oep.open_random_checked(&a_key, Some("\"a1\"")).is_ok());

    let rep = eng
        .transfer_batch(BatchTransferRequest {
            source: oep.clone(),
            destinations: vec![dst],
            entries: None,
            transform: passthrough_tx(CollisionPolicy::Fail),
            mode: TransferMode::Copy,
            resume: false,
        })
        .unwrap();
    assert_eq!((rep.files_succeeded, rep.files_failed), (2, 0), "{rep:?}");
    assert_eq!(std::fs::read(tmp.path().join("a.jpg")).unwrap(), b"hello");
    assert_eq!(std::fs::read(tmp.path().join("c.jpg")).unwrap(), b"world");
    assert_eq!(cdn_calls.load(Ordering::SeqCst), 2);
    assert!(cdn_auths.lock().unwrap().iter().all(Option::is_none));
    let cs = oep.open_stream(&RelPath::parse("c.jpg").unwrap()).unwrap();
    assert_eq!(cs.meta.etag.as_deref(), Some("\"ct1\""));
    assert!(cs.meta.mtime_ns.is_some());

    *od_mode.lock().unwrap() = "202";
    assert!(oep.open_stream(&a_key).err().unwrap().is_retryable());
    for (m, code) in [("204", 204), ("206", 206)] {
        *od_mode.lock().unwrap() = m;
        assert!(
            matches!(oep.open_stream(&a_key).err(), Some(TransferError::Http(c, _)) if c == code)
        );
    }

    assert!(matches!(
        oep.remove(&RelPath::parse("note.one").unwrap()),
        Err(TransferError::NotFound(_))
    ));
    assert!(deleted_paths.lock().unwrap().is_empty());
    oep.remove(&a_key).unwrap();
    assert_eq!(*deleted_paths.lock().unwrap(), vec!["/me/drive/items/id-a"]);

    // Folder remove against MockOneDrive (which wipes subtrees on path DELETE) must return NotFound.
    let od = MockOneDrive::start("od-tok");
    od.state.lock().unwrap().put_file(
        "me",
        "Photos/2026/keep.jpg",
        b"keep".to_vec(),
        Some("\"1\""),
    );
    let mep = od.ep(
        "onedrive://me/Photos",
        &od.cfg(),
        TokenProvider::bearer("od-tok").unwrap(),
    );
    assert!(matches!(
        mep.remove(&RelPath::parse("2026").unwrap()),
        Err(TransferError::NotFound(_))
    ));
    assert!(
        SourceEndpoint::stat(&mep, &RelPath::parse("2026/keep.jpg").unwrap())
            .unwrap()
            .is_some()
    );
}
