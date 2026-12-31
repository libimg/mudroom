//! Microsoft Graph OneDrive adapter (`onedrive://me[/<path>]`, `onedrive://drives/<id>[/<path>]`).

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::sync::{Arc, Mutex};

use libimg_io::{ByteSource, CancellationToken, MemorySource};
use mudroom_core::{
    CollisionPolicy, EndpointScheme, EndpointUri, EntryMeta, MAX_COLLISION_SUFFIX, MAX_CONCURRENCY,
    OneDriveConfig, OneDriveTarget, RelPath, Result, TransferError, percent_decode_utf8,
    validate_single_segment,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::auth::{
    CloudAuth, Env, OAuth2Defaults, TokenProvider, bad_cfg, enc, enc_path, env_opt, env_var,
    hex_lower,
};
use super::drive_io::{
    AbortGuard, CommitArgs, DriveSink, RedirectFetcher, check_stream_200, get_download,
    hash_file_slice, join_rel, oauth_with_env, read_json, send_file_slice, validate_http_url,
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

pub const DEFAULT_ONEDRIVE_GRAPH_BASE: &str = "https://graph.microsoft.com/v1.0";
pub const ONEDRIVE_OAUTH_DEFAULTS: OAuth2Defaults = OAuth2Defaults {
    token_url: Some("https://login.microsoftonline.com/common/oauth2/v2.0/token"),
    client_id_env: "MUDROOM_ONEDRIVE_CLIENT_ID",
    client_secret_env: "MUDROOM_ONEDRIVE_CLIENT_SECRET",
    refresh_token_env: "MUDROOM_ONEDRIVE_REFRESH_TOKEN",
    scope: None,
};

const ONEDRIVE_DELTA_PREFIX: &str = "od-delta:";

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveHashes {
    quick_xor_hash: Option<String>,
    sha256_hash: Option<String>,
    sha1_hash: Option<String>,
}
#[derive(Debug, Clone, Default, Deserialize)]
struct DriveFileFacet {
    hashes: Option<DriveHashes>,
}
#[derive(Debug, Clone, Default, Deserialize)]
struct ParentRef {
    id: Option<String>,
    path: Option<String>,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveItem {
    id: Option<String>,
    name: Option<String>,
    size: Option<u64>,
    e_tag: Option<String>,
    c_tag: Option<String>,
    last_modified_date_time: Option<String>,
    file: Option<DriveFileFacet>,
    folder: Option<Value>,
    deleted: Option<Value>,
    parent_reference: Option<ParentRef>,
}
impl DriveItem {
    fn hashes(&self) -> Option<&DriveHashes> {
        self.file.as_ref()?.hashes.as_ref()
    }
    fn sha256_hash(&self) -> Option<&str> {
        self.hashes()?.sha256_hash.as_deref()
    }
    fn entry_etag(&self) -> Option<String> {
        self.e_tag
            .as_deref()
            .or(self.c_tag.as_deref())
            .or_else(|| self.hashes().and_then(|h| h.sha256_hash.as_deref()))
            .or_else(|| self.hashes().and_then(|h| h.quick_xor_hash.as_deref()))
            .or_else(|| self.hashes().and_then(|h| h.sha1_hash.as_deref()))
            .map(quote_etag)
    }
    fn to_entry(&self, key: String) -> EntryMeta {
        EntryMeta {
            key,
            size_bytes: self.size,
            mtime_ns: self.last_modified_date_time.as_deref().and_then(rfc3339_ns),
            etag: self.entry_etag(),
            blake3: None,
        }
    }
}

#[derive(Deserialize)]
struct DriveItemPage {
    value: Vec<DriveItem>,
    #[serde(rename = "@odata.nextLink")]
    next_link: Option<String>,
    #[serde(rename = "@odata.deltaLink")]
    delta_link: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadSessionResponse {
    upload_url: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadProgressResponse {
    #[serde(default)]
    next_expected_ranges: Vec<String>,
}

#[derive(Clone, Default)]
struct DeltaSnapshot {
    delta_link: String,
    files: HashMap<String, EntryMeta>,
    key_to_id: HashMap<String, String>,
    folders: HashMap<String, String>,
}
impl DeltaSnapshot {
    fn sorted_entries(&self) -> Vec<EntryMeta> {
        let mut out: Vec<_> = self.files.values().cloned().collect();
        out.sort_by(|a, b| a.key.cmp(&b.key));
        out
    }
}

/// Microsoft Graph OneDrive [`SourceEndpoint`] and [`DestEndpoint`].
#[derive(Clone)]
pub struct OneDriveEndpoint {
    uri: EndpointUri,
    drive_base: String,
    prefix: String,
    http: CloudHttp,
    chunk_threshold: u64,
    chunk_size: u64,
    delta_cache: Arc<Mutex<Option<DeltaSnapshot>>>,
}

impl OneDriveEndpoint {
    pub fn new(uri: EndpointUri, cfg: &OneDriveConfig, opts: CloudOptions) -> Result<Self> {
        Self::from_lookup(uri, cfg, opts, &env_var)
    }

    pub fn from_lookup(
        uri: EndpointUri,
        cfg: &OneDriveConfig,
        opts: CloudOptions,
        get: Env<'_>,
    ) -> Result<Self> {
        let mut c = cfg.clone();
        if c.endpoint.is_none() {
            c.endpoint = env_opt(get, "MUDROOM_ONEDRIVE_ENDPOINT");
        }
        c.oauth = oauth_with_env(
            &c.oauth,
            "MUDROOM_ONEDRIVE_TOKEN_URL",
            Some("MUDROOM_ONEDRIVE_SCOPE"),
            get,
        );
        c.validate()?;
        let tok = TokenProvider::from_lookup(
            &c.token_env,
            &c.oauth,
            ONEDRIVE_OAUTH_DEFAULTS,
            opts.timeout,
            get,
        )?
        .ok_or_else(|| {
            bad_cfg(format!(
                "OneDrive auth missing: set '{}' or OAuth2 env",
                c.token_env
            ))
        })?;
        Self::with_token(uri, &c, opts, tok)
    }

    pub fn with_token(
        uri: EndpointUri,
        cfg: &OneDriveConfig,
        opts: CloudOptions,
        tok: TokenProvider,
    ) -> Result<Self> {
        cfg.validate()?;
        let (target, prefix) = uri.onedrive_location()?;
        let base = cfg
            .endpoint
            .as_deref()
            .unwrap_or(DEFAULT_ONEDRIVE_GRAPH_BASE);
        let http = CloudHttp::new(base, CloudAuth::Bearer(tok), opts)?;
        let drive_rel = match target {
            OneDriveTarget::Me => "me/drive".to_owned(),
            OneDriveTarget::Drive(id) => format!("drives/{}", enc(&id)),
        };
        let drive_base = http.label(&http.path(&drive_rel));
        Ok(Self {
            uri,
            drive_base,
            prefix,
            http,
            chunk_threshold: cfg.chunk_threshold_bytes as u64,
            chunk_size: cfg.chunk_size_bytes as u64,
            delta_cache: Arc::new(Mutex::new(None)),
        })
    }

    fn item_url(&self, full_rel: &str) -> String {
        if full_rel.is_empty() {
            format!("{}/root", self.drive_base)
        } else {
            format!("{}/root:/{}", self.drive_base, enc_path(full_rel))
        }
    }

    fn action_url(&self, full_rel: &str, action: &str) -> String {
        if full_rel.is_empty() {
            format!("{}/root/{action}", self.drive_base)
        } else {
            format!("{}/root:/{}:/{action}", self.drive_base, enc_path(full_rel))
        }
    }

    fn fetch_pages(&self, start_url: &str, op: &str) -> Result<PageFetch> {
        let (mut url, mut seen, mut items) = (start_url.to_owned(), HashSet::new(), Vec::new());
        for _ in 0..MAX_LIST_PAGES {
            if !seen.insert(url.clone()) {
                return Err(bad_io(
                    format!("{op} repeated @odata.nextLink: {}", redact(&url)),
                    false,
                ));
            }
            let mut resp = self.http.send_url(&url, ("GET", &[], &[]), None)?;
            let st = resp.status().as_u16();
            if st == 404 {
                drain(&mut resp);
                return Ok(PageFetch::NotFound);
            }
            if st == 410 {
                drain(&mut resp);
                return Ok(PageFetch::Gone);
            }
            if !(200..=299).contains(&st) {
                drain(&mut resp);
                check_ok(st, redact(&url), op)?;
            }
            let page: DriveItemPage = read_json(&self.http, &mut resp, &url)?;
            items.extend(page.value);
            if let Some(next) = page.next_link.filter(|s| !s.is_empty()) {
                self.http.check_origin(&next)?;
                url = next;
                continue;
            }
            if let Some(dl) = page.delta_link.as_deref().filter(|s| !s.is_empty()) {
                self.http.check_origin(dl)?;
                return Ok(PageFetch::Ok(items, Some(dl.to_owned())));
            }
            return Ok(PageFetch::Ok(items, None));
        }
        Err(bad_io(
            format!("{op} exceeded {MAX_LIST_PAGES} pages"),
            false,
        ))
    }

    fn list_tree(&self) -> Result<Option<(Vec<EntryMeta>, Option<DeltaSnapshot>)>> {
        let (mut stack, mut visited, mut entries) =
            (vec![String::new()], HashSet::new(), Vec::new());
        let (mut snap, mut complete, mut first) = (DeltaSnapshot::default(), true, true);
        while let Some(rel_dir) = stack.pop() {
            let url = self.action_url(&join_rel(&self.prefix, &rel_dir), "children");
            let items = match self.fetch_pages(&url, "onedrive list")? {
                PageFetch::Ok(v, _) => v,
                PageFetch::NotFound if first => return Ok(None),
                PageFetch::NotFound => continue,
                PageFetch::Gone => {
                    return Err(TransferError::Http(
                        410,
                        format!("onedrive list {}", redact(&url)),
                    ));
                }
            };
            first = false;
            for it in items {
                if it.deleted.is_some() {
                    continue;
                }
                let Some(name) = it.name.as_deref() else {
                    continue;
                };
                if it.folder.is_some() {
                    validate_single_segment(name)?;
                    let rel = join_rel(&rel_dir, name);
                    if let Some(id) = &it.id {
                        if !visited.insert(id.clone()) {
                            continue;
                        }
                        snap.folders.insert(id.clone(), rel.clone());
                    } else {
                        complete = false;
                    }
                    stack.push(rel);
                } else if it.file.is_some() && !name.starts_with(STAGING_PREFIX) {
                    validate_single_segment(name)?;
                    let rel = join_rel(&rel_dir, name);
                    RelPath::parse(&rel)?;
                    let meta = it.to_entry(rel.clone());
                    if let Some(id) = &it.id {
                        snap.key_to_id.insert(rel, id.clone());
                        snap.files.insert(id.clone(), meta.clone());
                    } else {
                        complete = false;
                    }
                    entries.push(meta);
                }
            }
        }
        entries.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(Some((entries, complete.then_some(snap))))
    }

    fn empty_listing(&self) -> ListingResult {
        *lock(&self.delta_cache) = None;
        ListingResult::Entries {
            entries: Vec::new(),
            etag: None,
        }
    }

    fn full_list_with_delta(&self) -> Result<ListingResult> {
        let delta_url = format!("{}?token=latest", self.action_url(&self.prefix, "delta"));
        let delta_link = match self.fetch_pages(&delta_url, "onedrive delta init") {
            Ok(PageFetch::Ok(_, dl)) => dl,
            Ok(PageFetch::NotFound) => return Ok(self.empty_listing()),
            // SharePoint / OneDrive for Business subfolders may return 501 for scoped /delta.
            Ok(PageFetch::Gone) | Err(TransferError::Http(501, _)) => None,
            Err(e) => return Err(e),
        };
        let Some((entries, snap_opt)) = self.list_tree()? else {
            return Ok(self.empty_listing());
        };
        let etag = delta_link
            .as_ref()
            .map(|d| format!("{ONEDRIVE_DELTA_PREFIX}{d}"));
        *lock(&self.delta_cache) = match (delta_link, snap_opt) {
            (Some(dl), Some(mut s)) => {
                s.delta_link = dl;
                Some(s)
            }
            _ => None,
        };
        Ok(ListingResult::Entries { entries, etag })
    }

    fn stat_item(&self, key: &RelPath) -> Result<Option<DriveItem>> {
        let url = self.item_url(&join_rel(&self.prefix, key.as_str()));
        let mut resp = self.http.send_url(&url, ("GET", &[], &[]), None)?;
        let st = resp.status().as_u16();
        if st == 404 {
            drain(&mut resp);
            return Ok(None);
        }
        if !(200..=299).contains(&st) {
            drain(&mut resp);
            check_ok(st, redact(&url), "onedrive stat")?;
        }
        let item: DriveItem = read_json(&self.http, &mut resp, &url)?;
        if item.deleted.is_some() || item.folder.is_some() || item.file.is_none() {
            return Ok(None);
        }
        Ok(Some(item))
    }

    fn open_range(&self, key: &RelPath, exp: Option<&str>) -> Result<OpenedRandom> {
        let item = self
            .stat_item(key)?
            .ok_or_else(|| TransferError::NotFound(key.to_string()))?;
        let etag = item.entry_etag();
        let exp_q = exp.map(quote_etag);
        check_etag(key, exp_q.as_deref(), etag.as_deref())?;
        let source: Arc<dyn ByteSource> = if item.size == Some(0) {
            Arc::new(MemorySource::from(Vec::new()))
        } else {
            let url = self.action_url(&join_rel(&self.prefix, key.as_str()), "content");
            let http_etag = item.e_tag.as_deref().map(quote_etag);
            let fetcher = RedirectFetcher::new(self.http.clone(), url, http_etag.clone());
            Arc::new(RangeSource {
                fetcher,
                len: item.size,
                etag: http_etag,
            })
        };
        Ok(OpenedRandom { source, etag })
    }

    fn upload_small(
        &self,
        key: &RelPath,
        behavior: &str,
        file: &File,
        len: u64,
        c: Cancel<'_>,
    ) -> Result<bool> {
        let full = join_rel(&self.prefix, key.as_str());
        let url = format!(
            "{}?@microsoft.graph.conflictBehavior={behavior}",
            self.action_url(&full, "content")
        );
        let cl = len.to_string();
        let hdrs = [
            ("Content-Type", "application/octet-stream"),
            ("Content-Length", cl.as_str()),
        ];
        let mut resp = send_file_slice(&self.http, ("PUT", &url, &hdrs), true, (file, 0, len), c)?;
        let st = resp.status().as_u16();
        if matches!(st, 409 | 412) {
            drain(&mut resp);
            return Ok(false);
        }
        if !(200..=299).contains(&st) {
            drain(&mut resp);
            check_ok(st, redact(&url), "onedrive PUT")?;
        }
        self.verify_uploaded_response(key, file, len, &mut resp, &url)?;
        Ok(true)
    }

    fn upload_chunked(
        &self,
        key: &RelPath,
        behavior: &str,
        file: &File,
        len: u64,
        c: Cancel<'_>,
    ) -> Result<bool> {
        let full = join_rel(&self.prefix, key.as_str());
        let create_url = self.action_url(&full, "createUploadSession");
        let payload = json!({
            "item": {
                "@microsoft.graph.conflictBehavior": behavior,
                "name": key.file_name(),
            }
        });
        let body = serde_json::to_vec(&payload)
            .map_err(|e| bad_io(format!("onedrive session JSON: {e}"), false))?;
        let jhdr = [("Content-Type", "application/json")];
        let mut resp = self.http.send_url(&create_url, ("POST", &jhdr, &body), c)?;
        let st = resp.status().as_u16();
        if matches!(st, 409 | 412) {
            drain(&mut resp);
            return Ok(false);
        }
        if !(200..=299).contains(&st) {
            drain(&mut resp);
            check_ok(st, redact(&create_url), "onedrive createUploadSession")?;
        }
        let sess: UploadSessionResponse = read_json(&self.http, &mut resp, &create_url)?;
        let parsed = validate_http_url(&sess.upload_url, "onedrive uploadUrl")?;
        if self.http.origin.0 == EndpointScheme::Https && parsed.scheme() == "http" {
            return Err(TransferError::InvalidUri(format!(
                "refusing https->http uploadUrl downgrade: {}",
                redact(parsed.as_str())
            )));
        }
        let upload_url = parsed.to_string();
        // Graph upload session URLs are pre-authenticated; never attach Authorization.
        let mut guard = AbortGuard::new(&self.http, upload_url.clone(), false);
        let mut off = 0u64;
        let mut no_progress = 0u32;
        let max_no_progress = self.http.opts.max_retries;
        while off < len {
            check_cancel(c, "onedrive chunk PUT")?;
            let clen = (len - off).min(self.chunk_size);
            let is_last = off + clen == len;
            let cl = clen.to_string();
            let range = format!("bytes {off}-{}/{len}", off + clen - 1);
            let hdrs = [
                ("Content-Type", "application/octet-stream"),
                ("Content-Length", cl.as_str()),
                ("Content-Range", range.as_str()),
            ];
            let mut pr = send_file_slice(
                &self.http,
                ("PUT", &upload_url, &hdrs),
                false,
                (file, off, clen),
                c,
            )?;
            let pst = pr.status().as_u16();
            if matches!(pst, 409 | 412) {
                drain(&mut pr);
                return Ok(false);
            }
            if is_last {
                if !matches!(pst, 200 | 201) {
                    drain(&mut pr);
                    return Err(TransferError::Http(
                        pst,
                        format!("onedrive final chunk PUT {}", redact(&upload_url)),
                    ));
                }
                self.verify_uploaded_response(key, file, len, &mut pr, &upload_url)?;
                guard.disarm();
                return Ok(true);
            }
            if pst == 202 {
                let prog: UploadProgressResponse = read_json(&self.http, &mut pr, &upload_url)?;
                let next = parse_next_expected_offset(
                    &prog.next_expected_ranges,
                    off,
                    off + clen,
                    len,
                    &upload_url,
                )?;
                if next == off {
                    no_progress += 1;
                    if no_progress > max_no_progress {
                        return Err(bad_io(
                            format!(
                                "onedrive 202 made no byte progress: {}",
                                redact(&upload_url)
                            ),
                            true,
                        ));
                    }
                } else {
                    no_progress = 0;
                }
                off = next;
                continue;
            }
            drain(&mut pr);
            return Err(TransferError::Http(
                pst,
                format!("onedrive chunk PUT {}", redact(&upload_url)),
            ));
        }
        Err(bad_io(
            "onedrive chunked upload called with empty file",
            false,
        ))
    }

    fn verify_uploaded_response(
        &self,
        key: &RelPath,
        file: &File,
        len: u64,
        resp: &mut ureq::http::Response<ureq::Body>,
        url: &str,
    ) -> Result<()> {
        let item: DriveItem = read_json(&self.http, resp, url)?;
        if item.id.as_deref().is_none_or(str::is_empty) {
            return Err(bad_io(
                format!("{key}: onedrive upload response missing id"),
                true,
            ));
        }
        if let Some(sz) = item.size
            && sz != len
        {
            return Err(TransferError::SizeMismatch(format!(
                "{key}: expected {len}, onedrive reported {sz}"
            )));
        }
        if let Some(remote) = item.sha256_hash() {
            let local = sha256_file_hex(file, len)?;
            if !local.eq_ignore_ascii_case(remote) {
                return Err(TransferError::DigestMismatch(format!(
                    "{key}: onedrive sha256 expected {local}, got {remote}"
                )));
            }
        }
        Ok(())
    }

    fn upload_file(
        &self,
        key: &RelPath,
        behavior: &str,
        file: &File,
        len: u64,
        c: Cancel<'_>,
    ) -> Result<bool> {
        if len > 0 && len >= self.chunk_threshold {
            self.upload_chunked(key, behavior, file, len, c)
        } else {
            self.upload_small(key, behavior, file, len, c)
        }
    }

    fn commit_staged(&self, a: CommitArgs<'_>) -> Result<CommitOutcome> {
        let (file, key, len, c) = (a.file, a.key, a.len, a.cancel);
        let clash = || Err(TransferError::Collision(key.to_string()));
        let put = |k: &RelPath, b: &str| self.upload_file(k, b, file, len, c);
        match a.col {
            CollisionPolicy::Overwrite => match put(key, "replace")? {
                true => Ok(CommitOutcome::Committed(key.clone(), len)),
                false => clash(),
            },
            CollisionPolicy::Fail => {
                if self.stat_item(key)?.is_some() || !put(key, "fail")? {
                    return clash();
                }
                Ok(CommitOutcome::Committed(key.clone(), len))
            }
            CollisionPolicy::SkipIfSameHash => {
                if let Some(ex) = self.stat_item(key)? {
                    if ex.size.is_some_and(|s| s != len) {
                        return clash();
                    }
                    if let Some(remote_sha256) = ex.sha256_hash() {
                        let local = sha256_file_hex(file, len)?;
                        if !local.eq_ignore_ascii_case(remote_sha256) {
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
                match put(key, "fail")? {
                    true => Ok(CommitOutcome::Committed(key.clone(), len)),
                    false => clash(),
                }
            }
            CollisionPolicy::AutoSuffix => {
                for n in 0..=MAX_COLLISION_SUFFIX {
                    let cand = if n == 0 {
                        key.clone()
                    } else {
                        key.with_numeric_suffix(n)?
                    };
                    if self.stat_item(&cand)?.is_none() && put(&cand, "fail")? {
                        return Ok(CommitOutcome::Committed(cand, len));
                    }
                }
                clash()
            }
        }
    }
}

impl SourceEndpoint for OneDriveEndpoint {
    fn uri(&self) -> &EndpointUri {
        &self.uri
    }
    fn concurrency(&self) -> usize {
        self.http.opts.concurrency.clamp(1, MAX_CONCURRENCY)
    }
    fn list(&self, if_none_match: Option<&str>) -> Result<ListingResult> {
        let Some(delta_link) = if_none_match.and_then(|s| s.strip_prefix(ONEDRIVE_DELTA_PREFIX))
        else {
            return self.full_list_with_delta();
        };
        self.http.check_origin(delta_link)?;
        match self.fetch_pages(delta_link, "onedrive delta")? {
            PageFetch::Gone => {
                *lock(&self.delta_cache) = None;
                self.full_list_with_delta()
            }
            PageFetch::NotFound => Ok(self.empty_listing()),
            PageFetch::Ok(items, next_dl) => {
                let Some(new_dl) = next_dl else {
                    return self.full_list_with_delta();
                };
                if items.is_empty() {
                    return Ok(ListingResult::NotModified);
                }
                let cached = lock(&self.delta_cache).clone();
                if let Some(base) = cached.filter(|s| s.delta_link == delta_link)
                    && let Some(mut updated) = apply_delta(base, &items, &self.prefix)?
                {
                    updated.delta_link.clone_from(&new_dl);
                    let entries = updated.sorted_entries();
                    *lock(&self.delta_cache) = Some(updated);
                    return Ok(ListingResult::Entries {
                        entries,
                        etag: Some(format!("{ONEDRIVE_DELTA_PREFIX}{new_dl}")),
                    });
                }
                // Cold cache (e.g. watcher restart) or folder rename/delete: refresh full snapshot.
                let Some((entries, snap_opt)) = self.list_tree()? else {
                    return Ok(self.empty_listing());
                };
                *lock(&self.delta_cache) = snap_opt.map(|mut s| {
                    s.delta_link.clone_from(&new_dl);
                    s
                });
                Ok(ListingResult::Entries {
                    entries,
                    etag: Some(format!("{ONEDRIVE_DELTA_PREFIX}{new_dl}")),
                })
            }
        }
    }
    fn probe(&self) -> Result<()> {
        let url = format!(
            "{}?$top=1&$select=id",
            self.action_url(&self.prefix, "children")
        );
        let mut resp = self.http.send_url(&url, ("GET", &[], &[]), None)?;
        let st = resp.status().as_u16();
        if !(200..=299).contains(&st) {
            drain(&mut resp);
            check_ok(st, redact(&url), "onedrive probe")?;
        }
        let _: DriveItemPage = read_json(&self.http, &mut resp, &url)?;
        Ok(())
    }
    fn stat(&self, key: &RelPath) -> Result<Option<EntryMeta>> {
        Ok(self.stat_item(key)?.map(|it| it.to_entry(key.to_string())))
    }
    fn open_stream(&self, key: &RelPath) -> Result<OpenedStream> {
        let item = self
            .stat_item(key)?
            .ok_or_else(|| TransferError::NotFound(key.to_string()))?;
        let url = self.action_url(&join_rel(&self.prefix, key.as_str()), "content");
        let http_etag = item.e_tag.as_deref().map(quote_etag);
        let hdrs: Vec<_> = http_etag.iter().map(|e| ("If-Match", e.as_str())).collect();
        let mut resp = get_download(&self.http, &url, &hdrs)?;
        check_stream_200(&mut resp, key, &url, "onedrive GET")?;
        let resp_etag = hdr(resp.headers(), "etag").map(quote_etag);
        if let (Some(exp), Some(got)) = (&http_etag, &resp_etag)
            && exp != got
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
        Ok(OpenedStream {
            reader: Box::new(resp.into_body().into_reader()),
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
        // Confirm target is a file and delete by item ID so folders are never recursively deleted.
        let item = self
            .stat_item(key)?
            .ok_or_else(|| TransferError::NotFound(key.to_string()))?;
        let url = match item.id.as_deref().filter(|s| !s.is_empty()) {
            Some(id) => format!("{}/items/{}", self.drive_base, enc(id)),
            None => self.item_url(&join_rel(&self.prefix, key.as_str())),
        };
        let mut resp = self.http.send_url(&url, ("DELETE", &[], &[]), None)?;
        let st = resp.status().as_u16();
        drain(&mut resp);
        check_ok(st, redact(&url), "onedrive DELETE")
    }
}

impl DestEndpoint for OneDriveEndpoint {
    fn uri(&self) -> &EndpointUri {
        &self.uri
    }
    fn concurrency(&self) -> usize {
        self.http.opts.concurrency.clamp(1, MAX_CONCURRENCY)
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
        Ok(Box::new(DriveSink::open(
            "onedrive stage",
            cancel,
            move |a| ep.commit_staged(a),
        )?))
    }
}

enum PageFetch {
    Ok(Vec<DriveItem>, Option<String>),
    NotFound,
    Gone,
}

fn apply_delta(
    mut snap: DeltaSnapshot,
    items: &[DriveItem],
    prefix: &str,
) -> Result<Option<DeltaSnapshot>> {
    for it in items {
        let Some(id) = it.id.as_deref() else {
            return Ok(None);
        };
        if it.deleted.is_some() {
            if snap.folders.contains_key(id) {
                return Ok(None);
            }
            if let Some(old) = snap.files.remove(id) {
                snap.key_to_id.remove(&old.key);
                continue;
            }
            return Ok(None);
        }
        let Some(name) = it.name.as_deref() else {
            return Ok(None);
        };
        if it.folder.is_some() {
            if is_watched_root(it, prefix) {
                snap.folders.insert(id.to_owned(), String::new());
                continue;
            }
            validate_single_segment(name)?;
            let Some(parent_rel) = resolve_parent_rel(&snap, it, prefix) else {
                return Ok(None);
            };
            let rel = join_rel(&parent_rel, name);
            if let Some(prev) = snap.folders.get(id)
                && prev != &rel
            {
                return Ok(None);
            }
            snap.folders.insert(id.to_owned(), rel);
        } else if it.file.is_some() {
            validate_single_segment(name)?;
            let Some(parent_rel) = resolve_parent_rel(&snap, it, prefix) else {
                return Ok(None);
            };
            let rel = join_rel(&parent_rel, name);
            if let Some(old) = snap.files.remove(id) {
                snap.key_to_id.remove(&old.key);
            }
            if name.starts_with(STAGING_PREFIX) {
                continue;
            }
            RelPath::parse(&rel)?;
            if let Some(prev_id) = snap.key_to_id.insert(rel.clone(), id.to_owned())
                && prev_id != id
            {
                snap.files.remove(&prev_id);
            }
            snap.files.insert(id.to_owned(), it.to_entry(rel));
        }
    }
    Ok(Some(snap))
}

fn is_watched_root(it: &DriveItem, prefix: &str) -> bool {
    let Some(pr) = &it.parent_reference else {
        return prefix.is_empty();
    };
    let Some(path) = pr.path.as_deref() else {
        return prefix.is_empty() && pr.id.is_none();
    };
    if prefix.is_empty() {
        return false;
    }
    let Some(parent_abs) = decode_graph_root_path(path) else {
        return false;
    };
    let Some(name) = it.name.as_deref() else {
        return false;
    };
    join_rel(&parent_abs, name) == prefix
}

fn resolve_parent_rel(snap: &DeltaSnapshot, it: &DriveItem, prefix: &str) -> Option<String> {
    let pr = it.parent_reference.as_ref()?;
    if let Some(pid) = pr.id.as_deref()
        && let Some(rel) = snap.folders.get(pid)
    {
        return Some(rel.clone());
    }
    let abs = decode_graph_root_path(pr.path.as_deref()?)?;
    if prefix.is_empty() {
        return Some(abs);
    }
    if abs == prefix {
        return Some(String::new());
    }
    abs.strip_prefix(prefix)?
        .strip_prefix('/')
        .map(str::to_owned)
}

fn decode_graph_root_path(path: &str) -> Option<String> {
    let (_, after) = path.split_once("/root:")?;
    let trimmed = after.trim_matches('/');
    if trimmed.is_empty() {
        return Some(String::new());
    }
    let mut segs = Vec::new();
    for s in trimmed.split('/') {
        let dec = percent_decode_utf8(s).ok()?;
        validate_single_segment(&dec).ok()?;
        segs.push(dec);
    }
    Some(segs.join("/"))
}

fn parse_next_expected_offset(
    ranges: &[String],
    min_allowed: u64,
    max_allowed: u64,
    total_len: u64,
    url: &str,
) -> Result<u64> {
    let safe = redact(url);
    if ranges.is_empty() {
        return Err(bad_io(
            format!("onedrive 202 missing nextExpectedRanges ack: {safe}"),
            true,
        ));
    }
    let mut min_start = u64::MAX;
    for r in ranges {
        let invalid = || {
            bad_io(
                format!("onedrive 202 invalid nextExpectedRanges '{r}': {safe}"),
                true,
            )
        };
        let (s, e) = r.trim().split_once('-').ok_or_else(invalid)?;
        let start = s.parse::<u64>().map_err(|_| invalid())?;
        if start >= total_len {
            return Err(invalid());
        }
        if !e.is_empty() {
            let end = e.parse::<u64>().map_err(|_| invalid())?;
            if end < start || end >= total_len {
                return Err(invalid());
            }
        }
        min_start = min_start.min(start);
    }
    if min_start < min_allowed || min_start > max_allowed || min_start >= total_len {
        return Err(bad_io(
            format!(
                "onedrive 202 ack out of window ({min_allowed}..={max_allowed}, got {min_start}): {safe}"
            ),
            true,
        ));
    }
    Ok(min_start)
}

fn sha256_file_hex(file: &File, len: u64) -> Result<String> {
    Ok(hex_lower(
        &hash_file_slice::<Sha256>(file, 0, len, None)?.finalize(),
    ))
}
