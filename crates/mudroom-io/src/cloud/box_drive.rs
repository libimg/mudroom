//! Box Content API v2 adapter (`box://<folder_id_or_root>[/<path>]`).

use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::hash::BuildHasher;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use libimg_io::{ByteSource, CancellationToken, MemorySource};
use mudroom_core::{
    BoxConfig, CollisionPolicy, EndpointUri, EntryMeta, MAX_COLLISION_SUFFIX, MAX_CONCURRENCY,
    RelPath, Result, TransferError, validate_single_segment,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha1::{Digest, Sha1};

use super::auth::{
    CloudAuth, Env, OAuth2Defaults, TokenProvider, bad_cfg, enc, env_opt, env_var, hex_lower,
};
use super::drive_io::{
    AbortGuard, CommitArgs, DigestReader, DriveSink, RedirectFetcher, check_stream_200,
    get_download, hash_file_slice, join_rel, oauth_with_env, read_json, send_file_slice,
    send_reader, sleep_cancellable,
};
use super::{
    Cancel, CloudHttp, CloudOptions, MAX_LIST_PAGES, bad_io, check_cancel, quote_etag, redact,
    rfc3339_ns,
};
use crate::http::{RangeSource, check_etag, check_ok, content_len, drain, hdr};
use crate::{
    CommitOutcome, DestEndpoint, ListingResult, OpenedRandom, OpenedStream, STAGING_PREFIX,
    SourceEndpoint, StagedSink, hash_reader, io_err, lock,
};

pub const DEFAULT_BOX_API_BASE: &str = "https://api.box.com";
/// Default Box upload base; `/2.0/files/...` paths are appended directly.
pub const DEFAULT_BOX_UPLOAD_BASE: &str = "https://upload.box.com/api";
pub const BOX_OAUTH_DEFAULTS: OAuth2Defaults = OAuth2Defaults {
    token_url: Some("https://api.box.com/oauth2/token"),
    client_id_env: "MUDROOM_BOX_CLIENT_ID",
    client_secret_env: "MUDROOM_BOX_CLIENT_SECRET",
    refresh_token_env: "MUDROOM_BOX_REFRESH_TOKEN",
    scope: None,
};

const BOX_STREAM_PREFIX: &str = "box-stream:";
const BOX_FIELDS: &str = "id,type,name,size,etag,sha1,modified_at";
const MAX_COMMIT_RETRIES: usize = 5;
static BOUNDARY_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Deserialize)]
struct BoxItem {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    name: String,
    size: Option<u64>,
    etag: Option<String>,
    sha1: Option<String>,
    modified_at: Option<String>,
}
impl BoxItem {
    fn entry_etag(&self) -> Option<String> {
        self.etag.clone().or_else(|| self.sha1.clone())
    }
    fn to_entry(&self, key: String) -> EntryMeta {
        EntryMeta {
            key,
            size_bytes: self.size,
            mtime_ns: self.modified_at.as_deref().and_then(rfc3339_ns),
            etag: self.entry_etag(),
            blake3: None,
        }
    }
}

#[derive(Deserialize)]
struct BoxItemsPage {
    entries: Vec<BoxItem>,
    next_marker: Option<String>,
    total_count: Option<u64>,
}

#[derive(Deserialize)]
struct BoxConflictItem {
    id: String,
    #[serde(rename = "type")]
    kind: String,
}
#[derive(Deserialize)]
#[serde(untagged)]
enum BoxConflicts {
    One(BoxConflictItem),
    Many(Vec<BoxConflictItem>),
}
#[derive(Deserialize)]
struct BoxContextInfo {
    conflicts: Option<BoxConflicts>,
}
#[derive(Deserialize)]
struct BoxErrorBody {
    context_info: Option<BoxContextInfo>,
}
impl BoxErrorBody {
    fn conflicts(self) -> Vec<BoxConflictItem> {
        match self.context_info.and_then(|c| c.conflicts) {
            Some(BoxConflicts::One(c)) => vec![c],
            Some(BoxConflicts::Many(v)) => v,
            None => Vec::new(),
        }
    }
}

#[derive(Deserialize)]
struct BoxSessionEndpoints {
    upload_part: Option<String>,
    commit: Option<String>,
    abort: Option<String>,
}
#[derive(Deserialize)]
struct BoxUploadSession {
    id: String,
    part_size: u64,
    session_endpoints: Option<BoxSessionEndpoints>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct BoxUploadPart {
    part_id: String,
    offset: u64,
    size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    sha1: Option<String>,
}
#[derive(Deserialize)]
struct BoxPartResponse {
    part: BoxUploadPart,
}
#[derive(Deserialize)]
struct BoxFilesResponse {
    entries: Vec<BoxUploadedFile>,
}
#[derive(Deserialize)]
struct BoxUploadedFile {
    id: Option<String>,
    size: Option<u64>,
    sha1: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StreamPos {
    Num(u64),
    Str(String),
}
impl StreamPos {
    fn into_string(self) -> String {
        match self {
            Self::Num(n) => n.to_string(),
            Self::Str(s) => s,
        }
    }
}
#[derive(Deserialize)]
struct BoxEvent {
    event_type: Option<String>,
}
#[derive(Deserialize)]
struct BoxEventsPage {
    next_stream_position: Option<StreamPos>,
    entries: Vec<BoxEvent>,
}

#[derive(Default)]
struct BoxState {
    folders: Mutex<HashMap<(String, String), String>>,
    folder_create: Mutex<()>,
    known_sha1: Mutex<HashMap<(String, String), String>>,
}

/// Box Content API v2 [`SourceEndpoint`] and [`DestEndpoint`].
#[derive(Clone)]
pub struct BoxEndpoint {
    uri: EndpointUri,
    root_folder_id: String,
    prefix: String,
    api: CloudHttp,
    upload: CloudHttp,
    chunk_threshold: u64,
    page_limit: u32,
    use_marker: bool,
    state: Arc<BoxState>,
}

impl BoxEndpoint {
    pub fn new(uri: EndpointUri, cfg: &BoxConfig, opts: CloudOptions) -> Result<Self> {
        Self::from_lookup(uri, cfg, opts, &env_var)
    }

    pub fn from_lookup(
        uri: EndpointUri,
        cfg: &BoxConfig,
        opts: CloudOptions,
        get: Env<'_>,
    ) -> Result<Self> {
        let mut c = cfg.clone();
        if c.endpoint.is_none() {
            c.endpoint = env_opt(get, "MUDROOM_BOX_ENDPOINT");
        }
        if c.upload_endpoint.is_none() {
            c.upload_endpoint = env_opt(get, "MUDROOM_BOX_UPLOAD_ENDPOINT");
        }
        c.oauth = oauth_with_env(&c.oauth, "MUDROOM_BOX_TOKEN_URL", None, get);
        c.validate()?;
        let tok = TokenProvider::from_lookup(
            &c.token_env,
            &c.oauth,
            BOX_OAUTH_DEFAULTS,
            opts.timeout,
            get,
        )?
        .ok_or_else(|| {
            bad_cfg(format!(
                "Box auth missing: set '{}' or OAuth2 env",
                c.token_env
            ))
        })?;
        Self::with_token(uri, &c, opts, tok)
    }

    pub fn with_token(
        uri: EndpointUri,
        cfg: &BoxConfig,
        opts: CloudOptions,
        tok: TokenProvider,
    ) -> Result<Self> {
        cfg.validate()?;
        let (root_folder_id, prefix) = uri.box_location()?;
        let api_base = cfg.endpoint.as_deref().unwrap_or(DEFAULT_BOX_API_BASE);
        let up_base = cfg
            .upload_endpoint
            .as_deref()
            .unwrap_or(DEFAULT_BOX_UPLOAD_BASE);
        let api = CloudHttp::new(api_base, CloudAuth::Bearer(tok.clone()), opts)?;
        let upload = CloudHttp::new(up_base, CloudAuth::Bearer(tok), opts)?;
        Ok(Self {
            uri,
            root_folder_id,
            prefix,
            api,
            upload,
            chunk_threshold: cfg.chunk_threshold_bytes as u64,
            page_limit: cfg.page_limit,
            use_marker: cfg.use_marker,
            state: Arc::new(BoxState::default()),
        })
    }

    fn api_url(&self, rel: &str) -> String {
        self.api.label(&self.api.path(rel))
    }
    fn upload_url(&self, rel: &str) -> String {
        self.upload.label(&self.upload.path(rel))
    }

    fn record_sha1(&self, item: &BoxItem) {
        if let (Some(et), Some(sh)) = (&item.etag, &item.sha1) {
            lock(&self.state.known_sha1)
                .insert((item.id.clone(), et.clone()), sh.to_ascii_lowercase());
        }
    }

    fn check_sha1_drift(&self, item: &BoxItem, key: &RelPath) -> Result<()> {
        if let (Some(et), Some(sh)) = (&item.etag, &item.sha1) {
            let got = sh.to_ascii_lowercase();
            let mut map = lock(&self.state.known_sha1);
            let k = (item.id.clone(), et.clone());
            if let Some(prev) = map.get(&k)
                && prev != &got
            {
                return Err(TransferError::EtagChanged(format!(
                    "{key}: sha1 changed {prev} -> {got}"
                )));
            }
            map.insert(k, got);
        }
        Ok(())
    }

    fn probe_folder_page(&self, folder_id: &str) -> Result<()> {
        let base = self.api_url(&format!("2.0/folders/{}/items", enc(folder_id)));
        let url = format!("{base}?fields=id,type,name&limit=1");
        let mut resp = self.api.send_url(&url, ("GET", &[], &[]), None)?;
        let st = resp.status().as_u16();
        if !(200..=299).contains(&st) {
            drain(&mut resp);
            check_ok(st, redact(&url), "box probe")?;
        }
        let _: BoxItemsPage = read_json(&self.api, &mut resp, &url)?;
        Ok(())
    }

    fn list_folder_items(&self, folder_id: &str) -> Result<Option<Vec<BoxItem>>> {
        let base = self.api_url(&format!("2.0/folders/{}/items", enc(folder_id)));
        let (mut out, mut marker, mut seen) = (Vec::new(), None::<String>, HashSet::new());
        let (mut offset, mut marker_mode) = (0u64, self.use_marker);
        for _ in 0..MAX_LIST_PAGES {
            let url = match (marker_mode, &marker) {
                (true, Some(m)) => format!(
                    "{base}?fields={BOX_FIELDS}&limit={}&usemarker=true&marker={}",
                    self.page_limit,
                    enc(m)
                ),
                (true, None) => {
                    format!(
                        "{base}?fields={BOX_FIELDS}&limit={}&usemarker=true",
                        self.page_limit
                    )
                }
                (false, _) => format!(
                    "{base}?fields={BOX_FIELDS}&limit={}&offset={offset}",
                    self.page_limit
                ),
            };
            let mut resp = self.api.send_url(&url, ("GET", &[], &[]), None)?;
            let st = resp.status().as_u16();
            if st == 404 {
                drain(&mut resp);
                return Ok(None);
            }
            if !(200..=299).contains(&st) {
                drain(&mut resp);
                check_ok(st, redact(&url), "box list")?;
            }
            let page: BoxItemsPage = read_json(&self.api, &mut resp, &url)?;
            let count = page.entries.len() as u64;
            out.extend(page.entries);
            if let Some(next) = page.next_marker.filter(|s| !s.is_empty()) {
                if !seen.insert(next.clone()) {
                    return Err(bad_io(
                        format!("box list repeated marker on folder {folder_id}"),
                        false,
                    ));
                }
                (marker_mode, marker) = (true, Some(next));
                continue;
            }
            if let Some(total) = page.total_count
                && marker.is_none()
                && offset.saturating_add(count) < total
            {
                if count == 0 {
                    return Err(bad_io(
                        format!("box list made no progress on folder {folder_id}"),
                        false,
                    ));
                }
                (marker_mode, offset) = (false, offset.saturating_add(count));
                continue;
            }
            return Ok(Some(out));
        }
        Err(bad_io(
            format!("box list exceeded {MAX_LIST_PAGES} pages on folder {folder_id}"),
            false,
        ))
    }

    fn cache_folders(&self, parent_id: &str, items: &[BoxItem]) {
        let mut cache = lock(&self.state.folders);
        for it in items {
            if it.kind == "folder" {
                cache.insert((parent_id.to_owned(), it.name.clone()), it.id.clone());
            }
        }
    }

    fn evict_folder_id(&self, folder_id: &str) {
        lock(&self.state.folders).retain(|(p, _), v| p != folder_id && v != folder_id);
    }

    fn resolve_folder(&self, full_rel: &str) -> Result<Option<String>> {
        let mut cur = self.root_folder_id.clone();
        for seg in full_rel.split('/').filter(|s| !s.is_empty()) {
            if let Some(id) = lock(&self.state.folders)
                .get(&(cur.clone(), seg.to_owned()))
                .cloned()
            {
                cur = id;
                continue;
            }
            let Some(items) = self.list_folder_items(&cur)? else {
                if cur != self.root_folder_id {
                    self.evict_folder_id(&cur);
                }
                return Ok(None);
            };
            self.cache_folders(&cur, &items);
            let Some(found) = items
                .into_iter()
                .find(|i| i.kind == "folder" && i.name == seg)
            else {
                return Ok(None);
            };
            cur = found.id;
        }
        Ok(Some(cur))
    }

    fn list_resolved_folder(&self, full_rel: &str) -> Result<Option<(String, Vec<BoxItem>)>> {
        for attempt in 0..2 {
            let Some(fid) = self.resolve_folder(full_rel)? else {
                return Ok(None);
            };
            match self.list_folder_items(&fid)? {
                Some(items) => {
                    self.cache_folders(&fid, &items);
                    return Ok(Some((fid, items)));
                }
                None if attempt == 0 && fid != self.root_folder_id => self.evict_folder_id(&fid),
                None => return Ok(None),
            }
        }
        Ok(None)
    }

    fn create_or_get_child_folder(
        &self,
        parent_id: &str,
        name: &str,
        c: Cancel<'_>,
    ) -> Result<String> {
        let url = self.api_url("2.0/folders");
        let body = serde_json::to_vec(&json!({ "name": name, "parent": { "id": parent_id } }))
            .map_err(|e| bad_io(format!("box folder JSON: {e}"), false))?;
        let hdrs = [("Content-Type", "application/json")];
        let mut resp = self.api.send_url(&url, ("POST", &hdrs, &body), c)?;
        let st = resp.status().as_u16();
        if matches!(st, 200 | 201) {
            let item: BoxItem = read_json(&self.api, &mut resp, &url)?;
            lock(&self.state.folders)
                .insert((parent_id.to_owned(), name.to_owned()), item.id.clone());
            return Ok(item.id);
        }
        if st == 409 {
            // Box 409 bodies may omit context_info; fall back to listing the parent folder below.
            let conflicts = match read_json::<BoxErrorBody>(&self.api, &mut resp, &url) {
                Ok(body) => body.conflicts(),
                Err(_) => Vec::new(),
            };
            for cf in conflicts {
                if cf.kind == "folder" {
                    lock(&self.state.folders)
                        .insert((parent_id.to_owned(), name.to_owned()), cf.id.clone());
                    return Ok(cf.id);
                }
                if cf.kind == "file" {
                    return Err(TransferError::Collision(format!(
                        "folder '{name}' conflicts with existing file"
                    )));
                }
            }
            if let Some(items) = self.list_folder_items(parent_id)? {
                self.cache_folders(parent_id, &items);
                if let Some(it) = items.into_iter().find(|i| i.name == name) {
                    return if it.kind == "folder" {
                        Ok(it.id)
                    } else {
                        Err(TransferError::Collision(format!(
                            "folder '{name}' conflicts with existing {}",
                            it.kind
                        )))
                    };
                }
            }
            return Err(TransferError::Collision(format!("folder '{name}'")));
        }
        drain(&mut resp);
        check_ok(st, redact(&url), "box mkdir")?;
        Err(TransferError::Http(
            st,
            format!("box mkdir unexpected status {}", redact(&url)),
        ))
    }

    fn ensure_folder(&self, full_rel: &str, c: Cancel<'_>) -> Result<String> {
        let _guard = lock(&self.state.folder_create);
        for attempt in 0..2 {
            let (mut cur, mut stale) = (self.root_folder_id.clone(), false);
            for seg in full_rel.split('/').filter(|s| !s.is_empty()) {
                check_cancel(c, "box mkdir")?;
                if let Some(id) = lock(&self.state.folders)
                    .get(&(cur.clone(), seg.to_owned()))
                    .cloned()
                {
                    cur = id;
                    continue;
                }
                let Some(items) = self.list_folder_items(&cur)? else {
                    if attempt == 0 && cur != self.root_folder_id {
                        self.evict_folder_id(&cur);
                        stale = true;
                        break;
                    }
                    return Err(TransferError::NotFound(format!("box folder '{cur}'")));
                };
                self.cache_folders(&cur, &items);
                if let Some(it) = items.into_iter().find(|i| i.name == seg) {
                    if it.kind != "folder" {
                        return Err(TransferError::Collision(format!(
                            "folder '{seg}' conflicts with existing {}",
                            it.kind
                        )));
                    }
                    cur = it.id;
                } else {
                    cur = self.create_or_get_child_folder(&cur, seg, c)?;
                }
            }
            if !stale {
                return Ok(cur);
            }
        }
        Err(TransferError::NotFound(format!("box folder '{full_rel}'")))
    }

    fn find_file(&self, key: &RelPath) -> Result<Option<BoxItem>> {
        let parent = join_rel(&self.prefix, key.parent_dir());
        let Some((_, items)) = self.list_resolved_folder(&parent)? else {
            return Ok(None);
        };
        let name = key.file_name();
        Ok(items
            .into_iter()
            .find(|i| i.kind == "file" && i.name == name))
    }

    fn list_tree(&self) -> Result<Vec<EntryMeta>> {
        let Some((root_id, root_items)) = self.list_resolved_folder(&self.prefix)? else {
            lock(&self.state.known_sha1).clear();
            return Ok(Vec::new());
        };
        let mut visited = HashSet::from([root_id]);
        let mut stack = vec![(String::new(), Some(root_items), String::new())];
        let mut out = Vec::new();
        let mut fresh_sha1 = HashMap::new();
        while let Some((fid, preloaded, rel_dir)) = stack.pop() {
            let items = match preloaded {
                Some(v) => v,
                None => match self.list_folder_items(&fid)? {
                    Some(v) => {
                        self.cache_folders(&fid, &v);
                        v
                    }
                    None => continue,
                },
            };
            for it in items {
                match it.kind.as_str() {
                    "folder" => {
                        validate_single_segment(&it.name)?;
                        if visited.insert(it.id.clone()) {
                            stack.push((it.id, None, join_rel(&rel_dir, &it.name)));
                        }
                    }
                    "file" if !it.name.starts_with(STAGING_PREFIX) => {
                        validate_single_segment(&it.name)?;
                        let rel = join_rel(&rel_dir, &it.name);
                        RelPath::parse(&rel)?;
                        if let (Some(et), Some(sh)) = (&it.etag, &it.sha1) {
                            fresh_sha1.insert((it.id.clone(), et.clone()), sh.to_ascii_lowercase());
                        }
                        out.push(it.to_entry(rel));
                    }
                    _ => {}
                }
            }
        }
        *lock(&self.state.known_sha1) = fresh_sha1;
        out.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(out)
    }

    fn fetch_events_page(&self, pos: &str) -> Result<Option<BoxEventsPage>> {
        let url = format!(
            "{}?stream_position={}&stream_type=changes",
            self.api_url("2.0/events"),
            enc(pos)
        );
        let mut resp = self.api.send_url(&url, ("GET", &[], &[]), None)?;
        let st = resp.status().as_u16();
        if st == 410 {
            drain(&mut resp);
            return Ok(None);
        }
        if !(200..=299).contains(&st) {
            drain(&mut resp);
            check_ok(st, redact(&url), "box events")?;
        }
        read_json(&self.api, &mut resp, &url).map(Some)
    }

    fn poll_events(&self, start_pos: &str) -> Result<Option<(bool, String)>> {
        let mut cur = start_pos.to_owned();
        let mut seen = HashSet::from([cur.clone()]);
        let mut changed = false;
        for _ in 0..MAX_LIST_PAGES {
            let Some(page) = self.fetch_events_page(&cur)? else {
                return Ok(None);
            };
            let had_entries = !page.entries.is_empty();
            changed |= page
                .entries
                .iter()
                .any(|e| e.event_type.as_deref().is_some_and(is_relevant_box_event));
            let next = page
                .next_stream_position
                .map(StreamPos::into_string)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| bad_io("box events missing next_stream_position", true))?;
            if !had_entries || next == cur {
                return Ok(Some((changed, next)));
            }
            if !seen.insert(next.clone()) {
                return Err(bad_io("box events repeated stream_position", false));
            }
            cur = next;
        }
        Err(bad_io(
            format!("box events exceeded {MAX_LIST_PAGES} pages"),
            false,
        ))
    }

    fn content_url(&self, file_id: &str) -> String {
        self.api_url(&format!("2.0/files/{}/content", enc(file_id)))
    }

    fn open_range(&self, key: &RelPath, exp: Option<&str>) -> Result<OpenedRandom> {
        let item = self
            .find_file(key)?
            .ok_or_else(|| TransferError::NotFound(key.to_string()))?;
        self.check_sha1_drift(&item, key)?;
        let etag = item.entry_etag();
        let (exp_q, got_q) = (exp.map(quote_etag), etag.as_deref().map(quote_etag));
        check_etag(key, exp_q.as_deref(), got_q.as_deref())?;
        let source: Arc<dyn ByteSource> = if item.size == Some(0) {
            Arc::new(MemorySource::from(Vec::new()))
        } else {
            let fetcher = RedirectFetcher::new(
                self.api.clone(),
                self.content_url(&item.id),
                item.etag.clone(),
            );
            Arc::new(RangeSource {
                fetcher,
                len: item.size,
                etag: item.etag,
            })
        };
        Ok(OpenedRandom { source, etag })
    }

    fn upload_small(
        &self,
        (parent_id, name, existing_id): (&str, &str, Option<&str>),
        file: &File,
        len: u64,
        c: Cancel<'_>,
    ) -> Result<std::result::Result<(), Option<String>>> {
        let (url, attrs) = match existing_id {
            Some(id) => (
                self.upload_url(&format!("2.0/files/{}/content", enc(id))),
                json!({ "name": name }),
            ),
            None => (
                self.upload_url("2.0/files/content"),
                json!({ "name": name, "parent": { "id": parent_id } }),
            ),
        };
        let attrs_json = serde_json::to_string(&attrs)
            .map_err(|e| bad_io(format!("box attrs JSON: {e}"), false))?;
        let boundary = next_boundary();
        let safe_name = name.replace('\\', "\\\\").replace('"', "\\\"");
        let head = format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"attributes\"\r\n\
             Content-Type: application/json\r\n\r\n\
             {attrs_json}\r\n\
             --{boundary}\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"{safe_name}\"\r\n\
             Content-Type: application/octet-stream\r\n\r\n"
        )
        .into_bytes();
        let tail = format!("\r\n--{boundary}--\r\n").into_bytes();
        let total = (head.len() as u64)
            .checked_add(len)
            .and_then(|v| v.checked_add(tail.len() as u64))
            .ok_or_else(|| bad_io("multipart length overflow", false))?;
        let (ct, cl) = (
            format!("multipart/form-data; boundary={boundary}"),
            total.to_string(),
        );
        let hdrs = [
            ("Content-Type", ct.as_str()),
            ("Content-Length", cl.as_str()),
        ];
        let mut resp = send_reader(&self.upload, ("POST", &url, &hdrs), true, c, || {
            let mut f = file.try_clone().map_err(|e| io_err("clone stage", e))?;
            f.seek(SeekFrom::Start(0))
                .map_err(|e| io_err("seek stage", e))?;
            Ok(Cursor::new(head.clone())
                .chain(f.take(len))
                .chain(Cursor::new(tail.clone())))
        })?;
        let st = resp.status().as_u16();
        if st == 409 {
            return Ok(Err(conflict_file_id(&self.upload, &mut resp, &url)));
        }
        if !(200..=299).contains(&st) {
            drain(&mut resp);
            check_ok(st, redact(&url), "box upload")?;
        }
        let body: BoxFilesResponse = read_json(&self.upload, &mut resp, &url)?;
        let up = body
            .entries
            .first()
            .ok_or_else(|| bad_io(format!("{name}: box upload returned empty entries"), true))?;
        verify_uploaded_meta(name, up, len, None, file)?;
        Ok(Ok(()))
    }

    fn upload_chunked(
        &self,
        (parent_id, name, existing_id): (&str, &str, Option<&str>),
        file: &File,
        len: u64,
        c: Cancel<'_>,
    ) -> Result<std::result::Result<(), Option<String>>> {
        let (create_url, payload) = match existing_id {
            Some(id) => (
                self.upload_url(&format!("2.0/files/{}/upload_sessions", enc(id))),
                json!({ "file_size": len, "file_name": name }),
            ),
            None => (
                self.upload_url("2.0/files/upload_sessions"),
                json!({ "folder_id": parent_id, "file_size": len, "file_name": name }),
            ),
        };
        let req_body = serde_json::to_vec(&payload)
            .map_err(|e| bad_io(format!("box session JSON: {e}"), false))?;
        let jhdr = [("Content-Type", "application/json")];
        let mut resp = self
            .upload
            .send_url(&create_url, ("POST", &jhdr, &req_body), c)?;
        let st = resp.status().as_u16();
        if st == 409 {
            return Ok(Err(conflict_file_id(&self.upload, &mut resp, &create_url)));
        }
        if !(200..=299).contains(&st) {
            drain(&mut resp);
            check_ok(st, redact(&create_url), "box create upload_session")?;
        }
        let sess: BoxUploadSession = read_json(&self.upload, &mut resp, &create_url)?;
        if sess.id.is_empty() {
            return Err(bad_io("box upload_session returned empty id", true));
        }
        let default_base = self.upload_url(&format!("2.0/files/upload_sessions/{}", enc(&sess.id)));
        let eps = sess.session_endpoints;
        let raw_abort = eps
            .as_ref()
            .and_then(|e| e.abort.clone())
            .unwrap_or_else(|| default_base.clone());
        let abort_check = self.upload.check_origin(&raw_abort);
        let abort_url = if abort_check.is_ok() {
            raw_abort
        } else {
            default_base.clone()
        };
        let mut guard = AbortGuard::new(&self.upload, abort_url, true);
        abort_check?;
        if sess.part_size == 0 {
            return Err(bad_io("box upload_session returned part_size 0", false));
        }
        let part_url = eps
            .as_ref()
            .and_then(|e| e.upload_part.clone())
            .unwrap_or_else(|| default_base.clone());
        let commit_url = eps
            .as_ref()
            .and_then(|e| e.commit.clone())
            .unwrap_or_else(|| format!("{default_base}/commit"));
        self.upload.check_origin(&part_url)?;
        self.upload.check_origin(&commit_url)?;

        let (mut whole, mut parts, mut off) = (Sha1::new(), Vec::new(), 0u64);
        while off < len {
            check_cancel(c, "box upload part")?;
            let plen = (len - off).min(sess.part_size);
            let part_digest = hash_file_slice(file, off, plen, Some(&mut whole))?.finalize();
            let digest_hdr = format!("sha={}", BASE64.encode(part_digest));
            let range_hdr = format!("bytes {off}-{}/{len}", off + plen - 1);
            let cl = plen.to_string();
            let hdrs = [
                ("Content-Type", "application/octet-stream"),
                ("Content-Length", cl.as_str()),
                ("Content-Range", range_hdr.as_str()),
                ("Digest", digest_hdr.as_str()),
            ];
            let mut pr = send_file_slice(
                &self.upload,
                ("PUT", &part_url, &hdrs),
                true,
                (file, off, plen),
                c,
            )?;
            let pst = pr.status().as_u16();
            if pst == 409 {
                return Ok(Err(conflict_file_id(&self.upload, &mut pr, &part_url)));
            }
            if !(200..=299).contains(&pst) {
                drain(&mut pr);
                check_ok(pst, redact(&part_url), "box upload part")?;
            }
            let parsed: BoxPartResponse = read_json(&self.upload, &mut pr, &part_url)?;
            let p = &parsed.part;
            if p.part_id.is_empty() || p.offset != off || p.size != plen {
                return Err(bad_io(
                    format!(
                        "box upload part ack mismatch: expected {off}+{plen}, got {}+{}",
                        p.offset, p.size
                    ),
                    true,
                ));
            }
            if let Some(remote_sha1) = &p.sha1 {
                let local_sha1 = hex_lower(&part_digest);
                if !local_sha1.eq_ignore_ascii_case(remote_sha1) {
                    return Err(TransferError::DigestMismatch(format!(
                        "{name}: box part sha1 expected {local_sha1}, got {remote_sha1}"
                    )));
                }
            }
            parts.push(parsed.part);
            off += plen;
        }

        let whole_bytes = whole.finalize();
        let whole_hex = hex_lower(&whole_bytes);
        let digest_hdr = format!("sha={}", BASE64.encode(whole_bytes));
        let commit_body = serde_json::to_vec(&json!({ "parts": parts }))
            .map_err(|e| bad_io(format!("box commit JSON: {e}"), false))?;
        let hdrs = [
            ("Content-Type", "application/json"),
            ("Digest", digest_hdr.as_str()),
        ];
        for attempt in 0..=MAX_COMMIT_RETRIES {
            let mut cr = self
                .upload
                .send_url(&commit_url, ("POST", &hdrs, &commit_body), c)?;
            let cst = cr.status().as_u16();
            if matches!(cst, 200 | 201) {
                let body: BoxFilesResponse = read_json(&self.upload, &mut cr, &commit_url)?;
                let up = body.entries.first().ok_or_else(|| {
                    bad_io(format!("{name}: box commit returned empty entries"), true)
                })?;
                verify_uploaded_meta(name, up, len, Some(&whole_hex), file)?;
                guard.disarm();
                return Ok(Ok(()));
            }
            if cst == 202 && attempt < MAX_COMMIT_RETRIES {
                let wait = hdr(cr.headers(), "retry-after")
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .map_or(Duration::from_millis(100), |s| {
                        Duration::from_secs(s.min(5))
                    });
                drain(&mut cr);
                sleep_cancellable(wait, c);
                continue;
            }
            if cst == 409 {
                return Ok(Err(conflict_file_id(&self.upload, &mut cr, &commit_url)));
            }
            drain(&mut cr);
            return Err(TransferError::Http(
                cst,
                format!("box commit {}", redact(&commit_url)),
            ));
        }
        Err(TransferError::Http(
            202,
            format!("box commit pending {}", redact(&commit_url)),
        ))
    }

    fn upload_file(
        &self,
        target: (&str, &str, Option<&str>),
        file: &File,
        len: u64,
        c: Cancel<'_>,
    ) -> Result<std::result::Result<(), Option<String>>> {
        if len > 0 && len >= self.chunk_threshold {
            self.upload_chunked(target, file, len, c)
        } else {
            self.upload_small(target, file, len, c)
        }
    }

    fn commit_staged(&self, a: CommitArgs<'_>) -> Result<CommitOutcome> {
        let (file, key, len, c) = (a.file, a.key, a.len, a.cancel);
        let clash = || Err(TransferError::Collision(key.to_string()));
        let parent_rel = join_rel(&self.prefix, key.parent_dir());
        match a.col {
            CollisionPolicy::Fail => {
                if self.find_file(key)?.is_some() {
                    return clash();
                }
                let pid = self.ensure_folder(&parent_rel, c)?;
                match self.upload_file((&pid, key.file_name(), None), file, len, c)? {
                    Ok(()) => Ok(CommitOutcome::Committed(key.clone(), len)),
                    Err(_) => clash(),
                }
            }
            CollisionPolicy::SkipIfSameHash => {
                if let Some(ex) = self.find_file(key)? {
                    if ex.size.is_some_and(|s| s != len) {
                        return clash();
                    }
                    if let Some(remote_sha1) = &ex.sha1 {
                        let local = sha1_file_hex(file, len)?;
                        if !local.eq_ignore_ascii_case(remote_sha1) {
                            return clash();
                        }
                    }
                    let mut s = self.open_stream(key)?;
                    let got = hash_reader(&mut s.reader).map_err(|e| io_err("hash", e))?;
                    return if got == (a.hash, len) {
                        Ok(CommitOutcome::SkippedSameHash(key.clone()))
                    } else {
                        clash()
                    };
                }
                let pid = self.ensure_folder(&parent_rel, c)?;
                match self.upload_file((&pid, key.file_name(), None), file, len, c)? {
                    Ok(()) => Ok(CommitOutcome::Committed(key.clone(), len)),
                    Err(_) => clash(),
                }
            }
            CollisionPolicy::Overwrite => {
                let existing = self.find_file(key)?.map(|i| i.id);
                let pid = self.ensure_folder(&parent_rel, c)?;
                let tgt = (&*pid, key.file_name(), existing.as_deref());
                match self.upload_file(tgt, file, len, c)? {
                    Ok(()) => Ok(CommitOutcome::Committed(key.clone(), len)),
                    Err(cid) if existing.is_none() => {
                        let id = match cid {
                            Some(id) => Some(id),
                            None => self.find_file(key)?.map(|i| i.id),
                        };
                        let Some(id) = id else { return clash() };
                        match self.upload_file((&pid, key.file_name(), Some(&id)), file, len, c)? {
                            Ok(()) => Ok(CommitOutcome::Committed(key.clone(), len)),
                            Err(_) => clash(),
                        }
                    }
                    Err(_) => clash(),
                }
            }
            CollisionPolicy::AutoSuffix => {
                let pid = self.ensure_folder(&parent_rel, c)?;
                let mut taken: HashSet<String> = self
                    .list_folder_items(&pid)?
                    .into_iter()
                    .flatten()
                    .map(|i| i.name)
                    .collect();
                for n in 0..=MAX_COLLISION_SUFFIX {
                    let cand = if n == 0 {
                        key.clone()
                    } else {
                        key.with_numeric_suffix(n)?
                    };
                    if !taken.contains(cand.file_name()) {
                        if self
                            .upload_file((&pid, cand.file_name(), None), file, len, c)?
                            .is_ok()
                        {
                            return Ok(CommitOutcome::Committed(cand, len));
                        }
                        taken.insert(cand.file_name().to_owned());
                    }
                }
                clash()
            }
        }
    }
}

impl SourceEndpoint for BoxEndpoint {
    fn uri(&self) -> &EndpointUri {
        &self.uri
    }
    fn concurrency(&self) -> usize {
        self.api.opts.concurrency.clamp(1, MAX_CONCURRENCY)
    }
    fn list(&self, if_none_match: Option<&str>) -> Result<ListingResult> {
        if let Some(pos) = if_none_match.and_then(|s| s.strip_prefix(BOX_STREAM_PREFIX))
            && let Some((changed, next_pos)) = self.poll_events(pos)?
        {
            if !changed {
                return Ok(ListingResult::NotModified);
            }
            lock(&self.state.folders).clear();
            let entries = self.list_tree()?;
            return Ok(ListingResult::Entries {
                entries,
                etag: Some(format!("{BOX_STREAM_PREFIX}{next_pos}")),
            });
        }
        // Snapshot stream_position before walking folders so concurrent writes are never missed.
        let etag = self
            .fetch_events_page("now")?
            .and_then(|p| p.next_stream_position)
            .map(StreamPos::into_string)
            .filter(|s| !s.is_empty())
            .map(|p| format!("{BOX_STREAM_PREFIX}{p}"));
        let entries = self.list_tree()?;
        Ok(ListingResult::Entries { entries, etag })
    }
    fn probe(&self) -> Result<()> {
        let fid = if self.prefix.is_empty() {
            self.root_folder_id.clone()
        } else {
            self.resolve_folder(&self.prefix)?
                .ok_or_else(|| TransferError::NotFound(self.uri.to_string()))?
        };
        self.probe_folder_page(&fid)
    }
    fn stat(&self, key: &RelPath) -> Result<Option<EntryMeta>> {
        let Some(item) = self.find_file(key)? else {
            return Ok(None);
        };
        self.record_sha1(&item);
        Ok(Some(item.to_entry(key.to_string())))
    }
    fn open_stream(&self, key: &RelPath) -> Result<OpenedStream> {
        let item = self
            .find_file(key)?
            .ok_or_else(|| TransferError::NotFound(key.to_string()))?;
        self.check_sha1_drift(&item, key)?;
        let url = self.content_url(&item.id);
        let hdrs: Vec<_> = item.etag.iter().map(|e| ("If-Match", e.as_str())).collect();
        let mut resp = get_download(&self.api, &url, &hdrs)?;
        check_stream_200(&mut resp, key, &url, "box GET")?;
        let resp_etag = hdr(resp.headers(), "etag").map(str::to_owned);
        if let (Some(exp), Some(got)) = (&item.etag, &resp_etag)
            && quote_etag(exp) != quote_etag(got)
        {
            drain(&mut resp);
            return Err(TransferError::EtagChanged(format!("{key}: {exp} -> {got}")));
        }
        let mut meta = item.to_entry(key.to_string());
        let cl = content_len(resp.headers());
        if let (Some(exp), Some(got)) = (meta.size_bytes, cl)
            && exp != got
        {
            drain(&mut resp);
            return Err(TransferError::SizeMismatch(format!(
                "{key}: expected {exp}B, got Content-Length {got}B"
            )));
        }
        meta.size_bytes = meta.size_bytes.or(cl);
        meta.etag = meta.etag.or(resp_etag);
        let raw: Box<dyn Read + Send> = Box::new(resp.into_body().into_reader());
        let reader: Box<dyn Read + Send> = match item.sha1 {
            Some(sh) => Box::new(DigestReader::<Sha1>::new(raw, sh, "sha1", key.to_string())),
            None => raw,
        };
        Ok(OpenedStream { reader, meta })
    }
    fn open_random(&self, key: &RelPath) -> Result<Arc<dyn ByteSource>> {
        Ok(self.open_range(key, None)?.source)
    }
    fn open_random_checked(&self, key: &RelPath, et: Option<&str>) -> Result<OpenedRandom> {
        self.open_range(key, et)
    }
    fn remove(&self, key: &RelPath) -> Result<()> {
        let item = self
            .find_file(key)?
            .ok_or_else(|| TransferError::NotFound(key.to_string()))?;
        let url = self.api_url(&format!("2.0/files/{}", enc(&item.id)));
        let mut resp = self.api.send_url(&url, ("DELETE", &[], &[]), None)?;
        let st = resp.status().as_u16();
        drain(&mut resp);
        check_ok(st, redact(&url), "box DELETE")
    }
}

impl DestEndpoint for BoxEndpoint {
    fn uri(&self) -> &EndpointUri {
        &self.uri
    }
    fn concurrency(&self) -> usize {
        self.api.opts.concurrency.clamp(1, MAX_CONCURRENCY)
    }
    fn stat(&self, key: &RelPath) -> Result<Option<EntryMeta>> {
        SourceEndpoint::stat(self, key)
    }
    fn open_staged(&self, hint_key: &RelPath) -> Result<Box<dyn StagedSink>> {
        self.open_staged_with(hint_key, false, None)
    }
    fn open_staged_with(
        &self,
        _hint_key: &RelPath,
        _key_final: bool,
        cancel: Option<&CancellationToken>,
    ) -> Result<Box<dyn StagedSink>> {
        let ep = self.clone();
        Ok(Box::new(DriveSink::open("box stage", cancel, move |a| {
            ep.commit_staged(a)
        })?))
    }
}

fn next_boundary() -> String {
    let (pid, seq) = (
        std::process::id(),
        BOUNDARY_SEQ.fetch_add(1, Ordering::Relaxed),
    );
    let nonce = RandomState::new().hash_one((pid, seq));
    format!("mudroom-box-{pid}-{seq}-{nonce:016x}")
}

fn conflict_file_id(
    http: &CloudHttp,
    resp: &mut ureq::http::Response<ureq::Body>,
    url: &str,
) -> Option<String> {
    read_json::<BoxErrorBody>(http, resp, url)
        .ok()?
        .conflicts()
        .into_iter()
        .find(|c| c.kind == "file")
        .map(|c| c.id)
}

fn sha1_file_hex(file: &File, len: u64) -> Result<String> {
    Ok(hex_lower(
        &hash_file_slice::<Sha1>(file, 0, len, None)?.finalize(),
    ))
}

fn verify_uploaded_meta(
    name: &str,
    up: &BoxUploadedFile,
    len: u64,
    known_sha1: Option<&str>,
    file: &File,
) -> Result<()> {
    if up.id.as_deref().is_none_or(str::is_empty) {
        return Err(bad_io(
            format!("{name}: box upload response missing id"),
            true,
        ));
    }
    if let Some(sz) = up.size
        && sz != len
    {
        return Err(TransferError::SizeMismatch(format!(
            "{name}: expected {len}, box reported {sz}"
        )));
    }
    if let Some(remote) = &up.sha1 {
        let owned;
        let local = match known_sha1 {
            Some(s) => s,
            None => {
                owned = sha1_file_hex(file, len)?;
                &owned
            }
        };
        if !local.eq_ignore_ascii_case(remote) {
            return Err(TransferError::DigestMismatch(format!(
                "{name}: box sha1 expected {local}, got {remote}"
            )));
        }
    }
    Ok(())
}

fn is_relevant_box_event(event_type: &str) -> bool {
    event_type.starts_with("ITEM_")
        && !matches!(
            event_type,
            "ITEM_DOWNLOAD"
                | "ITEM_PREVIEW"
                | "ITEM_OPEN"
                | "ITEM_SHARED"
                | "ITEM_SHARED_CREATE"
                | "ITEM_SHARED_UPDATE"
                | "ITEM_SHARED_UNSHARE"
                | "ITEM_SYNC"
                | "ITEM_UNSYNC"
        )
}
