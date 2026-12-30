use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mudroom_core::{
    CollisionPolicy, DEFAULT_TEMPLATE, DropboxConfig, EndpointUri, EntryMeta, GDRIVE_CHUNK_ALIGN,
    GDriveConfig, PathTransform, PathTransformConfig, RelPath, TransferError, TransferMethod,
    TransferMode, TransferStatus, TransportConfig, WatchEvent, WatchEventKind,
};
use mudroom_transport::{
    BatchTransferRequest, CancellationToken, CloudOptions, CommitOutcome, DestEndpoint,
    DropboxEndpoint, FileEndpoint, GDriveEndpoint, ListingResult, OAuth2Credentials, SeenStore,
    SourceEndpoint, TokenProvider, TransferRequest, TransportEngine, WatchConfig, Watcher,
    hash_bytes,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
const CANON_ROOT: &str = "0A_ROOT_CANON";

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

fn hdr(k: &str, v: &str) -> Header {
    Header::from_bytes(k.as_bytes(), v.as_bytes()).unwrap()
}

fn req_hdr<'a>(req: &'a Request, name: &'static str) -> Option<&'a str> {
    req.headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.as_str())
}

fn read_body(req: &mut Request) -> Vec<u8> {
    let mut buf = Vec::new();
    req.as_reader().read_to_end(&mut buf).unwrap();
    buf
}

fn json_resp(code: u16, v: &Value) -> Response<std::io::Cursor<Vec<u8>>> {
    Response::from_data(serde_json::to_vec(v).unwrap())
        .with_status_code(StatusCode(code))
        .with_header(hdr("Content-Type", "application/json"))
}

fn parse_range_hdr(s: &str, total: usize) -> Option<(usize, usize)> {
    let (a, b) = s.trim().strip_prefix("bytes=")?.split_once('-')?;
    let start: usize = a.parse().ok()?;
    let end: usize = b.parse().ok()?;
    if start > end || start >= total {
        return None;
    }
    Some((start, end.min(total - 1)))
}

fn parse_url_parts(raw: &str) -> (String, HashMap<String, String>) {
    let u = url::Url::parse(&format!("http://mock{raw}")).unwrap();
    let qp = u
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    (u.path().to_owned(), qp)
}

fn parse_form(body: &[u8]) -> HashMap<String, String> {
    url::form_urlencoded::parse(body)
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

fn spawn_pool<F>(workers: usize, f: F) -> (String, Arc<AtomicBool>, Vec<JoinHandle<()>>)
where
    F: Fn(Request) + Send + Sync + 'static,
{
    let srv = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let addr = format!("http://{}", srv.server_addr());
    let stop = Arc::new(AtomicBool::new(false));
    let f = Arc::new(f);
    let mut hs = Vec::new();
    for _ in 0..workers {
        let (s, st, f) = (Arc::clone(&srv), Arc::clone(&stop), Arc::clone(&f));
        hs.push(thread::spawn(move || {
            while !st.load(Ordering::Relaxed) {
                if let Ok(Some(req)) = s.recv_timeout(Duration::from_millis(15)) {
                    f(req);
                }
            }
        }));
    }
    (addr, stop, hs)
}

fn default_tx(col: CollisionPolicy) -> Arc<PathTransform> {
    Arc::new(
        PathTransform::compile(PathTransformConfig {
            template: DEFAULT_TEMPLATE.into(),
            collision: col,
            ..Default::default()
        })
        .unwrap(),
    )
}

fn write_staged(
    ep: &dyn DestEndpoint,
    key: &str,
    data: &[u8],
    col: CollisionPolicy,
) -> Result<CommitOutcome, TransferError> {
    let rp = RelPath::parse(key).unwrap();
    let mut sink = ep.open_staged(&rp)?;
    sink.write_chunk(data).unwrap();
    sink.finish().unwrap();
    sink.commit(&rp, data.len() as u64, hash_bytes(data), col)
}

// Strict parser for Drive `q=` single-quoted literals (rejects unescaped `'` and `\`).
fn parse_quoted(s: &str) -> Result<(String, &str), String> {
    let rest = s.strip_prefix('\'').ok_or("expected opening quote")?;
    let mut out = String::new();
    let mut it = rest.char_indices();
    while let Some((i, ch)) = it.next() {
        match ch {
            '\\' => match it.next() {
                Some((_, c @ ('\\' | '\''))) => out.push(c),
                _ => return Err("bad backslash escape".into()),
            },
            '\'' => return Ok((out, &rest[i + 1..])),
            c => out.push(c),
        }
    }
    Err("unterminated quote".into())
}

#[derive(Default)]
struct DriveQuery {
    parent: Option<String>,
    name: Option<String>,
    mime_eq: Option<String>,
    mime_ne: Option<String>,
    not_trashed: bool,
}

fn parse_drive_query(mut s: &str) -> Result<DriveQuery, String> {
    let mut q = DriveQuery::default();
    loop {
        s = s.trim_start();
        if s.starts_with('\'') {
            let (val, r) = parse_quoted(s)?;
            s = r.strip_prefix(" in parents").ok_or("expected in parents")?;
            q.parent = Some(val);
        } else if let Some(r) = s.strip_prefix("name = ") {
            let (val, r) = parse_quoted(r)?;
            q.name = Some(val);
            s = r;
        } else if let Some(r) = s.strip_prefix("mimeType = ") {
            let (val, r) = parse_quoted(r)?;
            q.mime_eq = Some(val);
            s = r;
        } else if let Some(r) = s.strip_prefix("mimeType != ") {
            let (val, r) = parse_quoted(r)?;
            q.mime_ne = Some(val);
            s = r;
        } else if let Some(r) = s.strip_prefix("trashed = false") {
            q.not_trashed = true;
            s = r;
        } else {
            return Err(format!("unexpected Drive query token: {s}"));
        }
        s = s.trim_start();
        if s.is_empty() {
            return Ok(q);
        }
        s = s
            .strip_prefix("and ")
            .ok_or_else(|| format!("expected 'and' at {s}"))?;
    }
}

#[derive(Clone)]
struct GdNode {
    id: String,
    name: String,
    mime: String,
    parent: String,
    drive_id: Option<String>,
    data: Vec<u8>,
    md5: String,
    version: u64,
    mtime: String,
    trashed: bool,
    app_props: HashMap<String, String>,
}

impl GdNode {
    fn http_etag(&self) -> String {
        format!("\"{}:v{}\"", self.md5, self.version)
    }
    fn to_json(&self) -> Value {
        let mut v = json!({
            "id": self.id,
            "name": self.name,
            "mimeType": self.mime,
            "parents": [self.parent],
            "trashed": self.trashed,
            "modifiedTime": self.mtime,
            "version": self.version.to_string(),
        });
        if !self.mime.starts_with("application/vnd.google-apps.") {
            v["size"] = json!(self.data.len().to_string());
            v["md5Checksum"] = json!(self.md5);
            let sha: String = Sha256::digest(&self.data)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            v["sha256Checksum"] = json!(sha);
        }
        if !self.app_props.is_empty() {
            v["appProperties"] = json!(self.app_props);
        }
        v
    }
}

struct GdSession {
    existing_id: Option<String>,
    name: String,
    parent: Option<String>,
    app_props: HashMap<String, String>,
    expected_len: usize,
    buf: Vec<u8>,
    puts: usize,
}

#[derive(Default)]
struct GdState {
    next_id: u64,
    page_size: usize,
    drives: Vec<(String, String)>, // (id, name)
    nodes: BTreeMap<String, GdNode>,
    changes: Vec<(String, bool)>, // (file_id, removed)
    sessions: HashMap<String, GdSession>,
    aborted_sessions: Vec<String>,
    seen_auths: Vec<String>,
    files_list_count: usize,
    changes_list_count: usize,
    folder_creates: usize,
    folder_create_delay: Duration,
    media_gets: usize,
    range_gets: usize,
    patch_inits: usize,
    refresh_count: usize,
    refresh_expires_in: u64,
    loop_page_token: bool,
    expire_changes_once: bool,
    head_405: bool,
    drift_after_range: Option<(usize, String, bool)>, // (after_n, file_id, enforce_412)
    fail_put_at: Option<usize>,
    cancel_after_first_put: Option<CancellationToken>,
    partial_ack_first_put: bool,
    omit_range_on_308_once: bool,
    empty_commit_body_once: bool,
    override_session_location: Option<String>,
}

impl GdState {
    fn new() -> Self {
        Self {
            next_id: 1,
            page_size: 2,
            refresh_expires_in: 3600,
            ..Default::default()
        }
    }
    fn alloc_id(&mut self, pfx: &str) -> String {
        let id = format!("{pfx}_{:04}", self.next_id);
        self.next_id += 1;
        id
    }
    fn add_folder(&mut self, parent: &str, name: &str, drive_id: Option<&str>) -> String {
        let id = self.alloc_id("d");
        self.nodes.insert(
            id.clone(),
            GdNode {
                id: id.clone(),
                name: name.into(),
                mime: FOLDER_MIME.into(),
                parent: parent.into(),
                drive_id: drive_id.map(str::to_owned),
                data: Vec::new(),
                md5: String::new(),
                version: 1,
                mtime: "2026-12-29T00:00:00Z".into(),
                trashed: false,
                app_props: HashMap::new(),
            },
        );
        self.changes.push((id.clone(), false));
        id
    }
    fn add_file(
        &mut self,
        parent: &str,
        name: &str,
        data: Vec<u8>,
        drive_id: Option<&str>,
    ) -> String {
        let id = self.alloc_id("f");
        let md5 = hash_bytes(&data).short_hex_8();
        self.nodes.insert(
            id.clone(),
            GdNode {
                id: id.clone(),
                name: name.into(),
                mime: "application/octet-stream".into(),
                parent: parent.into(),
                drive_id: drive_id.map(str::to_owned),
                data,
                md5,
                version: 1,
                mtime: "2026-12-29T01:00:00Z".into(),
                trashed: false,
                app_props: HashMap::new(),
            },
        );
        self.changes.push((id.clone(), false));
        id
    }
    fn update_file(&mut self, id: &str, data: Vec<u8>) {
        let n = self.nodes.get_mut(id).unwrap();
        n.md5 = hash_bytes(&data).short_hex_8();
        n.data = data;
        n.version += 1;
        self.changes.push((id.to_owned(), false));
    }
    fn remove_file(&mut self, id: &str) {
        self.nodes.remove(id);
        self.changes.push((id.to_owned(), true));
    }
}

struct MockGDrive {
    url: String,
    state: Arc<Mutex<GdState>>,
    stop: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
}

fn join_workers(stop: &AtomicBool, handles: &mut Vec<JoinHandle<()>>) {
    stop.store(true, Ordering::Relaxed);
    let mut first_panic = None;
    for h in handles.drain(..) {
        if let Err(p) = h.join()
            && first_panic.is_none()
        {
            first_panic = Some(p);
        }
    }
    if let Some(p) = first_panic
        && !thread::panicking()
    {
        std::panic::resume_unwind(p);
    }
}

impl Drop for MockGDrive {
    fn drop(&mut self) {
        join_workers(&self.stop, &mut self.handles);
    }
}

impl MockGDrive {
    fn start() -> Self {
        let state = Arc::new(Mutex::new(GdState::new()));
        let st = Arc::clone(&state);
        let (url, stop, handles) = spawn_pool(4, move |req| handle_gdrive(req, &st));
        Self {
            url,
            state,
            stop,
            handles,
        }
    }
    fn endpoint(&self, uri: &str, token: &str, chunk: usize) -> GDriveEndpoint {
        self.endpoint_retries(uri, token, chunk, 0)
    }
    fn endpoint_retries(
        &self,
        uri: &str,
        token: &str,
        chunk: usize,
        max_retries: u32,
    ) -> GDriveEndpoint {
        let cfg = GDriveConfig {
            endpoint: Some(self.url.clone()),
            ..Default::default()
        };
        let opts = CloudOptions {
            part_size: chunk,
            max_retries,
            retry_base: Duration::from_millis(5),
            ..Default::default()
        };
        GDriveEndpoint::with_token(
            EndpointUri::parse(uri).unwrap(),
            &cfg,
            opts,
            TokenProvider::bearer(token).unwrap(),
        )
        .unwrap()
    }
}

fn parent_matches(node_parent: &str, q_parent: &str) -> bool {
    node_parent == q_parent
        || (q_parent == "root" && node_parent == CANON_ROOT)
        || (q_parent == CANON_ROOT && node_parent == "root")
}

fn handle_gdrive(mut req: Request, state: &Mutex<GdState>) {
    let (path, qp) = parse_url_parts(req.url());
    let method = req.method().clone();
    if path == "/oauth2/token" && method == Method::Post {
        let form = parse_form(&read_body(&mut req));
        if form.get("grant_type").map(String::as_str) != Some("refresh_token")
            || form.get("client_id").map(String::as_str) != Some("gd-cid")
            || form.get("client_secret").map(String::as_str) != Some("gd-sec")
            || form.get("refresh_token").map(String::as_str) != Some("gd-rtok")
        {
            let _ = req.respond(Response::empty(StatusCode(400)));
            return;
        }
        let mut s = state.lock().unwrap();
        s.refresh_count += 1;
        let tok = format!("gd-access-{}", s.refresh_count);
        let exp = s.refresh_expires_in;
        let _ = req.respond(json_resp(
            200,
            &json!({ "access_token": tok, "expires_in": exp }),
        ));
        return;
    }

    let auth = req_hdr(&req, "Authorization").unwrap_or("").to_owned();
    state.lock().unwrap().seen_auths.push(auth);

    if path == "/drive/v3/drives" && method == Method::Get {
        let q = match parse_drive_query(qp.get("q").map(String::as_str).unwrap_or("")) {
            Ok(q) => q,
            Err(e) => {
                let _ = req.respond(Response::from_string(e).with_status_code(400));
                return;
            }
        };
        let s = state.lock().unwrap();
        let hits: Vec<Value> = s
            .drives
            .iter()
            .filter(|(_, n)| q.name.as_deref() == Some(n.as_str()))
            .map(|(id, n)| json!({ "id": id, "name": n }))
            .collect();
        let _ = req.respond(json_resp(200, &json!({ "drives": hits })));
        return;
    }
    if let Some(id) = path.strip_prefix("/drive/v3/drives/")
        && method == Method::Get
    {
        let s = state.lock().unwrap();
        if let Some((did, name)) = s.drives.iter().find(|(d, _)| d == id) {
            let _ = req.respond(json_resp(200, &json!({ "id": did, "name": name })));
        } else {
            let _ = req.respond(Response::empty(StatusCode(404)));
        }
        return;
    }
    if path == "/drive/v3/changes/startPageToken" && method == Method::Get {
        let s = state.lock().unwrap();
        let tok = (s.changes.len() + 1).to_string();
        let _ = req.respond(json_resp(200, &json!({ "startPageToken": tok })));
        return;
    }
    if path == "/drive/v3/changes" && method == Method::Get {
        let mut s = state.lock().unwrap();
        s.changes_list_count += 1;
        if std::mem::take(&mut s.expire_changes_once) {
            let _ = req.respond(Response::empty(StatusCode(410)));
            return;
        }
        let start = qp
            .get("pageToken")
            .and_then(|t| t.parse::<usize>().ok())
            .unwrap_or(1)
            .saturating_sub(1);
        let end = (start + s.page_size.max(1)).min(s.changes.len());
        let mut items = Vec::new();
        for (fid, removed) in &s.changes[start.min(s.changes.len())..end] {
            if *removed {
                items.push(json!({ "fileId": fid, "removed": true }));
            } else if let Some(n) = s.nodes.get(fid) {
                items.push(json!({ "fileId": fid, "removed": false, "file": n.to_json() }));
            } else {
                items.push(json!({ "fileId": fid, "removed": true }));
            }
        }
        let mut body = json!({ "changes": items });
        if end < s.changes.len() {
            body["nextPageToken"] = json!((end + 1).to_string());
        } else {
            body["newStartPageToken"] = json!((s.changes.len() + 1).to_string());
        }
        let _ = req.respond(json_resp(200, &body));
        return;
    }
    if path == "/drive/v3/files" && method == Method::Get {
        let q = match parse_drive_query(qp.get("q").map(String::as_str).unwrap_or("")) {
            Ok(q) => q,
            Err(e) => {
                let _ = req.respond(Response::from_string(e).with_status_code(400));
                return;
            }
        };
        let drive_filter = qp.get("driveId").map(String::as_str);
        let mut s = state.lock().unwrap();
        s.files_list_count += 1;
        if s.loop_page_token {
            let _ = req.respond(json_resp(
                200,
                &json!({ "files": [], "nextPageToken": "stuck" }),
            ));
            return;
        }
        let mut hits: Vec<Value> = s
            .nodes
            .values()
            .filter(|n| {
                n.drive_id.as_deref() == drive_filter
                    && q.parent
                        .as_deref()
                        .is_none_or(|p| parent_matches(&n.parent, p))
                    && q.name.as_deref().is_none_or(|nm| n.name == nm)
                    && q.mime_eq.as_deref().is_none_or(|m| n.mime == m)
                    && q.mime_ne.as_deref().is_none_or(|m| n.mime != m)
                    && (!q.not_trashed || !n.trashed)
            })
            .map(GdNode::to_json)
            .collect();
        // Reverse so client must sort deterministically by id.
        hits.reverse();
        let off = qp
            .get("pageToken")
            .and_then(|t| t.parse::<usize>().ok())
            .unwrap_or(0);
        let end = (off + s.page_size.max(1)).min(hits.len());
        let mut body = json!({ "files": &hits[off.min(hits.len())..end] });
        if end < hits.len() {
            body["nextPageToken"] = json!(end.to_string());
        }
        let _ = req.respond(json_resp(200, &body));
        return;
    }
    if path == "/drive/v3/files" && method == Method::Post {
        let v: Value = serde_json::from_slice(&read_body(&mut req)).unwrap();
        let delay = state.lock().unwrap().folder_create_delay;
        if !delay.is_zero() {
            thread::sleep(delay);
        }
        let mut s = state.lock().unwrap();
        let name = v["name"].as_str().unwrap();
        let parent = v["parents"][0].as_str().unwrap();
        let drive_id = s
            .nodes
            .get(parent)
            .and_then(|n| n.drive_id.clone())
            .or_else(|| {
                s.drives
                    .iter()
                    .find(|(d, _)| d == parent)
                    .map(|(d, _)| d.clone())
            });
        let id = s.add_folder(parent, name, drive_id.as_deref());
        s.folder_creates += 1;
        let _ = req.respond(json_resp(200, &json!({ "id": id })));
        return;
    }
    if path == "/drive/v3/files/root" && method == Method::Get {
        let _ = req.respond(json_resp(200, &json!({ "id": CANON_ROOT })));
        return;
    }
    if let Some(id) = path.strip_prefix("/drive/v3/files/") {
        if method == Method::Delete {
            let mut s = state.lock().unwrap();
            if s.nodes.contains_key(id) {
                s.remove_file(id);
                let _ = req.respond(Response::empty(StatusCode(204)));
            } else {
                let _ = req.respond(Response::empty(StatusCode(404)));
            }
            return;
        }
        if method == Method::Head {
            let s = state.lock().unwrap();
            if s.head_405 {
                let _ = req.respond(Response::empty(StatusCode(405)));
                return;
            }
            let Some(n) = s.nodes.get(id) else {
                let _ = req.respond(Response::empty(StatusCode(404)));
                return;
            };
            let _ = req.respond(
                Response::empty(StatusCode(200))
                    .with_header(hdr("Content-Length", &n.data.len().to_string()))
                    .with_header(hdr("ETag", &n.http_etag()))
                    .with_header(hdr("Accept-Ranges", "bytes")),
            );
            return;
        }
        if method == Method::Get && qp.get("alt").map(String::as_str) == Some("media") {
            let range = req_hdr(&req, "Range").map(str::to_owned);
            let if_match = req_hdr(&req, "If-Match").map(str::to_owned);
            let mut s = state.lock().unwrap();
            s.media_gets += 1;
            let mut enforce_412 = true;
            if range.is_some() {
                s.range_gets += 1;
                if let Some((after, ref fid, e412)) = s.drift_after_range.clone() {
                    enforce_412 = e412;
                    if s.range_gets > after && fid == id {
                        let len = s.nodes.get(id).map_or(0, |n| n.data.len());
                        s.update_file(id, payload(len, 999_999));
                        s.drift_after_range = Some((usize::MAX, fid.clone(), e412));
                    }
                }
            }
            let Some(n) = s.nodes.get(id).cloned() else {
                let _ = req.respond(Response::empty(StatusCode(404)));
                return;
            };
            drop(s);
            let et = n.http_etag();
            if enforce_412 && if_match.as_deref().is_some_and(|im| im != et) {
                let _ = req.respond(Response::empty(StatusCode(412)));
                return;
            }
            if let Some(r) = range {
                let Some((a, b)) = parse_range_hdr(&r, n.data.len()) else {
                    let _ =
                        req.respond(Response::empty(StatusCode(416)).with_header(hdr(
                            "Content-Range",
                            &format!("bytes */{}", n.data.len()),
                        )));
                    return;
                };
                let cr = format!("bytes {a}-{b}/{}", n.data.len());
                let _ = req.respond(
                    Response::from_data(n.data[a..=b].to_vec())
                        .with_status_code(StatusCode(206))
                        .with_header(hdr("Content-Range", &cr))
                        .with_header(hdr("ETag", &et)),
                );
            } else {
                let _ = req.respond(Response::from_data(n.data).with_header(hdr("ETag", &et)));
            }
            return;
        }
    }
    if path.starts_with("/upload/drive/v3/files")
        && (method == Method::Post || method == Method::Patch)
    {
        let existing_id = path
            .strip_prefix("/upload/drive/v3/files/")
            .map(str::to_owned);
        let exp_len: usize = req_hdr(&req, "X-Upload-Content-Length")
            .unwrap()
            .parse()
            .unwrap();
        let v: Value = serde_json::from_slice(&read_body(&mut req)).unwrap();
        let mut s = state.lock().unwrap();
        if method == Method::Patch {
            s.patch_inits += 1;
        }
        let app_props = v
            .get("appProperties")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                    .collect()
            })
            .unwrap_or_default();
        let sid = s.alloc_id("sess");
        let loc = s
            .override_session_location
            .take()
            .unwrap_or_else(|| format!("/upload/session/{sid}?upload_id=secret"));
        s.sessions.insert(
            sid,
            GdSession {
                existing_id,
                name: v["name"].as_str().unwrap().to_owned(),
                parent: v["parents"][0].as_str().map(str::to_owned),
                app_props,
                expected_len: exp_len,
                buf: Vec::new(),
                puts: 0,
            },
        );
        let _ = req.respond(Response::empty(StatusCode(200)).with_header(hdr("Location", &loc)));
        return;
    }
    if let Some(sid) = path.strip_prefix("/upload/session/") {
        if method == Method::Delete {
            let mut s = state.lock().unwrap();
            s.sessions.remove(sid);
            s.aborted_sessions.push(sid.to_owned());
            let _ = req.respond(Response::empty(StatusCode(499)));
            return;
        }
        if method == Method::Put {
            let cr = req_hdr(&req, "Content-Range").unwrap_or("").to_owned();
            let body = read_body(&mut req);
            let mut s = state.lock().unwrap();
            let fail_at = s.fail_put_at;
            let partial = s.partial_ack_first_put;
            let omit_308_range = s.omit_range_on_308_once;
            let cancel_tok = s.cancel_after_first_put.take();
            let Some(sess) = s.sessions.get_mut(sid) else {
                let _ = req.respond(Response::empty(StatusCode(404)));
                return;
            };
            sess.puts += 1;
            if fail_at == Some(sess.puts) {
                let _ = req.respond(Response::empty(StatusCode(500)));
                return;
            }
            let done = if sess.expected_len == 0 {
                assert_eq!(cr, "bytes */0");
                assert!(body.is_empty());
                true
            } else {
                let (span, tot) = cr.strip_prefix("bytes ").unwrap().split_once('/').unwrap();
                let (a, b) = span.split_once('-').unwrap();
                let (a, b, tot): (usize, usize, usize) =
                    (a.parse().unwrap(), b.parse().unwrap(), tot.parse().unwrap());
                assert_eq!(tot, sess.expected_len);
                assert_eq!(a, sess.buf.len());
                assert_eq!(b - a + 1, body.len());
                if omit_308_range && b + 1 < tot {
                    s.omit_range_on_308_once = false;
                    let _ = req.respond(Response::empty(StatusCode(308)));
                    return;
                }
                if partial && sess.puts == 1 && b + 1 < tot {
                    let half = body.len() / 2;
                    sess.buf.extend_from_slice(&body[..half]);
                    let ack = sess.buf.len() - 1;
                    s.partial_ack_first_put = false;
                    let _ = req.respond(
                        Response::empty(StatusCode(308))
                            .with_header(hdr("Range", &format!("bytes=0-{ack}"))),
                    );
                    return;
                }
                sess.buf.extend_from_slice(&body);
                if sess.buf.len() < tot {
                    if let Some(ct) = cancel_tok {
                        ct.cancel();
                    }
                    let ack = sess.buf.len() - 1;
                    let _ = req.respond(
                        Response::empty(StatusCode(308))
                            .with_header(hdr("Range", &format!("bytes=0-{ack}"))),
                    );
                    return;
                }
                true
            };
            assert!(done);
            if std::mem::take(&mut s.empty_commit_body_once) {
                let _ = req.respond(Response::from_string("   ").with_status_code(200));
                return;
            }
            let sess = s.sessions.remove(sid).unwrap();
            let id = if let Some(ex) = sess.existing_id {
                s.update_file(&ex, sess.buf);
                s.nodes.get_mut(&ex).unwrap().app_props = sess.app_props;
                ex
            } else {
                let parent = sess.parent.unwrap();
                let drive_id = s.nodes.get(&parent).and_then(|n| n.drive_id.clone());
                let id = s.add_file(&parent, &sess.name, sess.buf, drive_id.as_deref());
                s.nodes.get_mut(&id).unwrap().app_props = sess.app_props;
                id
            };
            let node = s.nodes[&id].to_json();
            let _ = req.respond(json_resp(200, &node));
            return;
        }
    }
    let _ = req.respond(Response::empty(StatusCode(404)));
}

// ---------------- Mock Dropbox API v2 ----------------

#[derive(Clone)]
struct DbFile {
    path_display: String,
    path_lower: String,
    data: Vec<u8>,
    rev: String,
    mtime: String,
}

impl DbFile {
    fn to_json(&self) -> Value {
        json!({
            ".tag": "file",
            "name": self.path_display.rsplit('/').next().unwrap_or(""),
            "path_display": self.path_display,
            "path_lower": self.path_lower,
            "rev": self.rev,
            "size": self.data.len(),
            "server_modified": self.mtime,
        })
    }
}

struct DbSession {
    buf: Vec<u8>,
    closed: bool,
    appends: usize,
}

#[derive(Clone)]
enum DbCursor {
    Page {
        prefix_lower: String,
        items: Vec<Value>,
        offset: usize,
        event_idx: usize,
    },
    Tail {
        prefix_lower: String,
        event_idx: usize,
    },
}

#[derive(Default)]
struct DbState {
    next_seq: u64,
    page_size: usize,
    folders: HashSet<String>, // lowercase, "" for root
    files: BTreeMap<String, DbFile>,
    events: Vec<(String, Value)>, // (path_lower, entry_json)
    cursors: HashMap<String, DbCursor>,
    sessions: HashMap<String, DbSession>,
    closed_sessions: Vec<String>,
    seen_auths: Vec<String>,
    longpoll_auths: Vec<Option<String>>,
    list_paths: Vec<String>,
    list_folder_count: usize,
    continue_count: usize,
    upload_small_count: usize,
    session_start_count: usize,
    session_finish_count: usize,
    range_gets: usize,
    refresh_count: usize,
    refresh_expires_in: u64,
    loop_cursor: bool,
    reset_once: bool,
    fail_append_at: Option<usize>,
    force_upload_conflict_once: bool,
    drift_after_range: Option<(usize, String)>,
    omit_rev_on_range: bool,
    delete_parent_revs: Vec<(String, Option<String>)>,
    mutate_before_delete_once: Option<String>,
}

impl DbState {
    fn new() -> Self {
        let mut folders = HashSet::new();
        folders.insert(String::new());
        Self {
            next_seq: 1,
            page_size: 2,
            folders,
            refresh_expires_in: 3600,
            ..Default::default()
        }
    }
    fn next_id(&mut self, pfx: &str) -> String {
        let s = format!("{pfx}{:06}", self.next_seq);
        self.next_seq += 1;
        s
    }
    fn put_file(&mut self, path_display: &str, data: Vec<u8>) -> DbFile {
        let low = path_display.to_lowercase();
        let mut acc = String::new();
        let segs: Vec<&str> = low.split('/').filter(|s| !s.is_empty()).collect();
        for seg in &segs[..segs.len().saturating_sub(1)] {
            acc.push('/');
            acc.push_str(seg);
            self.folders.insert(acc.clone());
        }
        let rev = self.next_id("01rev");
        let f = DbFile {
            path_display: path_display.to_owned(),
            path_lower: low.clone(),
            data,
            rev,
            mtime: "2026-12-29T02:00:00Z".into(),
        };
        self.events.push((low.clone(), f.to_json()));
        self.files.insert(low, f.clone());
        f
    }
    fn delete_path(&mut self, path_display: &str) -> bool {
        let low = path_display.to_lowercase();
        let pfx = format!("{low}/");
        let had_file = self.files.remove(&low).is_some();
        let before = self.files.len();
        self.files.retain(|k, _| !k.starts_with(&pfx));
        let had_dir = self.folders.remove(&low);
        self.folders.retain(|k| !k.starts_with(&pfx));
        if had_file || had_dir || self.files.len() != before {
            self.events.push((
                low.clone(),
                json!({ ".tag": "deleted", "path_display": path_display, "path_lower": low }),
            ));
            true
        } else {
            false
        }
    }
    fn under(path_lower: &str, prefix_lower: &str) -> bool {
        prefix_lower.is_empty()
            || path_lower == prefix_lower
            || path_lower
                .strip_prefix(prefix_lower)
                .is_some_and(|r| r.starts_with('/'))
    }
    fn emit_page(
        &mut self,
        prefix_lower: String,
        items: Vec<Value>,
        offset: usize,
        event_idx: usize,
    ) -> Value {
        let end = (offset + self.page_size.max(1)).min(items.len());
        let slice = items[offset..end].to_vec();
        let has_more = end < items.len();
        let cid = self.next_id("cur_");
        let next = if has_more {
            DbCursor::Page {
                prefix_lower,
                items,
                offset: end,
                event_idx,
            }
        } else {
            DbCursor::Tail {
                prefix_lower,
                event_idx,
            }
        };
        self.cursors.insert(cid.clone(), next);
        json!({ "entries": slice, "cursor": cid, "has_more": has_more })
    }
}

struct MockDropbox {
    url: String,
    state: Arc<Mutex<DbState>>,
    stop: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
}

impl Drop for MockDropbox {
    fn drop(&mut self) {
        join_workers(&self.stop, &mut self.handles);
    }
}

impl MockDropbox {
    fn start() -> Self {
        let state = Arc::new(Mutex::new(DbState::new()));
        let st = Arc::clone(&state);
        let (url, stop, handles) = spawn_pool(4, move |req| handle_dropbox(req, &st));
        Self {
            url,
            state,
            stop,
            handles,
        }
    }
    fn endpoint(&self, uri: &str, token: &str, chunk: usize) -> DropboxEndpoint {
        let cfg = DropboxConfig {
            endpoint: Some(self.url.clone()),
            ..Default::default()
        };
        let opts = CloudOptions {
            part_size: chunk,
            max_retries: 0,
            retry_base: Duration::from_millis(5),
            ..Default::default()
        };
        DropboxEndpoint::with_token(
            EndpointUri::parse(uri).unwrap(),
            &cfg,
            opts,
            TokenProvider::bearer(token).unwrap(),
        )
        .unwrap()
    }
}

fn db_not_found(field: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    json_resp(
        409,
        &json!({
            "error_summary": format!("{field}/not_found/."),
            "error": { ".tag": field, field: { ".tag": "not_found" } }
        }),
    )
}

fn db_conflict() -> Response<std::io::Cursor<Vec<u8>>> {
    json_resp(
        409,
        &json!({
            "error_summary": "path/conflict/file/.",
            "error": { ".tag": "path", "path": { ".tag": "conflict", "conflict": { ".tag": "file" } } }
        }),
    )
}

fn read_api_arg(req: &Request) -> Value {
    let raw = req_hdr(req, "Dropbox-API-Arg").expect("missing Dropbox-API-Arg");
    assert!(
        raw.bytes().all(|b| (0x20..0x7f).contains(&b)),
        "non-ASCII Dropbox-API-Arg: {raw}"
    );
    serde_json::from_str(raw).unwrap()
}

fn handle_dropbox(mut req: Request, state: &Mutex<DbState>) {
    let path = req.url().to_owned();
    if path == "/oauth2/token" && *req.method() == Method::Post {
        let form = parse_form(&read_body(&mut req));
        if form.get("grant_type").map(String::as_str) != Some("refresh_token")
            || form.get("client_id").map(String::as_str) != Some("db-cid")
            || form.get("client_secret").map(String::as_str) != Some("db-sec")
            || form.get("refresh_token").map(String::as_str) != Some("db-rtok")
        {
            let _ = req.respond(Response::empty(StatusCode(400)));
            return;
        }
        let mut s = state.lock().unwrap();
        s.refresh_count += 1;
        let tok = format!("db-access-{}", s.refresh_count);
        let exp = s.refresh_expires_in;
        let _ = req.respond(json_resp(
            200,
            &json!({ "access_token": tok, "expires_in": exp }),
        ));
        return;
    }
    if path == "/2/files/list_folder/longpoll" {
        let auth = req_hdr(&req, "Authorization").map(str::to_owned);
        let v: Value = serde_json::from_slice(&read_body(&mut req)).unwrap();
        let cid = v["cursor"].as_str().unwrap();
        let mut s = state.lock().unwrap();
        s.longpoll_auths.push(auth);
        let changes = match s.cursors.get(cid) {
            Some(DbCursor::Tail {
                prefix_lower,
                event_idx,
            }) => s.events[*event_idx..]
                .iter()
                .any(|(p, _)| DbState::under(p, prefix_lower)),
            _ => true,
        };
        let _ = req.respond(json_resp(200, &json!({ "changes": changes })));
        return;
    }

    let auth = req_hdr(&req, "Authorization").unwrap_or("").to_owned();
    state.lock().unwrap().seen_auths.push(auth);

    match path.as_str() {
        "/2/files/list_folder" => {
            let v: Value = serde_json::from_slice(&read_body(&mut req)).unwrap();
            let p = v["path"].as_str().unwrap().to_owned();
            let low = p.to_lowercase();
            let mut s = state.lock().unwrap();
            s.list_folder_count += 1;
            s.list_paths.push(p);
            if s.loop_cursor {
                let _ = req.respond(json_resp(
                    200,
                    &json!({ "entries": [], "cursor": "loop", "has_more": true }),
                ));
                return;
            }
            if !s.folders.contains(&low) {
                let _ = req.respond(db_not_found("path"));
                return;
            }
            let items: Vec<Value> = s
                .files
                .values()
                .filter(|f| DbState::under(&f.path_lower, &low))
                .map(DbFile::to_json)
                .collect();
            let ev = s.events.len();
            let body = s.emit_page(low, items, 0, ev);
            let _ = req.respond(json_resp(200, &body));
        }
        "/2/files/list_folder/continue" => {
            let v: Value = serde_json::from_slice(&read_body(&mut req)).unwrap();
            let cid = v["cursor"].as_str().unwrap().to_owned();
            let mut s = state.lock().unwrap();
            s.continue_count += 1;
            if s.loop_cursor {
                let _ = req.respond(json_resp(
                    200,
                    &json!({ "entries": [], "cursor": "loop", "has_more": true }),
                ));
                return;
            }
            if std::mem::take(&mut s.reset_once) {
                let _ = req.respond(json_resp(
                    409,
                    &json!({ "error_summary": "reset/.", "error": { ".tag": "reset" } }),
                ));
                return;
            }
            let Some(cur) = s.cursors.get(&cid).cloned() else {
                let _ = req.respond(json_resp(
                    409,
                    &json!({ "error_summary": "reset/.", "error": { ".tag": "reset" } }),
                ));
                return;
            };
            let body = match cur {
                DbCursor::Page {
                    prefix_lower,
                    items,
                    offset,
                    event_idx,
                } => s.emit_page(prefix_lower, items, offset, event_idx),
                DbCursor::Tail {
                    prefix_lower,
                    event_idx,
                } => {
                    let delta: Vec<Value> = s.events[event_idx..]
                        .iter()
                        .filter(|(p, _)| DbState::under(p, &prefix_lower))
                        .map(|(_, e)| e.clone())
                        .collect();
                    if delta.is_empty() {
                        json!({ "entries": [], "cursor": cid, "has_more": false })
                    } else {
                        let ev = s.events.len();
                        s.emit_page(prefix_lower, delta, 0, ev)
                    }
                }
            };
            let _ = req.respond(json_resp(200, &body));
        }
        "/2/files/get_metadata" => {
            let v: Value = serde_json::from_slice(&read_body(&mut req)).unwrap();
            let low = v["path"].as_str().unwrap().to_lowercase();
            let s = state.lock().unwrap();
            if let Some(f) = s.files.get(&low) {
                let _ = req.respond(json_resp(200, &f.to_json()));
            } else if s.folders.contains(&low) {
                let _ = req.respond(json_resp(
                    200,
                    &json!({ ".tag": "folder", "path_lower": low }),
                ));
            } else {
                let _ = req.respond(db_not_found("path"));
            }
        }
        "/2/files/download" => {
            assert_eq!(*req.method(), Method::Get);
            let arg = read_api_arg(&req);
            let low = arg["path"].as_str().unwrap().to_lowercase();
            let range = req_hdr(&req, "Range").map(str::to_owned);
            let mut s = state.lock().unwrap();
            if range.is_some() {
                s.range_gets += 1;
                if let Some((after, ref target)) = s.drift_after_range.clone()
                    && s.range_gets > after
                    && target.to_lowercase() == low
                {
                    let (disp, len) = {
                        let f = &s.files[&low];
                        (f.path_display.clone(), f.data.len())
                    };
                    s.put_file(&disp, payload(len, 777_777));
                    s.drift_after_range = None;
                }
            }
            let omit_rev = s.omit_rev_on_range;
            let Some(f) = s.files.get(&low).cloned() else {
                let _ = req.respond(db_not_found("path"));
                return;
            };
            drop(s);
            let mut meta = f.to_json();
            if range.is_some() && omit_rev {
                meta.as_object_mut().unwrap().remove("rev");
            }
            let meta_hdr = mudroom_transport::cloud::dropbox::encode_header_json(&meta).unwrap();
            if let Some(r) = range {
                let (a, b) = parse_range_hdr(&r, f.data.len()).unwrap();
                let cr = format!("bytes {a}-{b}/{}", f.data.len());
                let _ = req.respond(
                    Response::from_data(f.data[a..=b].to_vec())
                        .with_status_code(StatusCode(206))
                        .with_header(hdr("Content-Range", &cr))
                        .with_header(hdr("Dropbox-API-Result", &meta_hdr)),
                );
            } else {
                let _ = req.respond(
                    Response::from_data(f.data).with_header(hdr("Dropbox-API-Result", &meta_hdr)),
                );
            }
        }
        "/2/files/upload" => {
            let arg = read_api_arg(&req);
            let body = read_body(&mut req);
            let mut s = state.lock().unwrap();
            s.upload_small_count += 1;
            let disp = arg["path"].as_str().unwrap();
            let mode = arg["mode"].as_str().unwrap();
            let low = disp.to_lowercase();
            if std::mem::take(&mut s.force_upload_conflict_once)
                || s.folders.contains(&low)
                || (mode == "add" && s.files.contains_key(&low))
            {
                let _ = req.respond(db_conflict());
                return;
            }
            let f = s.put_file(disp, body);
            let _ = req.respond(json_resp(200, &f.to_json()));
        }
        "/2/files/upload_session/start" => {
            let _arg = read_api_arg(&req);
            let body = read_body(&mut req);
            let mut s = state.lock().unwrap();
            s.session_start_count += 1;
            let sid = s.next_id("dbs_");
            s.sessions.insert(
                sid.clone(),
                DbSession {
                    buf: body,
                    closed: false,
                    appends: 0,
                },
            );
            let _ = req.respond(json_resp(200, &json!({ "session_id": sid })));
        }
        "/2/files/upload_session/append_v2" => {
            let arg = read_api_arg(&req);
            let body = read_body(&mut req);
            let sid = arg["cursor"]["session_id"].as_str().unwrap().to_owned();
            let off = arg["cursor"]["offset"].as_u64().unwrap() as usize;
            let close = arg["close"].as_bool().unwrap_or(false);
            let mut s = state.lock().unwrap();
            let fail_at = s.fail_append_at;
            let Some(sess) = s.sessions.get_mut(&sid) else {
                let _ = req.respond(json_resp(
                    409,
                    &json!({ "error_summary": "not_found/.", "error": { ".tag": "not_found" } }),
                ));
                return;
            };
            assert!(!sess.closed);
            assert_eq!(off, sess.buf.len());
            if close && body.is_empty() {
                sess.closed = true;
                s.closed_sessions.push(sid);
                let _ = req.respond(Response::from_string("null"));
                return;
            }
            sess.appends += 1;
            if fail_at == Some(sess.appends) {
                let _ = req.respond(Response::empty(StatusCode(500)));
                return;
            }
            sess.buf.extend_from_slice(&body);
            let _ = req.respond(Response::from_string("null"));
        }
        "/2/files/upload_session/finish" => {
            let arg = read_api_arg(&req);
            let body = read_body(&mut req);
            let sid = arg["cursor"]["session_id"].as_str().unwrap();
            let off = arg["cursor"]["offset"].as_u64().unwrap() as usize;
            let disp = arg["commit"]["path"].as_str().unwrap();
            let mode = arg["commit"]["mode"].as_str().unwrap();
            let mut s = state.lock().unwrap();
            s.session_finish_count += 1;
            let mut sess = s.sessions.remove(sid).unwrap();
            assert_eq!(off, sess.buf.len());
            let low = disp.to_lowercase();
            if s.folders.contains(&low) || (mode == "add" && s.files.contains_key(&low)) {
                let _ = req.respond(db_conflict());
                return;
            }
            sess.buf.extend_from_slice(&body);
            let f = s.put_file(disp, sess.buf);
            let _ = req.respond(json_resp(200, &f.to_json()));
        }
        "/2/files/delete_v2" => {
            let v: Value = serde_json::from_slice(&read_body(&mut req)).unwrap();
            let disp = v["path"].as_str().unwrap();
            let parent_rev = v
                .get("parent_rev")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let mut s = state.lock().unwrap();
            s.delete_parent_revs
                .push((disp.to_lowercase(), parent_rev.clone()));
            if let Some(target) = s.mutate_before_delete_once.take() {
                s.put_file(&target, b"concurrent-edit".to_vec());
            }
            if let Some(want) = parent_rev.as_deref() {
                let low = disp.to_lowercase();
                let matches_rev = s.files.get(&low).is_some_and(|f| f.rev == want);
                if !matches_rev && (s.files.contains_key(&low) || s.folders.contains(&low)) {
                    let _ = req.respond(json_resp(
                        409,
                        &json!({
                            "error_summary": "path_write/conflict/file/.",
                            "error": { ".tag": "path_write", "path_write": { ".tag": "conflict" } }
                        }),
                    ));
                    return;
                }
            }
            if s.delete_path(disp) {
                let _ = req.respond(json_resp(
                    200,
                    &json!({ "metadata": { "path_display": disp } }),
                ));
            } else {
                let _ = req.respond(db_not_found("path_lookup"));
            }
        }
        _ => {
            let _ = req.respond(Response::empty(StatusCode(404)));
        }
    }
}

fn recv_events(
    rx: &crossbeam_channel::Receiver<WatchEvent>,
    n: usize,
) -> Vec<(WatchEventKind, String, EntryMeta)> {
    let mut out = Vec::new();
    for _ in 0..n {
        let ev = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("timed out waiting for watch event");
        out.push((ev.kind, ev.entry.key.clone(), ev.entry));
    }
    out
}

fn wait_until(mut pred: impl FnMut() -> bool, msg: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !pred() {
        assert!(Instant::now() < deadline, "timed out: {msg}");
        thread::sleep(Duration::from_millis(15));
    }
}

// ---------------- Tests ----------------

#[test]
fn gdrive_paths_escaping_pagination_missing_and_shared_drive() {
    let mock = MockGDrive::start();
    let (dup_first_data, sd_id) = {
        let mut s = mock.state.lock().unwrap();
        let photos = s.add_folder("root", "Bob's Photos", None);
        let sub = s.add_folder(&photos, "2026's", None);
        for i in 0..5 {
            s.add_file(&photos, &format!("img_{i}.jpg"), payload(32, i + 1), None);
        }
        s.add_file(&sub, "it's.dng", b"quoted".to_vec(), None);
        // Duplicate file name: first by ID wins deterministically.
        s.add_file(&photos, "dup.jpg", b"first".to_vec(), None);
        s.add_file(&photos, "dup.jpg", b"second".to_vec(), None);
        // Skipped: Google Doc, trashed file, staging file.
        let doc_id = s.add_file(&photos, "notes", Vec::new(), None);
        s.nodes.get_mut(&doc_id).unwrap().mime = "application/vnd.google-apps.document".into();
        let tr_id = s.add_file(&photos, "gone.jpg", b"x".to_vec(), None);
        s.nodes.get_mut(&tr_id).unwrap().trashed = true;
        s.add_file(&photos, ".mudroom-part-1", b"tmp".to_vec(), None);

        // Shared Drive with quote AND backslash in its name.
        let sd = "0AShared_99".to_owned();
        s.drives.push((sd.clone(), r"Team's\Drive".into()));
        s.add_file(&sd, "shared.raw", b"sd-bytes".to_vec(), Some(&sd));
        (b"first".to_vec(), sd)
    };

    let ep = mock.endpoint(
        "gdrive://my-drive/Bob's%20Photos",
        "gd-tok",
        GDRIVE_CHUNK_ALIGN,
    );
    let ListingResult::Entries { entries, etag } = ep.list(None).unwrap() else {
        panic!("expected entries");
    };
    assert!(etag.is_some());
    let keys: Vec<&str> = entries.iter().map(|e| e.key.as_str()).collect();
    assert_eq!(
        keys,
        vec![
            "2026's/it's.dng",
            "dup.jpg",
            "img_0.jpg",
            "img_1.jpg",
            "img_2.jpg",
            "img_3.jpg",
            "img_4.jpg",
        ]
    );
    assert!(entries[0].mtime_ns.is_some());
    assert!(entries[0].etag.as_deref().unwrap().ends_with(":v1"));

    // Duplicate selection matches stat & open_stream.
    let mut st = ep.open_stream(&RelPath::parse("dup.jpg").unwrap()).unwrap();
    let mut buf = Vec::new();
    st.reader.read_to_end(&mut buf).unwrap();
    assert_eq!(buf, dup_first_data);

    // Escaped nested file stat & remove.
    let qk = RelPath::parse("2026's/it's.dng").unwrap();
    assert_eq!(
        SourceEndpoint::stat(&ep, &qk).unwrap().unwrap().size_bytes,
        Some(6)
    );
    ep.remove(&qk).unwrap();
    assert!(SourceEndpoint::stat(&ep, &qk).unwrap().is_none());
    assert!(matches!(ep.remove(&qk), Err(TransferError::NotFound(_))));

    // Missing folder -> empty list, None stat.
    let missing = mock.endpoint(
        "gdrive://my-drive/Does/Not/Exist",
        "gd-tok",
        GDRIVE_CHUNK_ALIGN,
    );
    let ListingResult::Entries { entries, .. } = missing.list(None).unwrap() else {
        panic!("expected empty entries");
    };
    assert!(entries.is_empty());
    assert!(
        SourceEndpoint::stat(&missing, &RelPath::parse("a.jpg").unwrap())
            .unwrap()
            .is_none()
    );

    // Shared Drive by ID and by escaped name (`Team's\Drive`).
    for uri in [
        format!("gdrive://{sd_id}"),
        "gdrive://Team's%5CDrive".to_owned(),
    ] {
        let sdep = mock.endpoint(&uri, "gd-tok", GDRIVE_CHUNK_ALIGN);
        let ListingResult::Entries { entries, .. } = sdep.list(None).unwrap() else {
            panic!("expected entries");
        };
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].key, "shared.raw");
    }

    // Drive filename containing '/' is rejected fail-closed as PathTraversal.
    {
        let mut s = mock.state.lock().unwrap();
        let bad_dir = s.add_folder("root", "Unsafe", None);
        s.add_file(&bad_dir, "sub/evil.jpg", b"x".to_vec(), None);
    }
    let unsafe_ep = mock.endpoint("gdrive://my-drive/Unsafe", "gd-tok", GDRIVE_CHUNK_ALIGN);
    assert!(matches!(
        unsafe_ep.list(None),
        Err(TransferError::PathTraversal(_))
    ));

    // Unaligned part_size rejected at construction.
    assert!(matches!(
        GDriveEndpoint::with_token(
            EndpointUri::parse("gdrive://my-drive").unwrap(),
            &GDriveConfig::default(),
            CloudOptions {
                part_size: 1000,
                ..Default::default()
            },
            TokenProvider::bearer("gd-tok").unwrap(),
        ),
        Err(TransferError::InvalidConfig(_))
    ));

    // Repeated pageToken fails instead of looping forever.
    mock.state.lock().unwrap().loop_page_token = true;
    assert!(ep.list(None).is_err());
}

#[test]
fn gdrive_concurrent_folder_creation_is_idempotent() {
    let mock = MockGDrive::start();
    mock.state.lock().unwrap().folder_create_delay = Duration::from_millis(15);
    let ep = Arc::new(mock.endpoint("gdrive://my-drive/Ingest", "gd-tok", GDRIVE_CHUNK_ALIGN));

    thread::scope(|sc| {
        for i in 0..8 {
            let ep = Arc::clone(&ep);
            sc.spawn(move || {
                let key = format!("a/b's/c/file_{i}.bin");
                let out = write_staged(&*ep, &key, &payload(64, i + 10), CollisionPolicy::Fail);
                assert!(out.is_ok(), "{out:?}");
            });
        }
    });

    let s = mock.state.lock().unwrap();
    // Exactly 4 folders: Ingest, a, b's, c.
    assert_eq!(s.folder_creates, 4);
    let folder_names: Vec<&str> = s
        .nodes
        .values()
        .filter(|n| n.mime == FOLDER_MIME)
        .map(|n| n.name.as_str())
        .collect();
    assert_eq!(folder_names, vec!["Ingest", "a", "b's", "c"]);
}

#[test]
fn gdrive_resumable_upload_chunked_empty_abort_and_collisions() {
    let mock = MockGDrive::start();
    let ep = mock.endpoint("gdrive://my-drive/Out", "gd-tok", GDRIVE_CHUNK_ALIGN);

    // 600 KiB with 256 KiB chunks + partial 308 ack on first PUT.
    let big = payload(600 * 1024, 42);
    mock.state.lock().unwrap().partial_ack_first_put = true;
    let out = write_staged(&ep, "big.dng", &big, CollisionPolicy::Fail).unwrap();
    assert_eq!(
        out,
        CommitOutcome::Committed(RelPath::parse("big.dng").unwrap(), big.len() as u64)
    );
    let mut got = Vec::new();
    ep.open_stream(&RelPath::parse("big.dng").unwrap())
        .unwrap()
        .reader
        .read_to_end(&mut got)
        .unwrap();
    assert_eq!(got, big);

    // 0-byte file (`Content-Range: bytes */0`).
    write_staged(&ep, "empty.bin", b"", CollisionPolicy::Fail).unwrap();
    assert_eq!(
        SourceEndpoint::stat(&ep, &RelPath::parse("empty.bin").unwrap())
            .unwrap()
            .unwrap()
            .size_bytes,
        Some(0)
    );

    // Mid-upload 500 on chunk 2 aborts session via DELETE and leaves zero committed file.
    mock.state.lock().unwrap().fail_put_at = Some(2);
    let err = write_staged(&ep, "broken.dng", &big, CollisionPolicy::Fail).unwrap_err();
    assert!(matches!(err, TransferError::Http(500, _)), "{err:?}");
    mock.state.lock().unwrap().fail_put_at = None;
    {
        let s = mock.state.lock().unwrap();
        assert_eq!(s.aborted_sessions.len(), 1);
        assert!(s.sessions.is_empty());
        assert!(!s.nodes.values().any(|n| n.name == "broken.dng"));
    }

    // Explicit StagedSink::abort() leaves zero sessions and zero files.
    let mut sink = ep
        .open_staged(&RelPath::parse("cancelled.dng").unwrap())
        .unwrap();
    sink.write_chunk(&big[..1024]).unwrap();
    sink.abort();
    assert!(
        !mock
            .state
            .lock()
            .unwrap()
            .nodes
            .values()
            .any(|n| n.name == "cancelled.dng")
    );

    // CollisionPolicy: SkipIfSameHash fast-path (via appProperties bound to sha256Checksum, 0 GETs).
    let gets_before = mock.state.lock().unwrap().media_gets;
    assert_eq!(
        write_staged(&ep, "big.dng", &big, CollisionPolicy::SkipIfSameHash).unwrap(),
        CommitOutcome::SkippedSameHash(RelPath::parse("big.dng").unwrap())
    );
    assert_eq!(mock.state.lock().unwrap().media_gets, gets_before);

    // External same-size overwrite preserving stale appProperties must NOT be trusted.
    let stale_other = payload(big.len(), 99);
    let big_id = {
        let mut s = mock.state.lock().unwrap();
        let id = s
            .nodes
            .values()
            .find(|n| n.name == "big.dng")
            .unwrap()
            .id
            .clone();
        s.update_file(&id, stale_other);
        assert!(s.nodes[&id].app_props.contains_key("mudroom_blake3"));
        assert!(s.nodes[&id].app_props.contains_key("mudroom_sha256"));
        id
    };
    assert!(
        SourceEndpoint::stat(&ep, &RelPath::parse("big.dng").unwrap())
            .unwrap()
            .unwrap()
            .blake3
            .is_none()
    );
    let mv_dir = TempDir::new().unwrap();
    let mv_file = mv_dir.path().join("big.dng");
    fs::write(&mv_file, &big).unwrap();
    let mv_src: Arc<dyn SourceEndpoint> = Arc::new(FileEndpoint::from_path(mv_dir.path()).unwrap());
    let mv_entry = SourceEndpoint::stat(&*mv_src, &RelPath::parse("big.dng").unwrap())
        .unwrap()
        .unwrap();
    let mv_eng = TransportEngine::new(TransportConfig::default(), None).unwrap();
    let mv_rep = mv_eng
        .transfer_one(TransferRequest {
            source: mv_src,
            destinations: vec![Arc::new(ep.clone())],
            entry: mv_entry,
            transform: default_tx(CollisionPolicy::SkipIfSameHash),
            mode: TransferMode::Move,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert!(
        !mv_rep.source_removed,
        "stale appProperties must not drop source"
    );
    assert_eq!(mv_rep.destinations[0].status, TransferStatus::Failed);
    assert_eq!(fs::read(&mv_file).unwrap(), big);
    assert_eq!(mock.state.lock().unwrap().media_gets, gets_before + 1);
    assert!(matches!(
        write_staged(&ep, "big.dng", &big, CollisionPolicy::SkipIfSameHash),
        Err(TransferError::Collision(_))
    ));
    assert_eq!(mock.state.lock().unwrap().media_gets, gets_before + 2);

    // Restore original bytes; unbound mudroom_blake3 (no mudroom_sha256) also streams & hashes.
    {
        let mut s = mock.state.lock().unwrap();
        s.update_file(&big_id, big.clone());
        s.nodes
            .get_mut(&big_id)
            .unwrap()
            .app_props
            .remove("mudroom_sha256");
    }
    let gets_before = mock.state.lock().unwrap().media_gets;
    assert_eq!(
        write_staged(&ep, "big.dng", &big, CollisionPolicy::SkipIfSameHash).unwrap(),
        CommitOutcome::SkippedSameHash(RelPath::parse("big.dng").unwrap())
    );
    assert_eq!(mock.state.lock().unwrap().media_gets, gets_before + 1);

    // SkipIfSameHash fallback (no appProperties -> streams & hashes).
    let gets_before = mock.state.lock().unwrap().media_gets;
    {
        let mut s = mock.state.lock().unwrap();
        let n = s.nodes.values_mut().find(|n| n.name == "big.dng").unwrap();
        n.app_props.clear();
    }
    assert_eq!(
        write_staged(&ep, "big.dng", &big, CollisionPolicy::SkipIfSameHash).unwrap(),
        CommitOutcome::SkippedSameHash(RelPath::parse("big.dng").unwrap())
    );
    assert_eq!(mock.state.lock().unwrap().media_gets, gets_before + 1);
    let other = payload(big.len(), 43);
    assert!(matches!(
        write_staged(&ep, "big.dng", &other, CollisionPolicy::SkipIfSameHash),
        Err(TransferError::Collision(_))
    ));
    assert!(matches!(
        write_staged(&ep, "big.dng", &big, CollisionPolicy::Fail),
        Err(TransferError::Collision(_))
    ));

    // AutoSuffix.
    assert_eq!(
        write_staged(&ep, "big.dng", b"v2", CollisionPolicy::AutoSuffix).unwrap(),
        CommitOutcome::Committed(RelPath::parse("big_1.dng").unwrap(), 2)
    );

    // Overwrite uses PATCH in place (no duplicate file created).
    write_staged(&ep, "big.dng", b"replaced", CollisionPolicy::Overwrite).unwrap();
    {
        let s = mock.state.lock().unwrap();
        assert_eq!(s.patch_inits, 1);
        let bigs: Vec<_> = s.nodes.values().filter(|n| n.name == "big.dng").collect();
        assert_eq!(bigs.len(), 1);
        assert_eq!(bigs[0].data, b"replaced");
    }

    // Transient single 500 on chunk 2 succeeds when CloudHttp retries are enabled.
    let retry_ep = mock.endpoint_retries("gdrive://my-drive/Out", "gd-tok", GDRIVE_CHUNK_ALIGN, 1);
    mock.state.lock().unwrap().fail_put_at = Some(2);
    write_staged(&retry_ep, "retried.dng", &big, CollisionPolicy::Fail).unwrap();
    mock.state.lock().unwrap().fail_put_at = None;

    // Mid-upload CancellationToken aborts the resumable session via DELETE.
    let ct = CancellationToken::new();
    mock.state.lock().unwrap().cancel_after_first_put = Some(ct.clone());
    let ck = RelPath::parse("mid_cancel.dng").unwrap();
    let mut csink = ep.open_staged_with(&ck, true, Some(&ct)).unwrap();
    csink.write_chunk(&big).unwrap();
    csink.finish().unwrap();
    let cerr = csink
        .commit(
            &ck,
            big.len() as u64,
            hash_bytes(&big),
            CollisionPolicy::Fail,
        )
        .unwrap_err();
    assert!(matches!(cerr, TransferError::Cancelled(_)), "{cerr:?}");
    {
        let s = mock.state.lock().unwrap();
        assert_eq!(s.aborted_sessions.len(), 2);
        assert!(s.sessions.is_empty());
        assert!(!s.nodes.values().any(|n| n.name == "mid_cancel.dng"));
    }

    // 308 without Range header (0 bytes persisted) fails closed and aborts via DELETE.
    mock.state.lock().unwrap().omit_range_on_308_once = true;
    let rerr = write_staged(&ep, "no_range.dng", &big, CollisionPolicy::Fail).unwrap_err();
    assert!(
        matches!(rerr, TransferError::Io(_, true)) && rerr.to_string().contains("missing Range"),
        "{rerr:?}"
    );
    // Truncated/empty 200 OK on final PUT fails closed and aborts via DELETE.
    mock.state.lock().unwrap().empty_commit_body_once = true;
    let eerr = write_staged(&ep, "empty_200.dng", b"abc", CollisionPolicy::Fail).unwrap_err();
    assert!(matches!(eerr, TransferError::Io(_, true)), "{eerr:?}");
    {
        let s = mock.state.lock().unwrap();
        assert_eq!(s.aborted_sessions.len(), 4);
        assert!(s.sessions.is_empty());
        assert!(
            !s.nodes
                .values()
                .any(|n| n.name == "no_range.dng" || n.name == "empty_200.dng")
        );
    }

    // Cross-origin resumable Location is refused outright (zero requests/tokens/bytes sent).
    let ext_auth = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let ea = Arc::clone(&ext_auth);
    let (ext_url, ext_stop, ext_hs) = spawn_pool(1, move |mut req| {
        ea.lock()
            .unwrap()
            .push(req_hdr(&req, "Authorization").map(str::to_owned));
        let _ = read_body(&mut req);
        let _ = req.respond(json_resp(200, &json!({ "id": "ext_1" })));
    });
    mock.state.lock().unwrap().override_session_location = Some(format!("{ext_url}/upload/ext"));
    let xerr = write_staged(&ep, "xorigin.bin", b"hi", CollisionPolicy::Fail).unwrap_err();
    assert!(matches!(xerr, TransferError::InvalidUri(_)), "{xerr:?}");
    ext_stop.store(true, Ordering::Relaxed);
    for h in ext_hs {
        let _ = h.join();
    }
    assert!(ext_auth.lock().unwrap().is_empty());
}

#[test]
fn gdrive_striped_range_read_and_etag_drift_abort() {
    let mock = MockGDrive::start();
    let data = payload(512 * 1024, 123);
    let fid = mock
        .state
        .lock()
        .unwrap()
        .add_file("root", "large.raw", data.clone(), None);
    let src: Arc<dyn SourceEndpoint> =
        Arc::new(mock.endpoint("gdrive://my-drive", "gd-tok", GDRIVE_CHUNK_ALIGN));
    let tcfg = TransportConfig {
        chunk_size: 128 * 1024,
        stripe_threshold_bytes: 256 * 1024,
        threads: Some(4),
        ..Default::default()
    };
    let eng = TransportEngine::new(tcfg, None).unwrap();
    let tmp = TempDir::new().unwrap();
    let dst: Arc<dyn DestEndpoint> = Arc::new(FileEndpoint::from_path(tmp.path()).unwrap());
    let entry = SourceEndpoint::stat(&*src, &RelPath::parse("large.raw").unwrap())
        .unwrap()
        .unwrap();

    // Happy striped read.
    let rep = eng
        .transfer_one(TransferRequest {
            source: Arc::clone(&src),
            destinations: vec![Arc::clone(&dst)],
            entry: entry.clone(),
            transform: default_tx(CollisionPolicy::Fail),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert_eq!(rep.method, Some(TransferMethod::Striped));
    assert_eq!(rep.blake3, Some(hash_bytes(&data)));
    assert_eq!(fs::read(tmp.path().join("large.raw")).unwrap(), data);

    // Mid-stripe drift: (1) 412 If-Match, (2) 206 changed ETag, (3) HEAD 405 + 206 changed ETag.
    for (enforce_412, head_405) in [(true, false), (false, false), (false, true)] {
        let cur = SourceEndpoint::stat(&*src, &RelPath::parse("large.raw").unwrap())
            .unwrap()
            .unwrap();
        {
            let mut s = mock.state.lock().unwrap();
            s.range_gets = 0;
            s.head_405 = head_405;
            s.drift_after_range = Some((1, fid.clone(), enforce_412));
        }
        let dtmp = TempDir::new().unwrap();
        let d: Arc<dyn DestEndpoint> = Arc::new(FileEndpoint::from_path(dtmp.path()).unwrap());
        let err = eng
            .transfer_one(TransferRequest {
                source: Arc::clone(&src),
                destinations: vec![d],
                entry: cur,
                transform: default_tx(CollisionPolicy::Fail),
                mode: TransferMode::Copy,
                sequence: 1,
                resume: false,
            })
            .unwrap_err();
        assert!(
            matches!(err, TransferError::EtagChanged(_)),
            "enforce_412={enforce_412} head_405={head_405}: {err:?}"
        );
        assert!(fs::read_dir(dtmp.path()).unwrap().next().is_none());
    }

    // Stale expected ETag rejected before reading.
    assert!(matches!(
        src.open_random_checked(&RelPath::parse("large.raw").unwrap(), Some("stale:v0")),
        Err(TransferError::EtagChanged(_))
    ));
}

#[test]
fn gdrive_watcher_incremental_changes_cursor_and_restart() {
    let mock = MockGDrive::start();
    let f1 = mock
        .state
        .lock()
        .unwrap()
        .add_file(CANON_ROOT, "a.jpg", b"one".to_vec(), None);
    let tmp = TempDir::new().unwrap();
    let store = SeenStore::open(tmp.path().join("seen.db")).unwrap();
    let wcfg = WatchConfig {
        quiescence: Duration::from_millis(20),
        poll_interval: Duration::from_millis(40),
        check_interval: Duration::from_millis(10),
        channel_capacity: 32,
        emit_initial: true,
    };

    let src = Arc::new(mock.endpoint("gdrive://my-drive", "gd-tok", GDRIVE_CHUNK_ALIGN));
    let h = Watcher::start_remote(Arc::clone(&src) as _, wcfg, store.clone()).unwrap();
    let evs = recv_events(h.events(), 1);
    assert_eq!(
        (evs[0].0, evs[0].1.as_str()),
        (WatchEventKind::Created, "a.jpg")
    );
    h.mark_seen(&evs[0].2, None).unwrap();

    // Wait for cursor persistence + idle changes.list poll with zero extra files.list.
    let uri = SourceEndpoint::uri(&*src).clone();
    wait_until(
        || store.get_source_etag(&uri).unwrap().is_some(),
        "gdrive cursor saved",
    );
    let lists_after_init = mock.state.lock().unwrap().files_list_count;
    let ch_before = mock.state.lock().unwrap().changes_list_count;
    wait_until(
        || mock.state.lock().unwrap().changes_list_count >= ch_before + 2,
        "idle changes.list",
    );
    assert_eq!(
        mock.state.lock().unwrap().files_list_count,
        lists_after_init
    );

    // Add, modify, and remove incrementally — still zero extra files.list calls!
    let f2 = {
        let mut s = mock.state.lock().unwrap();
        s.update_file(&f1, b"one-v2".to_vec());
        s.add_file(CANON_ROOT, "b.jpg", b"two".to_vec(), None)
    };
    let mut evs = recv_events(h.events(), 2);
    evs.sort_by(|a, b| a.1.cmp(&b.1));
    assert_eq!(
        (evs[0].0, evs[0].1.as_str()),
        (WatchEventKind::Modified, "a.jpg")
    );
    assert_eq!(
        (evs[1].0, evs[1].1.as_str()),
        (WatchEventKind::Created, "b.jpg")
    );
    for (_, _, e) in &evs {
        h.mark_seen(e, None).unwrap();
    }
    mock.state.lock().unwrap().remove_file(&f2);
    let evs = recv_events(h.events(), 1);
    assert_eq!(
        (evs[0].0, evs[0].1.as_str()),
        (WatchEventKind::Removed, "b.jpg")
    );
    h.mark_removed("b.jpg").unwrap();
    assert_eq!(
        mock.state.lock().unwrap().files_list_count,
        lists_after_init
    );

    // Wait for latest cursor to persist, then restart Watcher on a fresh endpoint.
    let expected_tok = (mock.state.lock().unwrap().changes.len() + 1).to_string();
    wait_until(
        || store.get_source_etag(&uri).unwrap().as_deref() == Some(expected_tok.as_str()),
        "updated cursor saved",
    );
    h.stop();

    let lists_before_restart = mock.state.lock().unwrap().files_list_count;
    let ch_before_restart = mock.state.lock().unwrap().changes_list_count;
    let src2 = Arc::new(mock.endpoint("gdrive://my-drive", "gd-tok", GDRIVE_CHUNK_ALIGN));
    let h2 = Watcher::start_remote(Arc::clone(&src2) as _, wcfg, store.clone()).unwrap();
    wait_until(
        || mock.state.lock().unwrap().changes_list_count >= ch_before_restart + 2,
        "restart idle poll",
    );
    assert_eq!(
        mock.state.lock().unwrap().files_list_count,
        lists_before_restart
    );
    assert!(h2.events().try_recv().is_err());

    // New file after restart triggers full rescan so a.jpg is NOT falsely emitted as Removed.
    mock.state
        .lock()
        .unwrap()
        .add_file(CANON_ROOT, "c.jpg", b"three".to_vec(), None);
    let evs = recv_events(h2.events(), 1);
    assert_eq!(
        (evs[0].0, evs[0].1.as_str()),
        (WatchEventKind::Created, "c.jpg")
    );
    h2.mark_seen(&evs[0].2, None).unwrap();

    // 410 expired token + new subfolder both recover via full rescan.
    {
        let mut s = mock.state.lock().unwrap();
        let sub = s.add_folder(CANON_ROOT, "sub", None);
        s.add_file(&sub, "d.jpg", b"four".to_vec(), None);
        s.expire_changes_once = true;
    }
    let evs = recv_events(h2.events(), 1);
    assert_eq!(
        (evs[0].0, evs[0].1.as_str()),
        (WatchEventKind::Created, "sub/d.jpg")
    );
    assert!(h2.events().try_recv().is_err());
    h2.stop();
}

#[test]
fn dropbox_pagination_unicode_missing_root_and_delete() {
    let mock = MockDropbox::start();
    {
        let mut s = mock.state.lock().unwrap();
        for i in 0..5 {
            s.put_file(&format!("/Photos/2026/p{i}.jpg"), payload(24, i + 1));
        }
        s.put_file("/Photos/2026/café/東京/📷.jpg", b"unicode-ok".to_vec());
        s.put_file("/Photos/2026/.mudroom-part-9", b"tmp".to_vec());
    }

    // Root uses `path: ""`, never `"/"`.
    let root = mock.endpoint("dropbox:///", "db-tok", 64 * 1024);
    let ListingResult::Entries { entries, .. } = root.list(None).unwrap() else {
        panic!("expected entries");
    };
    assert_eq!(entries.len(), 6);
    assert_eq!(mock.state.lock().unwrap().list_paths, vec![""]);

    // `dropbox://root/Photos/2026` paginated listing + Unicode download & delete.
    let ep = mock.endpoint("dropbox://root/Photos/2026", "db-tok", 64 * 1024);
    let ListingResult::Entries { entries, etag } = ep.list(None).unwrap() else {
        panic!("expected entries");
    };
    assert!(etag.is_some());
    assert_eq!(entries.len(), 6);
    assert!(mock.state.lock().unwrap().continue_count >= 2);

    let uk = RelPath::parse("café/東京/📷.jpg").unwrap();
    let mut buf = Vec::new();
    ep.open_stream(&uk)
        .unwrap()
        .reader
        .read_to_end(&mut buf)
        .unwrap();
    assert_eq!(buf, b"unicode-ok");
    let uk_rev = SourceEndpoint::stat(&ep, &uk).unwrap().unwrap().etag;
    assert!(uk_rev.is_some());
    ep.remove(&uk).unwrap();
    assert_eq!(
        mock.state.lock().unwrap().delete_parent_revs,
        vec![("/photos/2026/café/東京/📷.jpg".to_owned(), uk_rev)]
    );
    assert!(SourceEndpoint::stat(&ep, &uk).unwrap().is_none());
    assert!(matches!(ep.remove(&uk), Err(TransferError::NotFound(_))));

    // Removing a folder must fail with NotFound without issuing delete_v2 or wiping its subtree.
    let deletes_before = mock.state.lock().unwrap().delete_parent_revs.len();
    assert!(matches!(
        root.remove(&RelPath::parse("Photos/2026").unwrap()),
        Err(TransferError::NotFound(_))
    ));
    {
        let s = mock.state.lock().unwrap();
        assert_eq!(s.delete_parent_revs.len(), deletes_before);
        for i in 0..5 {
            assert!(s.files.contains_key(&format!("/photos/2026/p{i}.jpg")));
        }
    }
    // Concurrent edit between stat and delete_v2 is rejected via parent_rev (409).
    mock.state.lock().unwrap().mutate_before_delete_once = Some("/Photos/2026/p0.jpg".to_owned());
    assert!(matches!(
        ep.remove(&RelPath::parse("p0.jpg").unwrap()),
        Err(TransferError::Http(409, _))
    ));
    assert_eq!(
        mock.state.lock().unwrap().files["/photos/2026/p0.jpg"].data,
        b"concurrent-edit"
    );

    // Missing folder -> empty list, None stat.
    let missing = mock.endpoint("dropbox:///Nope/Here", "db-tok", 64 * 1024);
    assert_eq!(
        missing.list(None).unwrap(),
        ListingResult::Entries {
            entries: Vec::new(),
            etag: None
        }
    );
    assert!(
        SourceEndpoint::stat(&missing, &RelPath::parse("x.jpg").unwrap())
            .unwrap()
            .is_none()
    );

    // Repeated cursor fails instead of looping.
    mock.state.lock().unwrap().loop_cursor = true;
    assert!(ep.list(None).is_err());
}

#[test]
fn dropbox_upload_small_session_abort_and_collisions() {
    let mock = MockDropbox::start();
    let ep = mock.endpoint("dropbox:///Out", "db-tok", 64 * 1024);

    // Small & empty files use /2/files/upload.
    write_staged(&ep, "empty.bin", b"", CollisionPolicy::Fail).unwrap();
    write_staged(&ep, "small.bin", b"hello", CollisionPolicy::Fail).unwrap();
    assert_eq!(mock.state.lock().unwrap().upload_small_count, 2);
    assert_eq!(mock.state.lock().unwrap().session_start_count, 0);

    // 200 KiB with 64 KiB chunks -> start (64) + append_v2 (64) + append_v2 (64) + finish (8).
    let big = payload(200 * 1024, 77);
    write_staged(&ep, "big.dng", &big, CollisionPolicy::Fail).unwrap();
    {
        let s = mock.state.lock().unwrap();
        assert_eq!(s.session_start_count, 1);
        assert_eq!(s.session_finish_count, 1);
        assert_eq!(s.files["/out/big.dng"].data, big);
    }

    // Mid-append 500 never calls finish, seals session with close=true, commits nothing.
    mock.state.lock().unwrap().fail_append_at = Some(2);
    let err = write_staged(&ep, "broken.dng", &big, CollisionPolicy::Fail).unwrap_err();
    assert!(matches!(err, TransferError::Http(500, _)), "{err:?}");
    mock.state.lock().unwrap().fail_append_at = None;
    {
        let s = mock.state.lock().unwrap();
        assert_eq!(s.session_finish_count, 1);
        assert_eq!(s.closed_sessions.len(), 1);
        assert!(!s.files.contains_key("/out/broken.dng"));
    }

    // Explicit abort leaves nothing.
    let mut sink = ep
        .open_staged(&RelPath::parse("abort.dng").unwrap())
        .unwrap();
    sink.write_chunk(b"partial").unwrap();
    sink.abort();
    assert!(
        !mock
            .state
            .lock()
            .unwrap()
            .files
            .contains_key("/out/abort.dng")
    );

    // CollisionPolicy: SkipIfSameHash, Fail, AutoSuffix, Overwrite, server-side 409 conflict.
    assert_eq!(
        write_staged(&ep, "small.bin", b"hello", CollisionPolicy::SkipIfSameHash).unwrap(),
        CommitOutcome::SkippedSameHash(RelPath::parse("small.bin").unwrap())
    );
    assert!(matches!(
        write_staged(&ep, "small.bin", b"world", CollisionPolicy::SkipIfSameHash),
        Err(TransferError::Collision(_))
    ));
    assert!(matches!(
        write_staged(&ep, "small.bin", b"hello", CollisionPolicy::Fail),
        Err(TransferError::Collision(_))
    ));
    assert_eq!(
        write_staged(&ep, "small.bin", b"two", CollisionPolicy::AutoSuffix).unwrap(),
        CommitOutcome::Committed(RelPath::parse("small_1.bin").unwrap(), 3)
    );
    write_staged(&ep, "small.bin", b"new", CollisionPolicy::Overwrite).unwrap();
    assert_eq!(
        mock.state.lock().unwrap().files["/out/small.bin"].data,
        b"new"
    );

    mock.state.lock().unwrap().force_upload_conflict_once = true;
    assert!(matches!(
        write_staged(&ep, "race.bin", b"x", CollisionPolicy::Fail),
        Err(TransferError::Collision(_))
    ));

    // AutoSuffix advances past a 409 conflict (e.g., folder occupying target key).
    mock.state
        .lock()
        .unwrap()
        .put_file("/Out/album/inside.jpg", b"keep".to_vec());
    assert_eq!(
        write_staged(&ep, "album", b"file-bytes", CollisionPolicy::AutoSuffix).unwrap(),
        CommitOutcome::Committed(RelPath::parse("album_1").unwrap(), 10)
    );
    assert_eq!(
        mock.state.lock().unwrap().files["/out/album_1"].data,
        b"file-bytes"
    );

    // Case-insensitive self-Move (dropbox:///Out -> dropbox://root/out) must NOT delete source.
    let src_ep: Arc<dyn SourceEndpoint> =
        Arc::new(mock.endpoint("dropbox:///Out", "db-tok", 64 * 1024));
    let dst_ep: Arc<dyn DestEndpoint> =
        Arc::new(mock.endpoint("dropbox://root/out", "db-tok", 64 * 1024));
    let entry = SourceEndpoint::stat(&*src_ep, &RelPath::parse("small.bin").unwrap())
        .unwrap()
        .unwrap();
    let eng = TransportEngine::new(TransportConfig::default(), None).unwrap();
    let rep = eng
        .transfer_one(TransferRequest {
            source: src_ep,
            destinations: vec![dst_ep],
            entry,
            transform: default_tx(CollisionPolicy::SkipIfSameHash),
            mode: TransferMode::Move,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert!(
        !rep.source_removed,
        "self-Move must not delete Dropbox object"
    );
    assert!(
        mock.state
            .lock()
            .unwrap()
            .files
            .contains_key("/out/small.bin")
    );
}

#[test]
fn dropbox_striped_range_read_and_rev_drift_abort() {
    let mock = MockDropbox::start();
    let data = payload(256 * 1024, 55);
    mock.state
        .lock()
        .unwrap()
        .put_file("/Photos/big.raw", data.clone());
    let src: Arc<dyn SourceEndpoint> =
        Arc::new(mock.endpoint("dropbox:///Photos", "db-tok", 64 * 1024));
    let eng = TransportEngine::new(
        TransportConfig {
            chunk_size: 64 * 1024,
            stripe_threshold_bytes: 128 * 1024,
            threads: Some(4),
            ..Default::default()
        },
        None,
    )
    .unwrap();
    let entry = SourceEndpoint::stat(&*src, &RelPath::parse("big.raw").unwrap())
        .unwrap()
        .unwrap();

    let tmp = TempDir::new().unwrap();
    let dst: Arc<dyn DestEndpoint> = Arc::new(FileEndpoint::from_path(tmp.path()).unwrap());
    let rep = eng
        .transfer_one(TransferRequest {
            source: Arc::clone(&src),
            destinations: vec![dst],
            entry: entry.clone(),
            transform: default_tx(CollisionPolicy::Fail),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert_eq!(rep.method, Some(TransferMethod::Striped));
    assert_eq!(rep.blake3, Some(hash_bytes(&data)));
    assert_eq!(fs::read(tmp.path().join("big.raw")).unwrap(), data);

    // Mid-stripe rev drift -> EtagChanged, zero destination files.
    {
        let mut s = mock.state.lock().unwrap();
        s.range_gets = 0;
        s.drift_after_range = Some((1, "/Photos/big.raw".into()));
    }
    let dtmp = TempDir::new().unwrap();
    let err = eng
        .transfer_one(TransferRequest {
            source: Arc::clone(&src),
            destinations: vec![Arc::new(FileEndpoint::from_path(dtmp.path()).unwrap())],
            entry,
            transform: default_tx(CollisionPolicy::Fail),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap_err();
    assert!(matches!(err, TransferError::EtagChanged(_)), "{err:?}");
    assert!(fs::read_dir(dtmp.path()).unwrap().next().is_none());

    // Missing `rev` on 206 fails closed with EtagChanged.
    let cur = SourceEndpoint::stat(&*src, &RelPath::parse("big.raw").unwrap())
        .unwrap()
        .unwrap();
    mock.state.lock().unwrap().omit_rev_on_range = true;
    let dtmp2 = TempDir::new().unwrap();
    let err = eng
        .transfer_one(TransferRequest {
            source: src,
            destinations: vec![Arc::new(FileEndpoint::from_path(dtmp2.path()).unwrap())],
            entry: cur,
            transform: default_tx(CollisionPolicy::Fail),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap_err();
    assert!(matches!(err, TransferError::EtagChanged(_)), "{err:?}");
}

#[test]
fn dropbox_watcher_cursor_polling_longpoll_reset_and_restart() {
    let mock = MockDropbox::start();
    mock.state
        .lock()
        .unwrap()
        .put_file("/Drop/a.jpg", b"1".to_vec());
    let tmp = TempDir::new().unwrap();
    let store = SeenStore::open(tmp.path().join("seen.db")).unwrap();
    let wcfg = WatchConfig {
        quiescence: Duration::from_millis(20),
        poll_interval: Duration::from_millis(40),
        check_interval: Duration::from_millis(10),
        channel_capacity: 32,
        emit_initial: true,
    };

    let src = Arc::new(mock.endpoint("dropbox:///Drop", "db-tok", 64 * 1024));
    let uri = SourceEndpoint::uri(&*src).clone();
    let h = Watcher::start_remote(Arc::clone(&src) as _, wcfg, store.clone()).unwrap();
    let evs = recv_events(h.events(), 1);
    assert_eq!(
        (evs[0].0, evs[0].1.as_str()),
        (WatchEventKind::Created, "a.jpg")
    );
    h.mark_seen(&evs[0].2, None).unwrap();

    wait_until(
        || store.get_source_etag(&uri).unwrap().is_some(),
        "dropbox cursor saved",
    );
    let cur = store.get_source_etag(&uri).unwrap().unwrap();
    // Longpoll validates 30..=480s timeout and sends NO Authorization header.
    assert!(matches!(
        src.longpoll(&cur, 29),
        Err(TransferError::InvalidConfig(_))
    ));
    assert!(matches!(
        src.longpoll(&cur, 481),
        Err(TransferError::InvalidConfig(_))
    ));
    assert!(!src.longpoll(&cur, 30).unwrap());
    assert_eq!(mock.state.lock().unwrap().longpoll_auths, vec![None]);

    let lists_init = mock.state.lock().unwrap().list_folder_count;
    {
        let mut s = mock.state.lock().unwrap();
        s.put_file("/Drop/a.jpg", b"1-mod".to_vec());
        s.put_file("/Drop/sub/b.jpg", b"2".to_vec());
    }
    assert!(src.longpoll(&cur, 30).unwrap());
    let mut evs = recv_events(h.events(), 2);
    evs.sort_by(|a, b| a.1.cmp(&b.1));
    assert_eq!(
        (evs[0].0, evs[0].1.as_str()),
        (WatchEventKind::Modified, "a.jpg")
    );
    assert_eq!(
        (evs[1].0, evs[1].1.as_str()),
        (WatchEventKind::Created, "sub/b.jpg")
    );
    for (_, _, e) in &evs {
        h.mark_seen(e, None).unwrap();
    }

    // Deleting a folder prunes nested file incrementally with zero extra list_folder calls.
    mock.state.lock().unwrap().delete_path("/Drop/sub");
    let evs = recv_events(h.events(), 1);
    assert_eq!(
        (evs[0].0, evs[0].1.as_str()),
        (WatchEventKind::Removed, "sub/b.jpg")
    );
    h.mark_removed("sub/b.jpg").unwrap();
    assert_eq!(mock.state.lock().unwrap().list_folder_count, lists_init);

    // Cursor reset (409) recovers via full list_folder.
    {
        let mut s = mock.state.lock().unwrap();
        s.put_file("/Drop/c.jpg", b"3".to_vec());
        s.reset_once = true;
    }
    let evs = recv_events(h.events(), 1);
    assert_eq!(
        (evs[0].0, evs[0].1.as_str()),
        (WatchEventKind::Created, "c.jpg")
    );
    h.mark_seen(&evs[0].2, None).unwrap();
    assert_eq!(mock.state.lock().unwrap().list_folder_count, lists_init + 1);

    let prev_cur = cur;
    wait_until(
        || {
            let c = store.get_source_etag(&uri).unwrap();
            c.as_deref().is_some_and(|v| v != prev_cur)
                && store.get_seen(&uri, "c.jpg").unwrap().is_some()
        },
        "post-reset cursor saved",
    );
    // Wait one more poll so the post-reset cursor itself is saved.
    let cont_now = mock.state.lock().unwrap().continue_count;
    wait_until(
        || mock.state.lock().unwrap().continue_count >= cont_now + 2,
        "post-reset poll",
    );
    h.stop();

    // Restart skips unchanged without calling list_folder.
    let lists_before = mock.state.lock().unwrap().list_folder_count;
    let cont_before = mock.state.lock().unwrap().continue_count;
    let src2 = Arc::new(mock.endpoint("dropbox://root/Drop", "db-tok", 64 * 1024));
    let h2 = Watcher::start_remote(src2, wcfg, store).unwrap();
    wait_until(
        || mock.state.lock().unwrap().continue_count >= cont_before + 2,
        "restart continue poll",
    );
    assert_eq!(mock.state.lock().unwrap().list_folder_count, lists_before);
    assert!(h2.events().try_recv().is_err());
    h2.stop();
}

#[test]
fn cross_provider_gdrive_to_dropbox_isolation_and_oauth2_refresh() {
    let gd = MockGDrive::start();
    let db = MockDropbox::start();
    let data = payload(300 * 1024, 321);
    {
        let mut s = gd.state.lock().unwrap();
        let dir = s.add_folder("root", "Src", None);
        s.add_file(&dir, "shot.dng", data.clone(), None);
        s.refresh_expires_in = 3600;
    }
    db.state.lock().unwrap().refresh_expires_in = 0; // forces refresh on each call

    let gd_auth = TokenProvider::oauth2(
        OAuth2Credentials {
            token_url: format!("{}/oauth2/token", gd.url),
            client_id: "gd-cid".into(),
            client_secret: "gd-sec".into(),
            refresh_token: "gd-rtok".into(),
            scope: None,
            expiry_margin: Duration::from_secs(60),
        },
        Duration::from_secs(10),
    )
    .unwrap();
    let db_auth = TokenProvider::oauth2(
        OAuth2Credentials {
            token_url: format!("{}/oauth2/token", db.url),
            client_id: "db-cid".into(),
            client_secret: "db-sec".into(),
            refresh_token: "db-rtok".into(),
            scope: None,
            expiry_margin: Duration::from_secs(60),
        },
        Duration::from_secs(10),
    )
    .unwrap();
    let dbg = format!("{gd_auth:?} {db_auth:?}");
    for secret in ["gd-cid", "gd-sec", "gd-rtok", "db-cid", "db-sec", "db-rtok"] {
        assert!(!dbg.contains(secret), "secret leaked in Debug: {dbg}");
    }

    let gd_cfg = GDriveConfig {
        endpoint: Some(gd.url.clone()),
        ..Default::default()
    };
    let gd_opts = CloudOptions {
        part_size: GDRIVE_CHUNK_ALIGN,
        max_retries: 0,
        ..Default::default()
    };
    let gd_src = Arc::new(
        GDriveEndpoint::with_token(
            EndpointUri::parse("gdrive://my-drive/Src").unwrap(),
            &gd_cfg,
            gd_opts,
            gd_auth.clone(),
        )
        .unwrap(),
    );
    let gd_dst = Arc::new(
        GDriveEndpoint::with_token(
            EndpointUri::parse("gdrive://my-drive/Back").unwrap(),
            &gd_cfg,
            gd_opts,
            gd_auth,
        )
        .unwrap(),
    );

    let db_cfg = DropboxConfig {
        endpoint: Some(db.url.clone()),
        ..Default::default()
    };
    let db_opts = CloudOptions {
        part_size: 128 * 1024,
        max_retries: 0,
        ..Default::default()
    };
    let db_ep = Arc::new(
        DropboxEndpoint::with_token(
            EndpointUri::parse("dropbox:///Dst").unwrap(),
            &db_cfg,
            db_opts,
            db_auth,
        )
        .unwrap(),
    );

    let eng = TransportEngine::new(TransportConfig::default(), None).unwrap();
    // gdrive:// -> dropbox://
    let r1 = eng
        .transfer_batch(BatchTransferRequest {
            source: gd_src,
            destinations: vec![Arc::clone(&db_ep) as _],
            entries: None,
            transform: default_tx(CollisionPolicy::Fail),
            mode: TransferMode::Copy,
            resume: false,
        })
        .unwrap();
    assert_eq!(r1.files_succeeded, 1);
    assert_eq!(
        r1.files[0].destinations[0].status,
        TransferStatus::Committed
    );
    assert_eq!(db.state.lock().unwrap().files["/dst/shot.dng"].data, data);

    // dropbox:// -> gdrive://
    let r2 = eng
        .transfer_batch(BatchTransferRequest {
            source: db_ep,
            destinations: vec![gd_dst],
            entries: None,
            transform: default_tx(CollisionPolicy::Fail),
            mode: TransferMode::Copy,
            resume: false,
        })
        .unwrap();
    assert_eq!(r2.files_succeeded, 1);

    // Verify from_lookup reads MUDROOM_GDRIVE_* / MUDROOM_DROPBOX_* env vars strictly per provider.
    let env_map = HashMap::from([
        ("MUDROOM_GDRIVE_ENDPOINT", gd.url.clone()),
        ("MUDROOM_GDRIVE_TOKEN", "gd-access-env".to_owned()),
        ("MUDROOM_DROPBOX_ENDPOINT", db.url.clone()),
        (
            "MUDROOM_DROPBOX_TOKEN_URL",
            format!("{}/oauth2/token", db.url),
        ),
        ("MUDROOM_DROPBOX_CLIENT_ID", "db-cid".to_owned()),
        ("MUDROOM_DROPBOX_CLIENT_SECRET", "db-sec".to_owned()),
        ("MUDROOM_DROPBOX_REFRESH_TOKEN", "db-rtok".to_owned()),
    ]);
    let lookup = |k: &str| env_map.get(k).cloned();
    let gd_env = GDriveEndpoint::from_lookup(
        EndpointUri::parse("gdrive://my-drive/Src").unwrap(),
        &GDriveConfig::default(),
        gd_opts,
        &lookup,
    )
    .unwrap();
    let db_env = DropboxEndpoint::from_lookup(
        EndpointUri::parse("dropbox:///Dst").unwrap(),
        &DropboxConfig::default(),
        db_opts,
        &lookup,
    )
    .unwrap();
    assert!(
        SourceEndpoint::stat(&gd_env, &RelPath::parse("shot.dng").unwrap())
            .unwrap()
            .is_some()
    );
    assert!(
        SourceEndpoint::stat(&db_env, &RelPath::parse("shot.dng").unwrap())
            .unwrap()
            .is_some()
    );

    let gs = gd.state.lock().unwrap();
    let ds = db.state.lock().unwrap();
    assert_eq!(gs.refresh_count, 1, "cached OAuth2 token reused");
    assert!(ds.refresh_count >= 2, "expired OAuth2 token refreshed");
    assert!(
        !gs.seen_auths.is_empty()
            && gs
                .seen_auths
                .iter()
                .all(|a| a.starts_with("Bearer gd-access-")),
        "gdrive saw unexpected auth: {:?}",
        gs.seen_auths
    );
    assert!(
        !ds.seen_auths.is_empty()
            && ds
                .seen_auths
                .iter()
                .all(|a| a.starts_with("Bearer db-access-")),
        "dropbox saw unexpected auth: {:?}",
        ds.seen_auths
    );
}
