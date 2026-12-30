//! Dropbox API v2 (`dropbox://`) adapter over the shared origin-pinned cloud HTTP layer.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex};

use libimg_io::{ByteSource, CancellationToken, MemorySource};
use mudroom_core::{
    AssetId, DropboxConfig, EndpointScheme, EndpointUri, EntryMeta, MAX_CONCURRENCY, RelPath,
    Result, TransferError,
};
use serde::Deserialize;
use serde_json::{Value, json};
use ureq::{Body, http::HeaderMap, http::Response};

use super::auth::{CloudAuth, Env, Kv, OAuth2Defaults, TokenProvider, bad_cfg, env_opt, env_var};
use super::{
    Cancel, CloudHttp, CloudOptions, MAX_LIST_PAGES, SpoolSink, SpoolUploader, TargetLocks, bad_io,
    check_cancel, check_range_total, read_json, rfc3339_ns,
};
use crate::http::{
    RangeFetcher, RangeSource, check_etag, check_ok, content_len, drain, hdr, read_bounded,
};
use crate::{
    DestEndpoint, ListingResult, OpenedRandom, OpenedStream, STAGING_PREFIX, SourceEndpoint,
    StagedSink, io_err, lock,
};

const DEFAULT_API_ENDPOINT: &str = "https://api.dropboxapi.com";
const DEFAULT_CONTENT_ENDPOINT: &str = "https://content.dropboxapi.com";
const DEFAULT_NOTIFY_ENDPOINT: &str = "https://notify.dropboxapi.com";
const LONGPOLL_MIN_SECS: u64 = 30;
const LONGPOLL_MAX_SECS: u64 = 480;
const LONGPOLL_MARGIN_SECS: u64 = 90;

/// Default OAuth2 refresh env-var names and token endpoint for Dropbox.
pub const DROPBOX_OAUTH_DEFAULTS: OAuth2Defaults = OAuth2Defaults {
    token_url: Some("https://api.dropboxapi.com/oauth2/token"),
    client_id_env: "MUDROOM_DROPBOX_CLIENT_ID",
    client_secret_env: "MUDROOM_DROPBOX_CLIENT_SECRET",
    refresh_token_env: "MUDROOM_DROPBOX_REFRESH_TOKEN",
    scope: None,
};

/// Encode JSON as Dropbox HTTP-header-safe ASCII, escaping `>= U+007F` as `\uXXXX`
/// (with UTF-16 surrogate pairs for non-BMP scalar values).
pub fn encode_header_json(v: &Value) -> Result<String> {
    let raw =
        serde_json::to_string(v).map_err(|e| bad_io(format!("dropbox JSON encode: {e}"), false))?;
    let mut out = String::with_capacity(raw.len());
    let mut buf = [0u16; 2];
    for ch in raw.chars() {
        if (ch as u32) >= 0x7f {
            for unit in ch.encode_utf16(&mut buf) {
                let _ = write!(out, "\\u{unit:04x}");
            }
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

#[derive(Deserialize)]
struct DbEntry {
    #[serde(rename = ".tag", default)]
    tag: String,
    path_lower: Option<String>,
    path_display: Option<String>,
    rev: Option<String>,
    size: Option<u64>,
    server_modified: Option<String>,
}
impl DbEntry {
    fn to_meta(&self, key: String) -> EntryMeta {
        EntryMeta {
            key,
            size_bytes: self.size,
            mtime_ns: self.server_modified.as_deref().and_then(rfc3339_ns),
            etag: self.rev.clone().filter(|r| !r.is_empty()),
            blake3: None,
        }
    }
}

#[derive(Deserialize)]
struct ListFolderResp {
    #[serde(default)]
    entries: Vec<DbEntry>,
    cursor: String,
    has_more: bool,
}
#[derive(Deserialize)]
struct LongpollResp {
    changes: bool,
}
#[derive(Deserialize)]
struct SessionStartResp {
    session_id: String,
}
#[derive(Deserialize)]
struct DbErrorBody {
    error_summary: Option<String>,
    error: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DbErrorKind {
    NotFound,
    Conflict,
    Reset,
    Other,
}

fn tag_of<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k)?.get(".tag")?.as_str()
}

fn classify_409(resp: &mut Response<Body>, ctx: &str) -> (DbErrorKind, String) {
    let Ok(raw) = read_bounded(&mut resp.body_mut().as_reader(), 64 * 1024, ctx) else {
        return (DbErrorKind::Other, String::new());
    };
    let Ok(body) = serde_json::from_slice::<DbErrorBody>(&raw) else {
        return (DbErrorKind::Other, String::new());
    };
    let summary = body.error_summary.unwrap_or_default();
    let kind = if let Some(err) = &body.error {
        if err.get(".tag").and_then(Value::as_str) == Some("reset") {
            DbErrorKind::Reset
        } else if tag_of(err, "path") == Some("not_found")
            || tag_of(err, "path_lookup") == Some("not_found")
        {
            DbErrorKind::NotFound
        } else if tag_of(err, "path") == Some("conflict")
            || err.get("path").and_then(|p| tag_of(p, "reason")) == Some("conflict")
        {
            DbErrorKind::Conflict
        } else {
            classify_summary(&summary)
        }
    } else {
        classify_summary(&summary)
    };
    (kind, summary)
}

fn classify_summary(s: &str) -> DbErrorKind {
    if s.starts_with("reset") {
        DbErrorKind::Reset
    } else if s.starts_with("path/not_found") || s.starts_with("path_lookup/not_found") {
        DbErrorKind::NotFound
    } else if s.starts_with("path/conflict") {
        DbErrorKind::Conflict
    } else {
        DbErrorKind::Other
    }
}

struct DropboxSnapshot {
    cursor: String,
    /// Keyed by lowercased relative path (Dropbox paths are case-insensitive).
    entries: BTreeMap<String, EntryMeta>,
}
impl DropboxSnapshot {
    fn sorted_entries(&self) -> Vec<EntryMeta> {
        let mut out: Vec<_> = self.entries.values().cloned().collect();
        out.sort_by(|a, b| a.key.cmp(&b.key));
        out
    }
}

#[derive(Default)]
struct DropboxState {
    snapshot: Mutex<Option<DropboxSnapshot>>,
    targets: TargetLocks,
}

/// Dropbox API v2 [`SourceEndpoint`] and [`DestEndpoint`] (Bearer or OAuth2 refresh).
#[derive(Clone)]
pub struct DropboxEndpoint {
    uri: EndpointUri,
    /// `""` for root, `"/Photos/2026"` otherwise.
    prefix: String,
    prefix_lower_segs: Arc<[String]>,
    api: CloudHttp,
    content: CloudHttp,
    /// Structurally unauthenticated (`CloudAuth::Anonymous`) for `list_folder/longpoll`.
    notify: CloudHttp,
    state: Arc<DropboxState>,
}

impl DropboxEndpoint {
    pub fn new(uri: EndpointUri, cfg: &DropboxConfig, opts: CloudOptions) -> Result<Self> {
        Self::from_lookup(uri, cfg, opts, &env_var)
    }
    pub fn from_lookup(
        uri: EndpointUri,
        cfg: &DropboxConfig,
        opts: CloudOptions,
        g: Env<'_>,
    ) -> Result<Self> {
        cfg.validate()?;
        let mut resolved = cfg.clone();
        if resolved.endpoint.is_none() {
            resolved.endpoint = env_opt(g, "MUDROOM_DROPBOX_ENDPOINT");
        }
        if resolved.content_endpoint.is_none() {
            resolved.content_endpoint = env_opt(g, "MUDROOM_DROPBOX_CONTENT_ENDPOINT");
        }
        if resolved.notify_endpoint.is_none() {
            resolved.notify_endpoint = env_opt(g, "MUDROOM_DROPBOX_NOTIFY_ENDPOINT");
        }
        if resolved.oauth.token_url.is_none() {
            resolved.oauth.token_url = env_opt(g, "MUDROOM_DROPBOX_TOKEN_URL");
        }
        let tok = TokenProvider::from_lookup(
            &resolved.token_env,
            &resolved.oauth,
            DROPBOX_OAUTH_DEFAULTS,
            opts.timeout,
            g,
        )?
        .ok_or_else(|| {
            bad_cfg(format!(
                "Dropbox auth missing: set '{}' or OAuth2 env",
                resolved.token_env
            ))
        })?;
        Self::with_token(uri, &resolved, opts, tok)
    }
    /// When `cfg.endpoint` is set without explicit `content_endpoint`/`notify_endpoint`,
    /// both inherit it so credentials never leak to production Dropbox hosts.
    pub fn with_token(
        uri: EndpointUri,
        cfg: &DropboxConfig,
        opts: CloudOptions,
        tok: TokenProvider,
    ) -> Result<Self> {
        cfg.validate()?;
        if uri.scheme() != EndpointScheme::Dropbox {
            return Err(TransferError::InvalidUri(format!("not dropbox://: {uri}")));
        }
        let loc = uri.cloud_location()?;
        let prefix = if loc.prefix.is_empty() {
            String::new()
        } else {
            format!("/{}", loc.prefix)
        };
        let prefix_lower_segs: Vec<String> = loc
            .prefix
            .split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_lowercase)
            .collect();
        let custom = cfg.endpoint.as_deref();
        let api_base = custom.unwrap_or(DEFAULT_API_ENDPOINT);
        let content_base = cfg
            .content_endpoint
            .as_deref()
            .or(custom)
            .unwrap_or(DEFAULT_CONTENT_ENDPOINT);
        let notify_base = cfg
            .notify_endpoint
            .as_deref()
            .or(custom)
            .unwrap_or(DEFAULT_NOTIFY_ENDPOINT);
        let auth = CloudAuth::Bearer(tok);
        // Dropbox recommends a client read timeout of at least `timeout + 90s` for longpoll.
        let mut notify_opts = opts;
        notify_opts.timeout = opts.timeout.max(std::time::Duration::from_secs(
            LONGPOLL_MAX_SECS + LONGPOLL_MARGIN_SECS,
        ));
        Ok(Self {
            uri,
            prefix,
            prefix_lower_segs: prefix_lower_segs.into(),
            api: CloudHttp::new(api_base, auth.clone(), opts)?,
            content: CloudHttp::new(content_base, auth, opts)?,
            notify: CloudHttp::new(notify_base, CloudAuth::Anonymous, notify_opts)?,
            state: Arc::new(DropboxState::default()),
        })
    }

    fn full_path(&self, key: &RelPath) -> String {
        format!("{}/{}", self.prefix, key.as_str())
    }

    /// Map `path_display`/`path_lower` to `(rel_lower, RelPath)` by segment (safe under
    /// Unicode case-folding, and preserves interior empty segments so `RelPath` rejects `//`).
    fn rel_path(&self, e: &DbEntry) -> Result<Option<(String, RelPath)>> {
        let display = e
            .path_display
            .as_deref()
            .or(e.path_lower.as_deref())
            .ok_or_else(|| bad_io("dropbox entry missing path_display/path_lower", false))?;
        let lower_owned;
        let lower = match e.path_lower.as_deref() {
            Some(l) => l,
            None => {
                lower_owned = display.to_lowercase();
                &lower_owned
            }
        };
        let (Some(d_raw), Some(l_raw)) = (display.strip_prefix('/'), lower.strip_prefix('/'))
        else {
            return Err(TransferError::PathTraversal(format!(
                "non-absolute dropbox path '{display}'"
            )));
        };
        let d_segs: Vec<&str> = d_raw.split('/').collect();
        let l_segs: Vec<&str> = l_raw.split('/').collect();
        let p = self.prefix_lower_segs.len();
        if d_segs.len() != l_segs.len() || l_segs.len() <= p {
            return Ok(None);
        }
        if !l_segs[..p]
            .iter()
            .zip(self.prefix_lower_segs.iter())
            .all(|(a, b)| *a == b)
        {
            return Ok(None);
        }
        let rel = RelPath::parse(&d_segs[p..].join("/"))?;
        Ok(Some((l_segs[p..].join("/"), rel)))
    }

    fn rpc(&self, rel: &str, body: &Value) -> Result<(String, Response<Body>)> {
        let p = self.api.path(rel);
        let bytes = serde_json::to_vec(body)
            .map_err(|e| bad_io(format!("dropbox JSON encode: {e}"), false))?;
        let h = [("Content-Type", "application/json")];
        let r = self.api.send(("POST", &p, &[], &h, &bytes), None)?;
        Ok((self.api.label(&p), r))
    }

    fn content_upload(
        &self,
        rel: &str,
        arg: &Value,
        data: &[u8],
        c: Cancel<'_>,
    ) -> Result<(String, Response<Body>)> {
        let p = self.content.path(rel);
        let arg_hdr = encode_header_json(arg)?;
        let h = [
            ("Content-Type", "application/octet-stream"),
            ("Dropbox-API-Arg", arg_hdr.as_str()),
        ];
        let r = self.content.send(("POST", &p, &[], &h, data), c)?;
        Ok((self.content.label(&p), r))
    }

    /// Call `/2/files/list_folder/longpoll` (unauthenticated per Dropbox API v2;
    /// `timeout_secs` must be in `30..=480`).
    /// Returns `true` if changes are available (or if the cursor was reset).
    pub fn longpoll(&self, cursor: &str, timeout_secs: u64) -> Result<bool> {
        if !(LONGPOLL_MIN_SECS..=LONGPOLL_MAX_SECS).contains(&timeout_secs) {
            return Err(bad_cfg(format!(
                "dropbox longpoll timeout_secs must be in {LONGPOLL_MIN_SECS}..={LONGPOLL_MAX_SECS}"
            )));
        }
        let p = self.notify.path("2/files/list_folder/longpoll");
        let bytes = serde_json::to_vec(&json!({ "cursor": cursor, "timeout": timeout_secs }))
            .map_err(|e| bad_io(format!("dropbox JSON encode: {e}"), false))?;
        let h = [("Content-Type", "application/json")];
        let mut r = self.notify.send(("POST", &p, &[], &h, &bytes), None)?;
        let st = r.status().as_u16();
        if st == 409 {
            let (kind, sum) = classify_409(&mut r, "dropbox longpoll");
            if kind == DbErrorKind::Reset {
                return Ok(true);
            }
            return Err(TransferError::Http(409, format!("longpoll: {sum}")));
        }
        check_ok(st, &self.notify.label(&p), "list_folder/longpoll")?;
        Ok(read_json::<LongpollResp>(&self.notify, &mut r, "dropbox longpoll")?.changes)
    }

    fn drain_continue(
        &self,
        mut cursor: String,
        mut seen: HashSet<String>,
        out: &mut Vec<DbEntry>,
    ) -> Result<ContinueOutcome> {
        for _ in 0..MAX_LIST_PAGES {
            let (lbl, mut r) =
                self.rpc("2/files/list_folder/continue", &json!({ "cursor": cursor }))?;
            let st = r.status().as_u16();
            if st == 409 {
                let (kind, sum) = classify_409(&mut r, "dropbox list_folder/continue");
                return match kind {
                    DbErrorKind::Reset => Ok(ContinueOutcome::Reset),
                    DbErrorKind::NotFound => Ok(ContinueOutcome::NotFound),
                    _ => Err(TransferError::Http(
                        409,
                        format!("list_folder/continue: {sum}"),
                    )),
                };
            }
            check_ok(st, &lbl, "list_folder/continue")?;
            let page: ListFolderResp =
                read_json(&self.api, &mut r, "dropbox list_folder/continue")?;
            if page.cursor.is_empty() {
                return Err(bad_io("dropbox list_folder/continue empty cursor", false));
            }
            out.extend(page.entries);
            if !page.has_more {
                return Ok(ContinueOutcome::Done(page.cursor));
            }
            if !seen.insert(page.cursor.clone()) {
                return Err(bad_io(
                    "dropbox list_folder/continue repeated cursor",
                    false,
                ));
            }
            cursor = page.cursor;
        }
        Err(bad_io("dropbox list_folder exceeded page limit", false))
    }

    fn full_list(&self) -> Result<ListingResult> {
        let (lbl, mut r) = self.rpc(
            "2/files/list_folder",
            &json!({
                "path": self.prefix,
                "recursive": true,
                "include_deleted": false,
                "include_non_downloadable_files": false,
            }),
        )?;
        let st = r.status().as_u16();
        let empty = || {
            *lock(&self.state.snapshot) = None;
            Ok(ListingResult::Entries {
                entries: Vec::new(),
                etag: None,
            })
        };
        if st == 409 {
            let (kind, sum) = classify_409(&mut r, "dropbox list_folder");
            if kind == DbErrorKind::NotFound {
                return empty();
            }
            return Err(TransferError::Http(409, format!("list_folder: {sum}")));
        }
        check_ok(st, &lbl, "list_folder")?;
        let first: ListFolderResp = read_json(&self.api, &mut r, "dropbox list_folder")?;
        if first.cursor.is_empty() {
            return Err(bad_io("dropbox list_folder empty cursor", false));
        }
        let mut raw = first.entries;
        let cursor = if first.has_more {
            let mut seen = HashSet::new();
            seen.insert(first.cursor.clone());
            match self.drain_continue(first.cursor, seen, &mut raw)? {
                ContinueOutcome::Done(c) => c,
                ContinueOutcome::NotFound => return empty(),
                ContinueOutcome::Reset => {
                    return Err(bad_io("dropbox cursor reset during list_folder", true));
                }
            }
        } else {
            first.cursor
        };
        let mut snap = DropboxSnapshot {
            cursor: cursor.clone(),
            entries: BTreeMap::new(),
        };
        self.apply_entries(&mut snap.entries, &raw)?;
        let entries = snap.sorted_entries();
        *lock(&self.state.snapshot) = Some(snap);
        Ok(ListingResult::Entries {
            entries,
            etag: Some(cursor),
        })
    }

    fn apply_entries(
        &self,
        map: &mut BTreeMap<String, EntryMeta>,
        items: &[DbEntry],
    ) -> Result<()> {
        for e in items {
            match e.tag.as_str() {
                "file" => {
                    if let Some((low, rel)) = self.rel_path(e)?
                        && !rel.file_name().starts_with(STAGING_PREFIX)
                    {
                        map.insert(low, e.to_meta(rel.to_string()));
                    }
                }
                "deleted" => {
                    if let Some((low, _)) = self.rel_path(e)? {
                        map.remove(&low);
                        let pfx = format!("{low}/");
                        map.retain(|k, _| !k.starts_with(&pfx));
                    } else if let Some(pl) = e.path_lower.as_deref()
                        && !self.prefix.is_empty()
                        && pl == format!("/{}", self.prefix_lower_segs.join("/"))
                    {
                        map.clear();
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn open_range(&self, key: &RelPath, exp: Option<&str>) -> Result<OpenedRandom> {
        let meta = SourceEndpoint::stat(self, key)?
            .ok_or_else(|| TransferError::NotFound(format!("{}/{key}", self.uri)))?;
        check_etag(key, exp, meta.etag.as_deref())?;
        let rev = meta.etag.or_else(|| exp.map(str::to_owned));
        if meta.size_bytes == Some(0) {
            return Ok(OpenedRandom {
                source: Arc::new(MemorySource::from(Vec::new())),
                etag: rev,
            });
        }
        let arg_hdr = encode_header_json(&json!({ "path": self.full_path(key) }))?;
        let fetcher = DropboxFetcher {
            content: self.content.clone(),
            path: self.content.path("2/files/download"),
            label: format!("{}/{key}", self.uri),
            arg_hdr,
            len: meta.size_bytes,
            rev: rev.clone(),
        };
        // Pass etag=None so RangeSource does not emit a synthetic If-Match; rev is verified
        // fail-closed against Dropbox-API-Result inside DropboxFetcher::get_range.
        Ok(OpenedRandom {
            source: Arc::new(RangeSource {
                fetcher,
                len: meta.size_bytes,
                etag: None,
            }),
            etag: rev,
        })
    }
}

struct DropboxFetcher {
    content: CloudHttp,
    path: String,
    label: String,
    arg_hdr: String,
    len: Option<u64>,
    rev: Option<String>,
}
impl RangeFetcher for DropboxFetcher {
    fn get_range(&self, hdrs: &[Kv<'_>]) -> Result<Response<Body>> {
        let mut all = Vec::with_capacity(hdrs.len() + 1);
        all.push(("Dropbox-API-Arg", self.arg_hdr.as_str()));
        all.extend_from_slice(hdrs);
        let r = self
            .content
            .send(("GET", &self.path, &[], &all, &[]), None)?;
        let st = r.status().as_u16();
        if matches!(st, 206 | 416) {
            check_range_total(r.headers(), self.len, &self.label)?;
        }
        if st == 206
            && let Some(exp) = &self.rev
        {
            match extract_dropbox_rev(r.headers())? {
                Some(got) if got == *exp => {}
                Some(got) => return Err(TransferError::EtagChanged(format!("{exp} -> {got}"))),
                None => {
                    return Err(TransferError::EtagChanged(format!(
                        "missing revision, expected {exp}"
                    )));
                }
            }
        }
        Ok(r)
    }
    fn label(&self) -> &str {
        &self.label
    }
}

enum ContinueOutcome {
    Done(String),
    Reset,
    NotFound,
}

/// Best-effort seals an uncommitted Dropbox upload session (`close: true`, 0 bytes)
/// on failure or cancellation without ever calling `upload_session/finish`.
struct UploadSessionGuard<'a> {
    ep: &'a DropboxEndpoint,
    session_id: String,
    offset: u64,
    armed: bool,
}
impl Drop for UploadSessionGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let arg = json!({
            "cursor": { "session_id": self.session_id, "offset": self.offset },
            "close": true,
        });
        if let Ok((_, mut r)) =
            self.ep
                .content_upload("2/files/upload_session/append_v2", &arg, &[], None)
        {
            drain(&mut r);
        }
    }
}

impl SpoolUploader for DropboxEndpoint {
    fn target_locks(&self) -> (&TargetLocks, bool) {
        (&self.state.targets, true)
    }
    fn upload_spooled(
        &self,
        target: &RelPath,
        overwrite: bool,
        (len, _hash): (u64, AssetId),
        file: &mut File,
        c: Cancel<'_>,
    ) -> Result<()> {
        let mode = if overwrite { "overwrite" } else { "add" };
        let commit = json!({
            "path": self.full_path(target),
            "mode": mode,
            "autorename": false,
            "mute": false,
            "strict_conflict": true,
        });
        file.seek(SeekFrom::Start(0))
            .map_err(|e| io_err("seek", e))?;
        let chunk = self.content.opts.part_size;
        let mut buf = vec![0u8; chunk.min(len.min(usize::MAX as u64) as usize)];
        if len <= chunk as u64 {
            file.read_exact(&mut buf)
                .map_err(|e| io_err("read stage", e))?;
            let (lbl, mut r) = self.content_upload("2/files/upload", &commit, &buf, c)?;
            return check_upload_resp(&self.content, &mut r, (&lbl, "files/upload"), (target, len));
        }

        file.read_exact(&mut buf)
            .map_err(|e| io_err("read stage", e))?;
        let (lbl, mut r) = self.content_upload(
            "2/files/upload_session/start",
            &json!({ "close": false }),
            &buf,
            c,
        )?;
        let st = r.status().as_u16();
        if !(200..=299).contains(&st) {
            drain(&mut r);
            return check_ok(st, &lbl, "upload_session/start");
        }
        let sid = read_json::<SessionStartResp>(&self.content, &mut r, "dropbox session/start")?
            .session_id;
        if sid.is_empty() {
            return Err(bad_io("dropbox empty upload session_id", false));
        }
        let mut guard = UploadSessionGuard {
            ep: self,
            session_id: sid,
            offset: chunk as u64,
            armed: true,
        };
        while len - guard.offset > chunk as u64 {
            check_cancel(c, "dropbox upload")?;
            file.read_exact(&mut buf)
                .map_err(|e| io_err("read stage", e))?;
            let arg = json!({
                "cursor": { "session_id": guard.session_id, "offset": guard.offset },
                "close": false,
            });
            let (lbl, mut r) =
                self.content_upload("2/files/upload_session/append_v2", &arg, &buf, c)?;
            let st = r.status().as_u16();
            drain(&mut r);
            check_ok(st, &lbl, "upload_session/append_v2")?;
            guard.offset += chunk as u64;
        }
        check_cancel(c, "dropbox upload")?;
        let rem = (len - guard.offset) as usize;
        file.read_exact(&mut buf[..rem])
            .map_err(|e| io_err("read stage", e))?;
        let finish_arg = json!({
            "cursor": { "session_id": guard.session_id, "offset": guard.offset },
            "commit": commit,
        });
        let (lbl, mut r) =
            self.content_upload("2/files/upload_session/finish", &finish_arg, &buf[..rem], c)?;
        check_upload_resp(
            &self.content,
            &mut r,
            (&lbl, "upload_session/finish"),
            (target, len),
        )?;
        guard.armed = false;
        Ok(())
    }
}

fn check_upload_resp(
    http: &CloudHttp,
    resp: &mut Response<Body>,
    (lbl, op): (&str, &str),
    (target, exp_len): (&RelPath, u64),
) -> Result<()> {
    let st = resp.status().as_u16();
    if st == 409 {
        let (kind, sum) = classify_409(resp, op);
        if kind == DbErrorKind::Conflict {
            return Err(TransferError::Collision(target.to_string()));
        }
        return Err(TransferError::Http(409, format!("{op} {lbl}: {sum}")));
    }
    if !(200..=299).contains(&st) {
        drain(resp);
        return check_ok(st, lbl, op);
    }
    let meta: DbEntry = read_json(http, resp, op).map_err(|e| bad_io(e.to_string(), true))?;
    if meta.rev.as_deref().is_none_or(str::is_empty) {
        return Err(bad_io(format!("{op} {lbl}: missing rev in response"), true));
    }
    if let Some(got) = meta.size
        && got != exp_len
    {
        return Err(TransferError::SizeMismatch(format!(
            "{op} {target}: expected {exp_len}, got {got}"
        )));
    }
    Ok(())
}

fn parse_api_result(h: &HeaderMap) -> Result<Option<DbEntry>> {
    let Some(raw) = hdr(h, "dropbox-api-result") else {
        return Ok(None);
    };
    serde_json::from_str::<DbEntry>(raw)
        .map(Some)
        .map_err(|e| bad_io(format!("bad Dropbox-API-Result header: {e}"), false))
}

fn extract_dropbox_rev(h: &HeaderMap) -> Result<Option<String>> {
    if let Some(entry) = parse_api_result(h)? {
        return Ok(entry.rev.filter(|r| !r.is_empty()));
    }
    Ok(hdr(h, "etag").map(str::to_owned))
}

impl SourceEndpoint for DropboxEndpoint {
    fn uri(&self) -> &EndpointUri {
        &self.uri
    }
    fn concurrency(&self) -> usize {
        self.api.opts.concurrency.clamp(1, MAX_CONCURRENCY)
    }
    fn list(&self, if_none_match: Option<&str>) -> Result<ListingResult> {
        let Some(cursor) = if_none_match.filter(|c| !c.is_empty()) else {
            return self.full_list();
        };
        let mut seen = HashSet::new();
        seen.insert(cursor.to_owned());
        let mut delta = Vec::new();
        let new_cursor = match self.drain_continue(cursor.to_owned(), seen, &mut delta)? {
            ContinueOutcome::Done(c) => c,
            ContinueOutcome::Reset => return self.full_list(),
            ContinueOutcome::NotFound => {
                *lock(&self.state.snapshot) = None;
                return Ok(ListingResult::Entries {
                    entries: Vec::new(),
                    etag: None,
                });
            }
        };
        if delta.is_empty() {
            if new_cursor == cursor {
                return Ok(ListingResult::NotModified);
            }
            let mut guard = lock(&self.state.snapshot);
            if let Some(snap) = guard.as_mut().filter(|s| s.cursor == cursor) {
                snap.cursor.clone_from(&new_cursor);
                return Ok(ListingResult::Entries {
                    entries: snap.sorted_entries(),
                    etag: Some(new_cursor),
                });
            }
            return Ok(ListingResult::NotModified);
        }
        {
            let mut guard = lock(&self.state.snapshot);
            if let Some(snap) = guard.as_mut().filter(|s| s.cursor == cursor) {
                if let Err(e) = self.apply_entries(&mut snap.entries, &delta) {
                    *guard = None;
                    return Err(e);
                }
                snap.cursor.clone_from(&new_cursor);
                return Ok(ListingResult::Entries {
                    entries: snap.sorted_entries(),
                    etag: Some(new_cursor),
                });
            }
        }
        // No cached snapshot (e.g. restart with persisted cursor): rescan for a full snapshot
        // so Watcher never falsely prunes unchanged files.
        self.full_list()
    }
    fn probe(&self) -> Result<()> {
        let (lbl, mut r) = self.rpc(
            "2/files/list_folder",
            &json!({
                "path": self.prefix,
                "recursive": false,
                "limit": 1,
                "include_deleted": false,
                "include_non_downloadable_files": false,
            }),
        )?;
        let st = r.status().as_u16();
        if st == 409 {
            let (kind, sum) = classify_409(&mut r, "dropbox list_folder");
            if kind == DbErrorKind::NotFound {
                return Err(TransferError::NotFound(self.uri.to_string()));
            }
            return Err(TransferError::Http(409, format!("list_folder: {sum}")));
        }
        check_ok(st, &lbl, "list_folder")?;
        let _: ListFolderResp = read_json(&self.api, &mut r, "dropbox list_folder")?;
        Ok(())
    }
    fn stat(&self, key: &RelPath) -> Result<Option<EntryMeta>> {
        let (lbl, mut r) = self.rpc(
            "2/files/get_metadata",
            &json!({ "path": self.full_path(key), "include_deleted": false }),
        )?;
        let st = r.status().as_u16();
        if st == 409 {
            let (kind, sum) = classify_409(&mut r, "dropbox get_metadata");
            if kind == DbErrorKind::NotFound {
                return Ok(None);
            }
            return Err(TransferError::Http(409, format!("get_metadata: {sum}")));
        }
        check_ok(st, &lbl, "get_metadata")?;
        let entry: DbEntry = read_json(&self.api, &mut r, "dropbox get_metadata")?;
        Ok((entry.tag == "file").then(|| entry.to_meta(key.to_string())))
    }
    fn open_stream(&self, key: &RelPath) -> Result<OpenedStream> {
        let arg = encode_header_json(&json!({ "path": self.full_path(key) }))?;
        let p = self.content.path("2/files/download");
        let h = [("Dropbox-API-Arg", arg.as_str())];
        let mut r = self.content.send(("GET", &p, &[], &h, &[]), None)?;
        let st = r.status().as_u16();
        if st == 409 {
            let (kind, sum) = classify_409(&mut r, "dropbox download");
            if kind == DbErrorKind::NotFound {
                return Err(TransferError::NotFound(format!("{}/{key}", self.uri)));
            }
            return Err(TransferError::Http(409, format!("files/download: {sum}")));
        }
        check_ok(st, &self.content.label(&p), "files/download")?;
        let meta = match parse_api_result(r.headers())? {
            Some(e) => e.to_meta(key.to_string()),
            None => EntryMeta {
                key: key.to_string(),
                size_bytes: content_len(r.headers()),
                etag: hdr(r.headers(), "etag").map(str::to_owned),
                ..Default::default()
            },
        };
        Ok(OpenedStream {
            reader: Box::new(r.into_body().into_reader()),
            meta,
        })
    }
    fn open_random(&self, key: &RelPath) -> Result<Arc<dyn ByteSource>> {
        Ok(self.open_range(key, None)?.source)
    }
    fn open_random_checked(&self, key: &RelPath, et: Option<&str>) -> Result<OpenedRandom> {
        self.open_range(key, et)
    }
    fn remove(&self, key: &RelPath) -> Result<()> {
        // `delete_v2` deletes folders recursively; verify `key` is a file and pin `parent_rev`
        // so Dropbox rejects deletion if the target is modified or swapped before the RPC lands.
        let meta = SourceEndpoint::stat(self, key)?
            .ok_or_else(|| TransferError::NotFound(format!("{}/{key}", self.uri)))?;
        let mut body = json!({ "path": self.full_path(key) });
        if let Some(rev) = meta.etag {
            body["parent_rev"] = json!(rev);
        }
        let (lbl, mut r) = self.rpc("2/files/delete_v2", &body)?;
        let st = r.status().as_u16();
        if st == 409 {
            let (kind, sum) = classify_409(&mut r, "dropbox delete_v2");
            if kind == DbErrorKind::NotFound {
                return Err(TransferError::NotFound(format!("{}/{key}", self.uri)));
            }
            return Err(TransferError::Http(409, format!("delete_v2: {sum}")));
        }
        drain(&mut r);
        check_ok(st, &lbl, "delete_v2")
    }
}

impl DestEndpoint for DropboxEndpoint {
    fn uri(&self) -> &EndpointUri {
        &self.uri
    }
    fn concurrency(&self) -> usize {
        SourceEndpoint::concurrency(self)
    }
    fn stat(&self, key: &RelPath) -> Result<Option<EntryMeta>> {
        SourceEndpoint::stat(self, key)
    }
    fn open_staged(&self, hint: &RelPath) -> Result<Box<dyn StagedSink>> {
        self.open_staged_with(hint, false, None)
    }
    fn open_staged_with(
        &self,
        _: &RelPath,
        _: bool,
        cancel: Option<&CancellationToken>,
    ) -> Result<Box<dyn StagedSink>> {
        SpoolSink::open(self.clone(), "dropbox stage", cancel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_header_json_escapes_non_ascii_and_surrogates() {
        let v = json!({ "path": "/Photos/café/東京/📷\u{007f}.jpg" });
        let enc = encode_header_json(&v).unwrap();
        assert!(enc.bytes().all(|b| (0x20..0x7f).contains(&b)), "{enc}");
        assert!(enc.contains(r"\u00e9"));
        assert!(enc.contains(r"\ud83d\udcf7"));
        assert!(enc.contains(r"\u007f"));
        let round: Value = serde_json::from_str(&enc).unwrap();
        assert_eq!(round, v);
    }
}
