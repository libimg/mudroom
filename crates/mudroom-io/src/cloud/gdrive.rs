//! Google Drive API v3 (`gdrive://`) adapter over the shared origin-pinned cloud HTTP layer.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex};

use libimg_io::{ByteSource, CancellationToken, MemorySource};
use mudroom_core::{
    AssetId, EndpointScheme, EndpointUri, EntryMeta, GDRIVE_CHUNK_ALIGN, GDriveConfig,
    MAX_CONCURRENCY, RelPath, Result, TransferError, validate_single_segment,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use ureq::{Body, http::Response};
use url::Url;

use super::auth::{
    CloudAuth, Env, Kv, OAuth2Defaults, TokenProvider, bad_cfg, enc, env_opt, env_var, hex_lower,
};
use super::{
    Cancel, CloudHttp, CloudOptions, MAX_LIST_PAGES, SpoolSink, SpoolUploader, TargetLocks, bad_io,
    check_cancel, check_range_total, parse_u64, read_json, redact, rfc3339_ns,
};
use crate::http::{RangeFetcher, RangeSource, check_etag, check_ok, content_len, drain, hdr};
use crate::{
    DestEndpoint, ListingResult, OpenedRandom, OpenedStream, STAGING_PREFIX, SourceEndpoint,
    StagedSink, io_err, lock,
};

const DEFAULT_ENDPOINT: &str = "https://www.googleapis.com";
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
const GOOGLE_APPS_PREFIX: &str = "application/vnd.google-apps.";
const BLAKE3_PROP: &str = "mudroom_blake3";
const SHA256_PROP: &str = "mudroom_sha256";
const FILE_FIELDS: &str = "id,name,mimeType,size,modifiedTime,md5Checksum,sha256Checksum,version,parents,trashed,appProperties";

/// Default OAuth2 refresh env-var names and token endpoint for Google Drive.
pub const GDRIVE_OAUTH_DEFAULTS: OAuth2Defaults = OAuth2Defaults {
    token_url: Some("https://oauth2.googleapis.com/token"),
    client_id_env: "MUDROOM_GDRIVE_CLIENT_ID",
    client_secret_env: "MUDROOM_GDRIVE_CLIENT_SECRET",
    refresh_token_env: "MUDROOM_GDRIVE_REFRESH_TOKEN",
    scope: None,
};

/// Escape `\` and `'` for Google Drive API v3 single-quoted `q=` string literals.
fn escape_drive_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '\\' | '\'') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

#[derive(Clone)]
enum DriveSpec {
    MyDrive,
    Shared(String),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveFile {
    id: String,
    name: String,
    mime_type: Option<String>,
    size: Option<String>,
    modified_time: Option<String>,
    md5_checksum: Option<String>,
    sha256_checksum: Option<String>,
    version: Option<String>,
    parents: Option<Vec<String>>,
    trashed: Option<bool>,
    app_properties: Option<HashMap<String, String>>,
}

impl DriveFile {
    fn is_folder(&self) -> bool {
        self.mime_type.as_deref() == Some(FOLDER_MIME)
    }
    fn is_downloadable(&self) -> bool {
        !self.trashed.unwrap_or(false)
            && !self
                .mime_type
                .as_deref()
                .is_some_and(|m| m.starts_with(GOOGLE_APPS_PREFIX))
    }
    fn etag(&self) -> Option<String> {
        let md5 = self.md5_checksum.as_deref().filter(|s| !s.is_empty());
        let ver = self.version.as_deref().filter(|s| !s.is_empty());
        match (md5, ver) {
            (Some(m), Some(v)) => Some(format!("{m}:v{v}")),
            (Some(m), None) => Some(m.to_owned()),
            (None, Some(v)) => Some(format!("v{v}")),
            (None, None) => None,
        }
    }
    fn to_entry(&self, key: String) -> Result<EntryMeta> {
        // Drive preserves private `appProperties` across revisions uploaded by other apps/users,
        // so trust `mudroom_blake3` only when bound to Drive's server-computed `sha256Checksum`.
        let blake3 = self
            .app_properties
            .as_ref()
            .zip(self.sha256_checksum.as_deref())
            .and_then(|(m, srv)| {
                let srv = srv.trim();
                let pinned = m.get(SHA256_PROP)?.trim();
                (srv.len() == 64 && srv.eq_ignore_ascii_case(pinned))
                    .then(|| m.get(BLAKE3_PROP))
                    .flatten()
            })
            .and_then(|h| AssetId::from_hex(h.trim()).ok());
        Ok(EntryMeta {
            key,
            size_bytes: parse_u64(self.size.as_deref(), "gdrive size")?,
            mtime_ns: self.modified_time.as_deref().and_then(rfc3339_ns),
            etag: self.etag(),
            blake3,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileListResp {
    files: Vec<DriveFile>,
    next_page_token: Option<String>,
}
#[derive(Deserialize)]
struct IdOnly {
    id: String,
}
#[derive(Deserialize)]
struct DriveListResp {
    #[serde(default)]
    drives: Vec<IdOnly>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartTokenResp {
    start_page_token: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChangeItem {
    file_id: Option<String>,
    removed: Option<bool>,
    file: Option<DriveFile>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChangeListResp {
    #[serde(default)]
    changes: Vec<ChangeItem>,
    next_page_token: Option<String>,
    new_start_page_token: Option<String>,
}

struct DriveSnapshot {
    token: String,
    root_present: bool,
    entries: BTreeMap<String, EntryMeta>,
    id_to_key: HashMap<String, String>,
    folder_dirs: HashMap<String, String>,
    ancestor_ids: HashSet<String>,
}
impl DriveSnapshot {
    fn sorted_entries(&self) -> Vec<EntryMeta> {
        self.entries.values().cloned().collect()
    }
}

#[derive(Default)]
struct GDriveState {
    shared_drive_id: Mutex<Option<String>>,
    /// Maps relative folder path from drive root (e.g. `"Photos/2026"`) to Drive folder ID.
    folder_cache: Mutex<HashMap<String, String>>,
    /// Serializes folder lookup-then-create on cache miss so concurrent workers never duplicate.
    folder_create_lock: Mutex<()>,
    snapshot: Mutex<Option<DriveSnapshot>>,
    targets: TargetLocks,
}

/// Google Drive API v3 [`SourceEndpoint`] and [`DestEndpoint`] (Bearer or OAuth2 refresh).
#[derive(Clone)]
pub struct GDriveEndpoint {
    uri: EndpointUri,
    drive: DriveSpec,
    prefix: Arc<[String]>,
    http: CloudHttp,
    state: Arc<GDriveState>,
}

impl GDriveEndpoint {
    pub fn new(uri: EndpointUri, cfg: &GDriveConfig, opts: CloudOptions) -> Result<Self> {
        Self::from_lookup(uri, cfg, opts, &env_var)
    }
    pub fn from_lookup(
        uri: EndpointUri,
        cfg: &GDriveConfig,
        opts: CloudOptions,
        g: Env<'_>,
    ) -> Result<Self> {
        cfg.validate()?;
        let mut resolved = cfg.clone();
        if resolved.endpoint.is_none() {
            resolved.endpoint = env_opt(g, "MUDROOM_GDRIVE_ENDPOINT");
        }
        if resolved.oauth.token_url.is_none() {
            resolved.oauth.token_url = env_opt(g, "MUDROOM_GDRIVE_TOKEN_URL");
        }
        let tok = TokenProvider::from_lookup(
            &resolved.token_env,
            &resolved.oauth,
            GDRIVE_OAUTH_DEFAULTS,
            opts.timeout,
            g,
        )?
        .ok_or_else(|| {
            bad_cfg(format!(
                "Google Drive auth missing: set '{}' or OAuth2 env",
                resolved.token_env
            ))
        })?;
        Self::with_token(uri, &resolved, opts, tok)
    }
    pub fn with_token(
        uri: EndpointUri,
        cfg: &GDriveConfig,
        opts: CloudOptions,
        tok: TokenProvider,
    ) -> Result<Self> {
        cfg.validate()?;
        opts.validate()?;
        if !opts.part_size.is_multiple_of(GDRIVE_CHUNK_ALIGN) {
            return Err(bad_cfg("gdrive part_size must be a multiple of 256 KiB"));
        }
        if uri.scheme() != EndpointScheme::Gdrive {
            return Err(TransferError::InvalidUri(format!("not gdrive://: {uri}")));
        }
        let loc = uri.cloud_location()?;
        let drive = if loc.bucket.eq_ignore_ascii_case("my-drive") {
            DriveSpec::MyDrive
        } else {
            DriveSpec::Shared(loc.bucket)
        };
        let prefix: Vec<String> = loc
            .prefix
            .split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        let base = cfg.endpoint.as_deref().unwrap_or(DEFAULT_ENDPOINT);
        let http = CloudHttp::new(base, CloudAuth::Bearer(tok), opts)?;
        Ok(Self {
            uri,
            drive,
            prefix: prefix.into(),
            http,
            state: Arc::new(GDriveState::default()),
        })
    }

    fn send_json(
        &self,
        (m, path, q, hdrs): (&str, &str, &[Kv<'_>], &[Kv<'_>]),
        body: &Value,
        c: Cancel<'_>,
    ) -> Result<Response<Body>> {
        let bytes = serde_json::to_vec(body)
            .map_err(|e| bad_io(format!("gdrive JSON encode: {e}"), false))?;
        let mut all = Vec::with_capacity(hdrs.len() + 1);
        all.push(("Content-Type", "application/json; charset=UTF-8"));
        all.extend_from_slice(hdrs);
        self.http.send((m, path, q, &all, &bytes), c)
    }

    /// Resolve `(root_folder_id, shared_drive_id)`.
    fn resolve_drive(&self, c: Cancel<'_>) -> Result<(String, Option<String>)> {
        let DriveSpec::Shared(spec) = &self.drive else {
            return Ok(("root".to_owned(), None));
        };
        let mut guard = lock(&self.state.shared_drive_id);
        if let Some(id) = guard.as_ref() {
            return Ok((id.clone(), Some(id.clone())));
        }
        let id_like = spec
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
        if id_like {
            let p = self.http.path(&format!("drive/v3/drives/{}", enc(spec)));
            let mut r = self
                .http
                .send(("GET", &p, &[("fields", "id")], &[], &[]), c)?;
            let st = r.status().as_u16();
            if (200..=299).contains(&st) {
                let got: IdOnly = read_json(&self.http, &mut r, "gdrive drives.get")?;
                *guard = Some(got.id.clone());
                return Ok((got.id.clone(), Some(got.id)));
            }
            drain(&mut r);
            if st != 404 {
                return Err(TransferError::Http(
                    st,
                    format!("drives.get {}", self.http.label(&p)),
                ));
            }
        }
        let p = self.http.path("drive/v3/drives");
        let q = format!("name = '{}'", escape_drive_query(spec));
        let qp = [
            ("q", q.as_str()),
            ("pageSize", "2"),
            ("fields", "drives(id)"),
        ];
        let mut r = self.http.send(("GET", &p, &qp, &[], &[]), c)?;
        check_ok(r.status().as_u16(), &self.http.label(&p), "drives.list")?;
        let list: DriveListResp = read_json(&self.http, &mut r, "gdrive drives.list")?;
        match list.drives.as_slice() {
            [d] => {
                *guard = Some(d.id.clone());
                Ok((d.id.clone(), Some(d.id.clone())))
            }
            [] => Err(TransferError::NotFound(format!(
                "shared drive '{spec}' not found"
            ))),
            _ => Err(bad_cfg(format!(
                "ambiguous shared drive name '{spec}'; use its drive ID"
            ))),
        }
    }

    fn resolve_canonical_root(&self) -> Result<String> {
        if let Some(id) = lock(&self.state.folder_cache).get("").cloned() {
            return Ok(id);
        }
        let p = self.http.path("drive/v3/files/root");
        let mut r = self
            .http
            .send(("GET", &p, &[("fields", "id")], &[], &[]), None)?;
        check_ok(r.status().as_u16(), &self.http.label(&p), "files.get(root)")?;
        let got: IdOnly = read_json(&self.http, &mut r, "gdrive files.get(root)")?;
        lock(&self.state.folder_cache).insert(String::new(), got.id.clone());
        Ok(got.id)
    }

    fn query_files(
        &self,
        q: &str,
        drive_id: Option<&str>,
        c: Cancel<'_>,
    ) -> Result<Vec<DriveFile>> {
        let p = self.http.path("drive/v3/files");
        let fields = format!("nextPageToken,files({FILE_FIELDS})");
        let (mut out, mut seen, mut token) = (Vec::new(), HashSet::new(), None::<String>);
        for _ in 0..MAX_LIST_PAGES {
            let mut qp = vec![
                ("q", q),
                ("pageSize", "1000"),
                ("fields", fields.as_str()),
                ("supportsAllDrives", "true"),
            ];
            if let Some(d) = drive_id {
                qp.extend([
                    ("includeItemsFromAllDrives", "true"),
                    ("corpora", "drive"),
                    ("driveId", d),
                ]);
            }
            qp.extend(token.as_deref().map(|t| ("pageToken", t)));
            let mut r = self.http.send(("GET", &p, &qp, &[], &[]), c)?;
            check_ok(r.status().as_u16(), &self.http.label(&p), "files.list")?;
            let page: FileListResp = read_json(&self.http, &mut r, "gdrive files.list")?;
            out.extend(page.files);
            match page.next_page_token.filter(|t| !t.is_empty()) {
                None => return Ok(out),
                Some(next) if seen.insert(next.clone()) => token = Some(next),
                Some(_) => return Err(bad_io("gdrive files.list repeated nextPageToken", false)),
            }
        }
        Err(bad_io("gdrive files.list exceeded page limit", false))
    }

    fn find_child(
        &self,
        (parent_id, name, folder): (&str, &str, bool),
        drive_id: Option<&str>,
        c: Cancel<'_>,
    ) -> Result<Option<DriveFile>> {
        let op = if folder { "=" } else { "!=" };
        let q = format!(
            "'{}' in parents and name = '{}' and mimeType {op} '{FOLDER_MIME}' and trashed = false",
            escape_drive_query(parent_id),
            escape_drive_query(name),
        );
        let mut hits = self.query_files(&q, drive_id, c)?;
        if folder {
            hits.retain(|f| f.is_folder() && !f.trashed.unwrap_or(false));
        } else {
            hits.retain(DriveFile::is_downloadable);
        }
        hits.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(hits.into_iter().next())
    }

    fn create_folder(&self, parent_id: &str, name: &str, c: Cancel<'_>) -> Result<String> {
        let p = self.http.path("drive/v3/files");
        let qp = [("supportsAllDrives", "true"), ("fields", "id")];
        let body = json!({ "name": name, "mimeType": FOLDER_MIME, "parents": [parent_id] });
        let mut r = self.send_json(("POST", &p, &qp, &[]), &body, c)?;
        check_ok(r.status().as_u16(), &self.http.label(&p), "files.create")?;
        Ok(read_json::<IdOnly>(&self.http, &mut r, "gdrive files.create")?.id)
    }

    fn resolve_folder<'a>(
        &self,
        segs: impl IntoIterator<Item = &'a str>,
        create: bool,
        mut ancestors: Option<&mut HashSet<String>>,
        c: Cancel<'_>,
    ) -> Result<Option<(String, Option<String>)>> {
        let (mut cur, drive_id) = self.resolve_drive(c)?;
        let mut path = String::new();
        for seg in segs {
            path = join_rel(&path, seg);
            if let Some(id) = lock(&self.state.folder_cache).get(&path).cloned() {
                if let Some(a) = ancestors.as_deref_mut() {
                    a.insert(id.clone());
                }
                cur = id;
                continue;
            }
            let next = if create {
                let _create = lock(&self.state.folder_create_lock);
                if let Some(id) = lock(&self.state.folder_cache).get(&path).cloned() {
                    id
                } else {
                    let id = match self.find_child((&cur, seg, true), drive_id.as_deref(), c)? {
                        Some(f) => f.id,
                        None => self.create_folder(&cur, seg, c)?,
                    };
                    lock(&self.state.folder_cache).insert(path.clone(), id.clone());
                    id
                }
            } else {
                let Some(f) = self.find_child((&cur, seg, true), drive_id.as_deref(), c)? else {
                    return Ok(None);
                };
                lock(&self.state.folder_cache).insert(path.clone(), f.id.clone());
                f.id
            };
            if let Some(a) = ancestors.as_deref_mut() {
                a.insert(next.clone());
            }
            cur = next;
        }
        Ok(Some((cur, drive_id)))
    }

    fn full_parent_segs<'a>(&'a self, key: &'a RelPath) -> impl Iterator<Item = &'a str> {
        self.prefix
            .iter()
            .map(String::as_str)
            .chain(key.parent_dir().split('/').filter(|s| !s.is_empty()))
    }

    fn resolve_file(&self, key: &RelPath) -> Result<Option<DriveFile>> {
        let Some((pid, did)) =
            self.resolve_folder(self.full_parent_segs(key), false, None, None)?
        else {
            return Ok(None);
        };
        self.find_child((&pid, key.file_name(), false), did.as_deref(), None)
    }

    fn file_path(&self, file_id: &str) -> String {
        self.http.path(&format!("drive/v3/files/{}", enc(file_id)))
    }

    fn get_start_page_token(&self, drive_id: Option<&str>) -> Result<String> {
        let p = self.http.path("drive/v3/changes/startPageToken");
        let mut qp = vec![("supportsAllDrives", "true")];
        qp.extend(drive_id.map(|d| ("driveId", d)));
        let mut r = self.http.send(("GET", &p, &qp, &[], &[]), None)?;
        check_ok(
            r.status().as_u16(),
            &self.http.label(&p),
            "changes.startPageToken",
        )?;
        let tok = read_json::<StartTokenResp>(&self.http, &mut r, "gdrive startPageToken")?
            .start_page_token;
        if tok.is_empty() {
            return Err(bad_io("gdrive empty startPageToken", false));
        }
        Ok(tok)
    }

    /// Returns `Ok(None)` when the page token has expired (HTTP 410).
    fn fetch_changes(
        &self,
        start_token: &str,
        drive_id: Option<&str>,
    ) -> Result<Option<(Vec<ChangeItem>, String)>> {
        let p = self.http.path("drive/v3/changes");
        let fields =
            format!("nextPageToken,newStartPageToken,changes(fileId,removed,file({FILE_FIELDS}))");
        let (mut out, mut seen, mut token) = (Vec::new(), HashSet::new(), start_token.to_owned());
        seen.insert(token.clone());
        for _ in 0..MAX_LIST_PAGES {
            let mut qp = vec![
                ("pageToken", token.as_str()),
                ("pageSize", "1000"),
                ("includeRemoved", "true"),
                ("supportsAllDrives", "true"),
                ("fields", fields.as_str()),
            ];
            if let Some(d) = drive_id {
                qp.extend([("includeItemsFromAllDrives", "true"), ("driveId", d)]);
            }
            let mut r = self.http.send(("GET", &p, &qp, &[], &[]), None)?;
            let st = r.status().as_u16();
            if st == 410 {
                drain(&mut r);
                return Ok(None);
            }
            check_ok(st, &self.http.label(&p), "changes.list")?;
            let page: ChangeListResp = read_json(&self.http, &mut r, "gdrive changes.list")?;
            out.extend(page.changes);
            if let Some(next) = page.next_page_token.filter(|t| !t.is_empty()) {
                if !seen.insert(next.clone()) {
                    return Err(bad_io("gdrive changes.list repeated nextPageToken", false));
                }
                token = next;
            } else if let Some(new_tok) = page.new_start_page_token.filter(|t| !t.is_empty()) {
                return Ok(Some((out, new_tok)));
            } else {
                return Err(bad_io(
                    "gdrive changes.list missing newStartPageToken",
                    false,
                ));
            }
        }
        Err(bad_io("gdrive changes.list exceeded page limit", false))
    }

    fn full_list(&self, preset_token: Option<String>) -> Result<ListingResult> {
        let (_, drive_id) = self.resolve_drive(None)?;
        let token = match preset_token {
            Some(t) => t,
            None => self.get_start_page_token(drive_id.as_deref())?,
        };
        let mut ancestor_ids = HashSet::new();
        let resolved = self.resolve_folder(
            self.prefix.iter().map(String::as_str),
            false,
            Some(&mut ancestor_ids),
            None,
        )?;
        let mut snap = DriveSnapshot {
            token: token.clone(),
            root_present: resolved.is_some(),
            entries: BTreeMap::new(),
            id_to_key: HashMap::new(),
            folder_dirs: HashMap::new(),
            ancestor_ids,
        };
        if let Some((root_id, _)) = resolved {
            let prefix_str = self.prefix.join("/");
            let (mut visited, mut queue) = (HashSet::new(), VecDeque::new());
            snap.folder_dirs.insert(root_id.clone(), String::new());
            if self.prefix.is_empty() && matches!(self.drive, DriveSpec::MyDrive) {
                snap.folder_dirs
                    .insert(self.resolve_canonical_root()?, String::new());
            }
            visited.insert(root_id.clone());
            queue.push_back((root_id, String::new()));
            while let Some((fid, rel_dir)) = queue.pop_front() {
                let q = format!(
                    "'{}' in parents and trashed = false",
                    escape_drive_query(&fid)
                );
                let mut children = self.query_files(&q, drive_id.as_deref(), None)?;
                children.sort_by(|a, b| a.id.cmp(&b.id));
                let mut seen_folders = HashSet::new();
                for f in children {
                    if f.trashed.unwrap_or(false) {
                        continue;
                    }
                    if f.is_folder() {
                        validate_single_segment(&f.name)?;
                        // Deterministic first-by-id selection matches find_child on duplicates.
                        if !seen_folders.insert(f.name.clone()) || !visited.insert(f.id.clone()) {
                            continue;
                        }
                        let rel = join_rel(&rel_dir, &f.name);
                        lock(&self.state.folder_cache)
                            .insert(join_rel(&prefix_str, &rel), f.id.clone());
                        snap.folder_dirs.insert(f.id.clone(), rel.clone());
                        queue.push_back((f.id, rel));
                    } else if f.is_downloadable() {
                        validate_single_segment(&f.name)?;
                        let rel = join_rel(&rel_dir, &f.name);
                        if f.name.starts_with(STAGING_PREFIX) || snap.entries.contains_key(&rel) {
                            continue;
                        }
                        snap.entries.insert(rel.clone(), f.to_entry(rel.clone())?);
                        snap.id_to_key.insert(f.id, rel);
                    }
                }
            }
        }
        let entries = snap.sorted_entries();
        *lock(&self.state.snapshot) = Some(snap);
        Ok(ListingResult::Entries {
            entries,
            etag: Some(token),
        })
    }

    fn open_range(&self, key: &RelPath, exp: Option<&str>) -> Result<OpenedRandom> {
        let f = self
            .resolve_file(key)?
            .ok_or_else(|| TransferError::NotFound(format!("{}/{key}", self.uri)))?;
        let meta = f.to_entry(key.to_string())?;
        check_etag(key, exp, meta.etag.as_deref())?;
        let entry_etag = meta.etag.or_else(|| exp.map(str::to_owned));
        let empty = |etag| OpenedRandom {
            source: Arc::new(MemorySource::from(Vec::new())),
            etag,
        };
        if meta.size_bytes == Some(0) {
            return Ok(empty(entry_etag));
        }
        let path = self.file_path(&f.id);
        let label = self.http.label(&path);
        let q = [("alt", "media"), ("supportsAllDrives", "true")];
        let mut head = self.http.send(("HEAD", &path, &q, &[], &[]), None)?;
        let st = head.status().as_u16();
        let (http_etag, len) = match st {
            200..=299 => {
                let et = hdr(head.headers(), "etag").map(str::to_owned);
                let cl = content_len(head.headers());
                drain(&mut head);
                if let (Some(a), Some(b)) = (meta.size_bytes, cl)
                    && a != b
                {
                    return Err(TransferError::EtagChanged(format!(
                        "{key}: size {a} -> {b}"
                    )));
                }
                (et, cl.or(meta.size_bytes))
            }
            405 | 501 => {
                drain(&mut head);
                (None, meta.size_bytes)
            }
            _ => {
                drain(&mut head);
                check_ok(st, &label, "HEAD")?;
                unreachable!()
            }
        };
        if len == Some(0) {
            return Ok(empty(entry_etag));
        }
        // Only send If-Match for strong HTTP ETags; still pin/compare weak or HEAD-405 ETags.
        let strong = http_etag.clone().filter(|e| !e.starts_with("W/"));
        let fetcher = GDriveFetcher {
            http: self.http.clone(),
            path,
            label,
            len,
            pinned: Mutex::new(http_etag),
        };
        Ok(OpenedRandom {
            source: Arc::new(RangeSource {
                fetcher,
                len,
                etag: strong,
            }),
            etag: entry_etag,
        })
    }
}

struct GDriveFetcher {
    http: CloudHttp,
    path: String,
    label: String,
    len: Option<u64>,
    pinned: Mutex<Option<String>>,
}
impl RangeFetcher for GDriveFetcher {
    fn get_range(&self, hdrs: &[Kv<'_>]) -> Result<Response<Body>> {
        let q = [("alt", "media"), ("supportsAllDrives", "true")];
        let r = self.http.send(("GET", &self.path, &q, hdrs, &[]), None)?;
        let st = r.status().as_u16();
        if matches!(st, 206 | 416) {
            check_range_total(r.headers(), self.len, &self.label)?;
        }
        if st == 206
            && let Some(got) = hdr(r.headers(), "etag")
        {
            let mut slot = lock(&self.pinned);
            match slot.as_deref() {
                Some(exp) if exp != got => {
                    return Err(TransferError::EtagChanged(format!("{exp} -> {got}")));
                }
                None => *slot = Some(got.to_owned()),
                _ => {}
            }
        }
        Ok(r)
    }
    fn label(&self) -> &str {
        &self.label
    }
}

struct ResumableGuard<'a> {
    http: &'a CloudHttp,
    url: &'a str,
    armed: bool,
}
impl Drop for ResumableGuard<'_> {
    fn drop(&mut self) {
        if self.armed
            && let Ok(mut r) = self.http.send_url(self.url, ("DELETE", &[], &[]), None)
        {
            drain(&mut r);
        }
    }
}

fn sha256_file(file: &mut File, len: u64, c: Cancel<'_>) -> Result<String> {
    file.seek(SeekFrom::Start(0))
        .map_err(|e| io_err("seek", e))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut rem = len;
    while rem > 0 {
        check_cancel(c, "gdrive sha256")?;
        let n = rem.min(buf.len() as u64) as usize;
        file.read_exact(&mut buf[..n])
            .map_err(|e| io_err("read stage", e))?;
        hasher.update(&buf[..n]);
        rem -= n as u64;
    }
    Ok(hex_lower(&hasher.finalize()))
}

impl SpoolUploader for GDriveEndpoint {
    fn target_locks(&self) -> (&TargetLocks, bool) {
        (&self.state.targets, false)
    }
    fn upload_spooled(
        &self,
        target: &RelPath,
        overwrite: bool,
        (len, hash): (u64, AssetId),
        file: &mut File,
        c: Cancel<'_>,
    ) -> Result<()> {
        let (parent_id, drive_id) = self
            .resolve_folder(self.full_parent_segs(target), true, None, c)?
            .expect("create=true always resolves");
        let existing = if overwrite {
            self.find_child(
                (&parent_id, target.file_name(), false),
                drive_id.as_deref(),
                c,
            )?
        } else {
            None
        };
        let sha256 = sha256_file(file, len, c)?;
        let app_props = json!({ BLAKE3_PROP: hash.to_hex(), SHA256_PROP: sha256 });
        let (method, init_path, meta) = match existing {
            Some(ex) => (
                "PATCH",
                self.http
                    .path(&format!("upload/drive/v3/files/{}", enc(&ex.id))),
                json!({
                    "name": target.file_name(),
                    "appProperties": app_props,
                }),
            ),
            None => (
                "POST",
                self.http.path("upload/drive/v3/files"),
                json!({
                    "name": target.file_name(),
                    "parents": [parent_id],
                    "appProperties": app_props,
                }),
            ),
        };
        let qp = [
            ("uploadType", "resumable"),
            ("supportsAllDrives", "true"),
            ("fields", "id,name,size,md5Checksum,version"),
        ];
        let len_s = len.to_string();
        let hdrs = [
            ("X-Upload-Content-Type", "application/octet-stream"),
            ("X-Upload-Content-Length", len_s.as_str()),
        ];
        let mut init = self.send_json((method, &init_path, &qp, &hdrs), &meta, c)?;
        let st = init.status().as_u16();
        let loc = hdr(init.headers(), "location").map(|s| s.trim().to_owned());
        drain(&mut init);
        check_ok(st, &self.http.label(&init_path), "resumable init")?;
        let loc = loc.ok_or_else(|| bad_io("gdrive resumable init missing Location", true))?;
        let base = Url::parse(&self.http.label(&init_path)).expect("validated origin and path");
        let session = base
            .join(&loc)
            .map_err(|e| TransferError::InvalidUri(format!("gdrive session Location: {e}")))?;
        self.http.check_origin(session.as_str())?;
        let surl = session.as_str();
        let safe = redact(surl);
        let mut guard = ResumableGuard {
            http: &self.http,
            url: surl,
            armed: true,
        };
        if len == 0 {
            let h = [
                ("Content-Type", "application/octet-stream"),
                ("Content-Range", "bytes */0"),
            ];
            let mut r = self.http.send_url(surl, ("PUT", &h, &[]), c)?;
            check_commit_resp(&self.http, &mut r, safe, 0)?;
            guard.armed = false;
            return Ok(());
        }
        let chunk = self.http.opts.part_size;
        let mut buf = vec![0u8; chunk.min(len.min(usize::MAX as u64) as usize)];
        let mut off = 0u64;
        let mut no_progress = 0u32;
        let max_no_progress = self.http.opts.max_retries;
        file.seek(SeekFrom::Start(0))
            .map_err(|e| io_err("seek", e))?;
        while off < len {
            check_cancel(c, "gdrive upload")?;
            let n = (len - off).min(chunk as u64) as usize;
            file.read_exact(&mut buf[..n])
                .map_err(|e| io_err("read stage", e))?;
            let end = off + n as u64 - 1;
            let cr = format!("bytes {off}-{end}/{len}");
            let h = [
                ("Content-Type", "application/octet-stream"),
                ("Content-Range", cr.as_str()),
            ];
            let mut r = self.http.send_url(surl, ("PUT", &h, &buf[..n]), c)?;
            let st = r.status().as_u16();
            if st == 308 {
                let ack = hdr(r.headers(), "range").map(str::to_owned);
                drain(&mut r);
                // Per Drive API v3, 308 without Range means 0 bytes persisted; fail closed.
                let raw = ack
                    .as_deref()
                    .ok_or_else(|| bad_io("gdrive 308 missing Range ack", true))?;
                let next = parse_resume_range(raw, off, end)?;
                if next >= len {
                    return Err(TransferError::Http(308, format!("resumable finish {safe}")));
                }
                if next == off {
                    no_progress += 1;
                    if no_progress > max_no_progress {
                        return Err(bad_io("gdrive 308 made no byte progress", true));
                    }
                } else {
                    no_progress = 0;
                }
                if next != end + 1 {
                    file.seek(SeekFrom::Start(next))
                        .map_err(|e| io_err("seek", e))?;
                }
                off = next;
            } else if end + 1 == len {
                check_commit_resp(&self.http, &mut r, safe, len)?;
                off = len;
            } else {
                drain(&mut r);
                return Err(TransferError::Http(st, format!("resumable chunk {safe}")));
            }
        }
        guard.armed = false;
        Ok(())
    }
}

impl SourceEndpoint for GDriveEndpoint {
    fn uri(&self) -> &EndpointUri {
        &self.uri
    }
    fn concurrency(&self) -> usize {
        self.http.opts.concurrency.clamp(1, MAX_CONCURRENCY)
    }
    fn list(&self, if_none_match: Option<&str>) -> Result<ListingResult> {
        let Some(token) = if_none_match.filter(|t| !t.is_empty()) else {
            return self.full_list(None);
        };
        let (_, drive_id) = self.resolve_drive(None)?;
        let Some((changes, new_token)) = self.fetch_changes(token, drive_id.as_deref())? else {
            lock(&self.state.folder_cache).clear();
            return self.full_list(None);
        };
        if changes.is_empty() {
            if new_token == token {
                return Ok(ListingResult::NotModified);
            }
            let mut guard = lock(&self.state.snapshot);
            if let Some(snap) = guard.as_mut().filter(|s| s.token == token) {
                snap.token.clone_from(&new_token);
                return Ok(ListingResult::Entries {
                    entries: snap.sorted_entries(),
                    etag: Some(new_token),
                });
            }
            return Ok(ListingResult::NotModified);
        }
        let applied = {
            let mut guard = lock(&self.state.snapshot);
            match guard.as_mut().filter(|s| s.token == token) {
                Some(snap) => match apply_changes(snap, &changes) {
                    Ok(Some(changed)) => {
                        if !changed && new_token == token {
                            return Ok(ListingResult::NotModified);
                        }
                        snap.token.clone_from(&new_token);
                        Some(snap.sorted_entries())
                    }
                    Ok(None) => {
                        *guard = None;
                        None
                    }
                    Err(e) => {
                        *guard = None;
                        return Err(e);
                    }
                },
                None => None,
            }
        };
        if let Some(entries) = applied {
            return Ok(ListingResult::Entries {
                entries,
                etag: Some(new_token),
            });
        }
        lock(&self.state.folder_cache).clear();
        self.full_list(Some(new_token))
    }
    fn probe(&self) -> Result<()> {
        let Some((folder_id, drive_id)) =
            self.resolve_folder(self.prefix.iter().map(String::as_str), false, None, None)?
        else {
            return Err(TransferError::NotFound(self.uri.to_string()));
        };
        let p = self.http.path("drive/v3/files");
        let q = format!(
            "'{}' in parents and trashed = false",
            escape_drive_query(&folder_id)
        );
        let mut qp = vec![
            ("q", q.as_str()),
            ("pageSize", "1"),
            ("fields", "files(id,name)"),
            ("supportsAllDrives", "true"),
        ];
        if let Some(d) = drive_id.as_deref() {
            qp.extend([
                ("includeItemsFromAllDrives", "true"),
                ("corpora", "drive"),
                ("driveId", d),
            ]);
        }
        let mut r = self.http.send(("GET", &p, &qp, &[], &[]), None)?;
        check_ok(r.status().as_u16(), &self.http.label(&p), "files.list")?;
        let _: FileListResp = read_json(&self.http, &mut r, "gdrive files.list")?;
        Ok(())
    }
    fn stat(&self, key: &RelPath) -> Result<Option<EntryMeta>> {
        self.resolve_file(key)?
            .map(|f| f.to_entry(key.to_string()))
            .transpose()
    }
    fn open_stream(&self, key: &RelPath) -> Result<OpenedStream> {
        let f = self
            .resolve_file(key)?
            .ok_or_else(|| TransferError::NotFound(format!("{}/{key}", self.uri)))?;
        let mut meta = f.to_entry(key.to_string())?;
        let p = self.file_path(&f.id);
        let q = [("alt", "media"), ("supportsAllDrives", "true")];
        let r = self.http.send(("GET", &p, &q, &[], &[]), None)?;
        check_ok(r.status().as_u16(), &self.http.label(&p), "GET")?;
        if let Some(cl) = content_len(r.headers()) {
            if let Some(exp) = meta.size_bytes
                && exp != cl
            {
                return Err(TransferError::EtagChanged(format!(
                    "{key}: size {exp} -> {cl}"
                )));
            }
            meta.size_bytes = Some(cl);
        }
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
        let f = self
            .resolve_file(key)?
            .ok_or_else(|| TransferError::NotFound(format!("{}/{key}", self.uri)))?;
        let p = self.file_path(&f.id);
        self.http.send_ok(
            ("DELETE", &p, &[("supportsAllDrives", "true")], &[], &[]),
            "DELETE",
            None,
        )
    }
}

impl DestEndpoint for GDriveEndpoint {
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
        SpoolSink::open(self.clone(), "gdrive stage", cancel)
    }
}

fn join_rel(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

fn check_commit_resp(
    http: &CloudHttp,
    r: &mut Response<Body>,
    safe: &str,
    exp_len: u64,
) -> Result<()> {
    let st = r.status().as_u16();
    if !matches!(st, 200 | 201) {
        drain(r);
        return Err(TransferError::Http(st, format!("resumable finish {safe}")));
    }
    let committed: DriveFile =
        read_json(http, r, "gdrive resumable finish").map_err(|e| bad_io(e.to_string(), true))?;
    if committed.id.is_empty() {
        return Err(bad_io("gdrive resumable finish missing file id", true));
    }
    if let Some(got) = parse_u64(committed.size.as_deref(), "gdrive commit size")?
        && got != exp_len
    {
        return Err(TransferError::SizeMismatch(format!(
            "gdrive commit {safe}: expected {exp_len}, got {got}"
        )));
    }
    Ok(())
}

fn parse_resume_range(raw: &str, off: u64, end: u64) -> Result<u64> {
    let bad = || bad_io(format!("gdrive bad 308 Range '{raw}'"), true);
    let acked: u64 = raw
        .trim()
        .strip_prefix("bytes=0-")
        .ok_or_else(bad)?
        .parse()
        .map_err(|_| bad())?;
    let next = acked.checked_add(1).ok_or_else(bad)?;
    if next < off || acked > end {
        return Err(bad());
    }
    Ok(next)
}

/// Apply incremental Drive changes to `snap`. Returns `Ok(None)` if a folder-level
/// or duplicate-name change requires a full rescan.
fn apply_changes(snap: &mut DriveSnapshot, changes: &[ChangeItem]) -> Result<Option<bool>> {
    let mut changed = false;
    for ch in changes {
        let Some(fid) = ch.file_id.as_deref() else {
            continue;
        };
        if snap.folder_dirs.contains_key(fid) || snap.ancestor_ids.contains(fid) {
            return Ok(None);
        }
        let removed = ch.removed.unwrap_or(false)
            || ch.file.as_ref().is_none_or(|f| f.trashed.unwrap_or(false));
        if removed {
            if let Some(old) = snap.id_to_key.remove(fid) {
                snap.entries.remove(&old);
                changed = true;
            }
            continue;
        }
        let f = ch.file.as_ref().expect("checked above");
        let parent_dir = f
            .parents
            .iter()
            .flatten()
            .find_map(|p| snap.folder_dirs.get(p))
            .cloned();
        if f.is_folder() {
            if !snap.root_present || parent_dir.is_some() {
                return Ok(None);
            }
            continue;
        }
        if let Some(old) = snap.id_to_key.remove(fid) {
            snap.entries.remove(&old);
            changed = true;
        }
        if let Some(dir) = parent_dir
            && f.is_downloadable()
        {
            validate_single_segment(&f.name)?;
            if !f.name.starts_with(STAGING_PREFIX) {
                let rel = join_rel(&dir, &f.name);
                if snap.entries.contains_key(&rel) {
                    return Ok(None);
                }
                snap.entries.insert(rel.clone(), f.to_entry(rel.clone())?);
                snap.id_to_key.insert(f.id.clone(), rel);
                changed = true;
            }
        }
    }
    Ok(Some(changed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_drive_query_handles_quotes_and_backslashes() {
        assert_eq!(escape_drive_query("plain.jpg"), "plain.jpg");
        assert_eq!(escape_drive_query("Bob's Photo"), r"Bob\'s Photo");
        assert_eq!(escape_drive_query(r"a\b\c"), r"a\\b\\c");
        assert_eq!(escape_drive_query(r"a\'b\\c'"), r"a\\\'b\\\\c\'");
    }

    #[test]
    fn resume_range_validation() {
        assert_eq!(parse_resume_range("bytes=0-255", 0, 255).unwrap(), 256);
        assert_eq!(parse_resume_range("bytes=0-127", 0, 255).unwrap(), 128);
        assert_eq!(parse_resume_range("bytes=0-99", 100, 255).unwrap(), 100);
        assert!(parse_resume_range("bytes=0-98", 100, 255).is_err());
        assert!(parse_resume_range("bytes=0-300", 0, 255).is_err());
        assert!(parse_resume_range("bytes=10-20", 10, 20).is_err());
    }
}
