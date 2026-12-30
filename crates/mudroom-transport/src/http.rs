use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::io::{self, Read, Seek, SeekFrom};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use libimg_core::{ImgResult, IoErrorKind};
use libimg_io::{ByteSink, ByteSource, MemorySource};
use mudroom_core::{
    AssetId, CollisionPolicy, EndpointUri, EntryMeta, MAX_COLLISION_SUFFIX, MAX_CONCURRENCY,
    RelPath, Result, TransferError, percent_decode_utf8,
};
use regex::Regex;
use serde::Deserialize;
use ureq::config::RedirectAuthHeaders;
use ureq::http::{HeaderMap, Request, Response, request::Builder};
use ureq::{Agent, Body, SendBody};

use crate::{
    CommitOutcome, DestEndpoint, ETAG_CHANGED, ListingResult, OpenedRandom, OpenedStream,
    RangeFallbackPolicy, STAGING_PREFIX, SourceEndpoint, StagedSink, TempStage, hash_reader,
    io_err, to_img_io,
};

pub const HEADER_BLAKE3: &str = "X-Mudroom-Blake3";
static PART_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HttpUploadMode {
    #[default]
    Put,
    Post,
    WebDavMove,
}
impl FromStr for HttpUploadMode {
    type Err = TransferError;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "put" => Ok(Self::Put),
            "post" => Ok(Self::Post),
            "webdav-move" | "webdav_move" => Ok(Self::WebDavMove),
            _ => Err(TransferError::InvalidConfig(format!("bad mode '{s}'"))),
        }
    }
}

#[derive(Debug, Clone)]
pub struct HttpConfig {
    pub timeout: Duration,
    pub concurrency: usize,
    pub range_fallback: RangeFallbackPolicy,
    pub upload_mode: HttpUploadMode,
    pub webdav_mkcol: bool,
    pub max_index_bytes: u64,
    pub bearer_token_env: Option<String>,
}
impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            concurrency: 8,
            range_fallback: RangeFallbackPolicy::Fail,
            upload_mode: HttpUploadMode::Put,
            webdav_mkcol: false,
            max_index_bytes: 16 * 1024 * 1024,
            bearer_token_env: None,
        }
    }
}

#[derive(Clone)]
pub struct HttpEndpoint {
    uri: EndpointUri,
    agent: Agent,
    cfg: HttpConfig,
    auth: Option<Arc<str>>,
}

impl HttpEndpoint {
    pub fn new(uri: EndpointUri, cfg: HttpConfig) -> Result<Self> {
        if !uri.scheme().is_http() {
            return Err(TransferError::InvalidUri(format!("not http(s): {uri}")));
        }
        let auth = match &cfg.bearer_token_env {
            None => None,
            Some(var) => {
                let bad = |w| TransferError::InvalidConfig(format!("bearer env '{var}' {w}"));
                let tok = std::env::var(var).map_err(|_| bad("is not set"))?;
                let tok = tok.trim();
                if tok.is_empty() {
                    return Err(bad("is empty"));
                }
                Some(Arc::<str>::from(format!("Bearer {tok}")))
            }
        };
        let dav = cfg.webdav_mkcol || cfg.upload_mode == HttpUploadMode::WebDavMove;
        let agent = build_agent(cfg.timeout, dav, None);
        Ok(Self {
            uri,
            agent,
            cfg,
            auth,
        })
    }
    fn builder(&self, m: &str, url: &str, hdrs: &[(&str, &str)]) -> Builder {
        let mut b = Request::builder().method(m).uri(url);
        b = b.header("Accept-Encoding", "identity");
        if let Some(a) = &self.auth {
            b = b.header("Authorization", a.as_ref());
        }
        for &(k, v) in hdrs {
            b = b.header(k, v);
        }
        b
    }
    fn send(&self, m: &str, url: &str, hdrs: &[(&str, &str)]) -> Result<Response<Body>> {
        let bad = |e| TransferError::InvalidUri(format!("{m} {url}: {e}"));
        let req = self.builder(m, url, hdrs).body(()).map_err(bad)?;
        self.agent.run(req).map_err(|e| ureq_err(m, url, e))
    }
    fn upload(&self, m: &str, url: &str, len: u64, h: AssetId, r: &mut dyn Read) -> Result<u16> {
        let (ls, hs) = (len.to_string(), h.to_hex());
        let hdrs = [
            ("Content-Type", "application/octet-stream"),
            ("Content-Length", ls.as_str()),
            (HEADER_BLAKE3, hs.as_str()),
        ];
        let bad = |e| TransferError::InvalidUri(format!("{m} {url}: {e}"));
        let body = SendBody::from_reader(r);
        let req = self.builder(m, url, &hdrs).body(body).map_err(bad)?;
        let mut resp = self.agent.run(req).map_err(|e| ureq_err(m, url, e))?;
        drain(&mut resp);
        Ok(resp.status().as_u16())
    }
    fn mkcol_parents(&self, key: &RelPath) -> Result<()> {
        let mut acc = String::new();
        for seg in key.parent_dir().split('/').filter(|s| !s.is_empty()) {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(seg);
            let url = dir_url(self.uri.join_key(&RelPath::parse(&acc)?)?);
            let st = self.send("MKCOL", &url, &[])?.status().as_u16();
            if !matches!(st, 200 | 201 | 204 | 405) {
                return Err(TransferError::Http(st, format!("MKCOL {url}")));
            }
        }
        Ok(())
    }
    fn buffer_full(&self, url: &str, len: Option<u64>, max: u64) -> Result<Arc<dyn ByteSource>> {
        if len.is_some_and(|l| l > max) {
            return Err(TransferError::RangeUnsupported(format!("{url} > {max}B")));
        }
        let mut resp = self.send("GET", url, &[])?;
        check_ok(resp.status().as_u16(), url, "GET")?;
        let cl = content_len(resp.headers()).or(len);
        let data = read_bounded(&mut resp.body_mut().as_reader(), max, url)?;
        if cl.is_some_and(|exp| data.len() as u64 != exp) {
            let m = format!("{url}: expected {cl:?}, got {}", data.len());
            return Err(TransferError::SizeMismatch(m));
        }
        Ok(Arc::new(MemorySource::from(data)))
    }
    fn open_range(&self, key: &RelPath, exp: Option<&str>, fb: bool) -> Result<OpenedRandom> {
        let url = self.uri.join_key(key)?;
        let head = self.send("HEAD", &url, &[])?;
        check_ok(head.status().as_u16(), &url, "HEAD")?;
        let mut len = content_len(head.headers());
        let mut etag = hdr(head.headers(), "etag").map(str::to_owned);
        let ar = hdr(head.headers(), "accept-ranges").map(|s| s.trim().to_ascii_lowercase());
        drop(head);
        check_etag(key, exp, etag.as_deref())?;
        let empty = |etag| {
            Ok(OpenedRandom {
                source: Arc::new(MemorySource::from(Vec::new())),
                etag,
            })
        };
        if len == Some(0) {
            return empty(etag.or_else(|| exp.map(str::to_owned)));
        }
        let ok = match ar.as_deref() {
            Some(v) if v.split(',').any(|t| t.trim() == "bytes") => true,
            Some("none") => false,
            _ => {
                let mut p = self.send("GET", &url, &[("Range", "bytes=0-0")])?;
                let cr = hdr(p.headers(), "content-range").and_then(parse_content_range);
                match (p.status().as_u16(), cr) {
                    (206, Some(ContentRange::Bytes(0, 0, tot))) => {
                        let pet = hdr(p.headers(), "etag").map(str::to_owned);
                        check_etag(key, exp, pet.as_deref())?;
                        len = tot.or_else(|| len.filter(|_| pet.is_none() || pet == etag));
                        etag = pet.or(etag);
                        let _ = p.body_mut().as_reader().read(&mut [0u8; 1]);
                        true
                    }
                    (416, Some(ContentRange::Unsatisfied(0))) => {
                        return empty(etag.or_else(|| exp.map(str::to_owned)));
                    }
                    _ => false,
                }
            }
        };
        if ok {
            let etag = etag.or_else(|| exp.map(str::to_owned));
            let fetcher = HttpFetcher(self.clone(), url);
            let source = Arc::new(RangeSource {
                fetcher,
                len,
                etag: etag.clone(),
            });
            return Ok(OpenedRandom { source, etag });
        }
        match (fb, self.cfg.range_fallback) {
            (true, RangeFallbackPolicy::BufferFull(max)) => Ok(OpenedRandom {
                source: self.buffer_full(&url, len, max)?,
                etag,
            }),
            _ => Err(TransferError::RangeUnsupported(url)),
        }
    }
}

impl SourceEndpoint for HttpEndpoint {
    fn uri(&self) -> &EndpointUri {
        &self.uri
    }
    fn concurrency(&self) -> usize {
        self.cfg.concurrency.clamp(1, MAX_CONCURRENCY)
    }
    fn list(&self, inm: Option<&str>) -> Result<ListingResult> {
        let url = dir_url(self.uri.as_str().to_owned());
        let hdrs: Vec<_> = inm.into_iter().map(|e| ("If-None-Match", e)).collect();
        let mut resp = self.send("GET", &url, &hdrs)?;
        let st = resp.status().as_u16();
        if st == 304 {
            return Ok(ListingResult::NotModified);
        }
        check_ok(st, &url, "list")?;
        let etag = hdr(resp.headers(), "etag").map(str::to_owned);
        let ct = hdr(resp.headers(), "content-type").unwrap_or("");
        let is_json = ct.to_ascii_lowercase().contains("json");
        let max = self.cfg.max_index_bytes;
        let raw = read_bounded(&mut resp.body_mut().as_reader(), max, &url);
        let bytes = raw.map_err(|e| match e {
            TransferError::RangeUnsupported(m) => TransferError::Io(m, false),
            other => other,
        })?;
        let bad_u = |e| TransferError::Io(format!("list UTF-8: {e}"), false);
        let text = String::from_utf8(bytes).map_err(bad_u)?;
        let t = text.trim_start();
        let entries = if is_json || t.starts_with(['[', '{']) {
            parse_json_listing(&text, &url)?
        } else {
            let mut out = Vec::new();
            for k in parse_html_index_links(&text) {
                if let Some(m) = SourceEndpoint::stat(self, &k)? {
                    out.push(m);
                }
            }
            out
        };
        Ok(ListingResult::Entries { entries, etag })
    }
    fn probe(&self) -> Result<()> {
        let resp = self.send("HEAD", self.uri.as_str(), &[])?;
        let st = resp.status().as_u16();
        if (200..=299).contains(&st) {
            return Ok(());
        }
        if matches!(st, 404 | 405 | 501) {
            return self.list(None).map(|_| ());
        }
        check_ok(st, self.uri.as_str(), "HEAD")
    }
    fn stat(&self, key: &RelPath) -> Result<Option<EntryMeta>> {
        let url = self.uri.join_key(key)?;
        let resp = self.send("HEAD", &url, &[])?;
        let st = resp.status().as_u16();
        if st == 404 {
            return Ok(None);
        }
        check_ok(st, &url, "HEAD")?;
        Ok(Some(entry_from_headers(key.to_string(), resp.headers())))
    }
    fn open_stream(&self, key: &RelPath) -> Result<OpenedStream> {
        let url = self.uri.join_key(key)?;
        let resp = self.send("GET", &url, &[])?;
        check_ok(resp.status().as_u16(), &url, "GET")?;
        let meta = entry_from_headers(key.to_string(), resp.headers());
        let reader = Box::new(resp.into_body().into_reader());
        Ok(OpenedStream { reader, meta })
    }
    fn open_random(&self, key: &RelPath) -> Result<Arc<dyn ByteSource>> {
        self.open_range(key, None, true).map(|o| o.source)
    }
    fn open_random_checked(&self, key: &RelPath, et: Option<&str>) -> Result<OpenedRandom> {
        self.open_range(key, et, false)
    }
    fn remove(&self, key: &RelPath) -> Result<()> {
        let url = self.uri.join_key(key)?;
        let st = self.send("DELETE", &url, &[])?.status().as_u16();
        check_ok(st, &url, "DELETE")
    }
}

impl DestEndpoint for HttpEndpoint {
    fn uri(&self) -> &EndpointUri {
        &self.uri
    }
    fn concurrency(&self) -> usize {
        self.cfg.concurrency.clamp(1, MAX_CONCURRENCY)
    }
    fn stat(&self, key: &RelPath) -> Result<Option<EntryMeta>> {
        SourceEndpoint::stat(self, key)
    }
    fn open_staged(&self, _: &RelPath) -> Result<Box<dyn StagedSink>> {
        let tmp = tempfile::Builder::new().prefix(STAGING_PREFIX).tempfile();
        let stage = TempStage {
            tmp: tmp.map_err(|e| io_err("http stage", e))?,
            written: 0,
        };
        Ok(Box::new(HttpSink(self.clone(), stage)))
    }
}

pub(crate) trait RangeFetcher: Send + Sync {
    fn get_range(&self, hdrs: &[(&str, &str)]) -> Result<Response<Body>>;
    fn label(&self) -> &str;
    fn etag_eq(&self, exp: &str, got: &str) -> bool {
        exp == got
    }
}
struct HttpFetcher(HttpEndpoint, String);
impl RangeFetcher for HttpFetcher {
    fn get_range(&self, hdrs: &[(&str, &str)]) -> Result<Response<Body>> {
        self.0.send("GET", &self.1, hdrs)
    }
    fn label(&self) -> &str {
        &self.1
    }
}
pub(crate) struct RangeSource<F> {
    pub fetcher: F,
    pub len: Option<u64>,
    pub etag: Option<String>,
}
impl<F: RangeFetcher> ByteSource for RangeSource<F> {
    fn len(&self) -> Option<u64> {
        self.len
    }
    fn is_seekable(&self) -> bool {
        true
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> ImgResult<usize> {
        let want = match self.len {
            Some(l) if off >= l => return Ok(0),
            Some(l) => buf.len().min((l - off).min(usize::MAX as u64) as usize),
            None => buf.len(),
        };
        if want == 0 {
            return Ok(0);
        }
        let err = |m: String| to_img_io(IoErrorKind::Other, m, Some(off));
        let ioe = |e: io::Error| to_img_io(e.kind().into(), e.to_string(), Some(off));
        let end = off.saturating_add(want as u64 - 1);
        let range = format!("bytes={off}-{end}");
        let mut hdrs = vec![("Range", range.as_str())];
        if let Some(et) = &self.etag {
            hdrs.push(("If-Match", et.as_str()));
        }
        let lbl = self.fetcher.label();
        let mut resp = self.fetcher.get_range(&hdrs).map_err(|e| match e {
            TransferError::EtagChanged(m) => err(format!("{ETAG_CHANGED}: {m}")),
            other => err(other.to_string()),
        })?;
        let st = resp.status().as_u16();
        let cr = hdr(resp.headers(), "content-range").and_then(parse_content_range);
        if st == 412 {
            return Err(err(format!("{ETAG_CHANGED} (412) for {lbl}")));
        }
        if st == 416 && matches!(cr, Some(ContentRange::Unsatisfied(t)) if off >= t) {
            return Ok(0);
        }
        if st != 206 {
            return Err(err(format!("expected 206, got {st} for {lbl}")));
        }
        if let (Some(exp), Some(got)) = (&self.etag, hdr(resp.headers(), "etag"))
            && !self.fetcher.etag_eq(exp, got)
        {
            return Err(err(format!("{ETAG_CHANGED} ({exp} -> {got})")));
        }
        let Some(ContentRange::Bytes(s, ce, _)) = cr else {
            return Err(err("missing/invalid Content-Range".into()));
        };
        if s != off || ce > end {
            return Err(err(format!("unexpected Content-Range {s}-{ce}")));
        }
        let n = (ce - s + 1) as usize;
        let mut r = resp.body_mut().as_reader();
        r.read_exact(&mut buf[..n]).map_err(ioe)?;
        if r.read(&mut [0u8; 1]).map_err(ioe)? != 0 {
            return Err(err("206 body exceeded Content-Range".into()));
        }
        Ok(n)
    }
}

struct HttpSink(HttpEndpoint, TempStage);
impl ByteSink for HttpSink {
    fn write_chunk(&mut self, chunk: &[u8]) -> ImgResult<()> {
        self.1.write(chunk)
    }
    fn finish(&mut self) -> ImgResult<()> {
        self.1.flush(false)
    }
}
impl StagedSink for HttpSink {
    fn bytes_written(&self) -> u64 {
        self.1.written
    }
    fn commit(
        mut self: Box<Self>,
        key: &RelPath,
        exp: u64,
        hash: AssetId,
        col: CollisionPolicy,
    ) -> Result<CommitOutcome> {
        self.1.check_len(key, exp)?;
        let Some(target) = resolve_target(&self.0, key, exp, hash, col)? else {
            return Ok(CommitOutcome::SkippedSameHash(key.clone()));
        };
        if self.0.cfg.webdav_mkcol {
            self.0.mkcol_parents(&target)?;
        }
        let (ep, n, f) = (&self.0, self.1.written, self.1.tmp.as_file_mut());
        f.seek(SeekFrom::Start(0)).map_err(|e| io_err("seek", e))?;
        let dst = ep.uri.join_key(&target)?;
        if ep.cfg.upload_mode != HttpUploadMode::WebDavMove {
            let m = match ep.cfg.upload_mode {
                HttpUploadMode::Post => "POST",
                _ => "PUT",
            };
            check_ok(ep.upload(m, &dst, n, hash, f)?, &dst, m)?;
            return Ok(CommitOutcome::Committed(target, n));
        }
        let part = ep.uri.join_key(&staging_key(&target)?)?;
        let ow = if col == CollisionPolicy::Overwrite {
            "T"
        } else {
            "F"
        };
        let res = (|| {
            check_ok(ep.upload("PUT", &part, n, hash, f)?, &part, "stage PUT")?;
            let hdrs = [("Destination", dst.as_str()), ("Overwrite", ow)];
            let mut mv = ep.send("MOVE", &part, &hdrs)?;
            drain(&mut mv);
            match mv.status().as_u16() {
                412 => Err(TransferError::Collision(target.to_string())),
                s => check_ok(s, &dst, "MOVE"),
            }
        })();
        if res.is_err() {
            let _ = ep.send("DELETE", &part, &[]);
        }
        res.map(|()| CommitOutcome::Committed(target, n))
    }
}

pub(crate) fn build_agent(timeout: Duration, non_std: bool, max_redirects: Option<u32>) -> Agent {
    let t = Some(timeout);
    let mut b = Agent::config_builder()
        .http_status_as_error(false)
        .allow_non_standard_methods(non_std)
        .redirect_auth_headers(RedirectAuthHeaders::Never)
        .timeout_connect(t)
        .timeout_per_read(t)
        .timeout_per_write(t)
        .accept_encoding("identity")
        .max_idle_connections(128)
        .max_idle_connections_per_host(32)
        .max_idle_age(Duration::from_secs(60))
        .no_delay(true)
        .input_buffer_size(256 * 1024)
        .output_buffer_size(256 * 1024);
    if let Some(n) = max_redirects {
        b = b.max_redirects(n);
    }
    b.build().into()
}
pub(crate) fn resolve_target(
    ep: &dyn SourceEndpoint,
    key: &RelPath,
    exp: u64,
    hash: AssetId,
    col: CollisionPolicy,
) -> Result<Option<RelPath>> {
    let clash = || Err(TransferError::Collision(key.to_string()));
    match col {
        CollisionPolicy::Overwrite => Ok(Some(key.clone())),
        CollisionPolicy::Fail => match ep.stat(key)? {
            Some(_) => clash(),
            None => Ok(Some(key.clone())),
        },
        CollisionPolicy::SkipIfSameHash => {
            let Some(ex) = ep.stat(key)? else {
                return Ok(Some(key.clone()));
            };
            if ex.size_bytes.is_some_and(|s| s != exp) {
                return clash();
            }
            let same = match ex.blake3 {
                Some(h) => h == hash,
                None => {
                    let mut s = ep.open_stream(key)?;
                    let got = hash_reader(&mut s.reader).map_err(|e| io_err("hash", e))?;
                    got == (hash, exp)
                }
            };
            if same { Ok(None) } else { clash() }
        }
        CollisionPolicy::AutoSuffix => {
            let (mut cand, mut n) = (key.clone(), 0u32);
            while ep.stat(&cand)?.is_some() {
                n += 1;
                if n > MAX_COLLISION_SUFFIX {
                    return clash();
                }
                cand = key.with_numeric_suffix(n)?;
            }
            Ok(Some(cand))
        }
    }
}
pub(crate) fn check_etag(key: &RelPath, exp: Option<&str>, got: Option<&str>) -> Result<()> {
    match (exp, got) {
        (Some(e), Some(g)) if e != g => {
            Err(TransferError::EtagChanged(format!("{key}: {e} -> {g}")))
        }
        _ => Ok(()),
    }
}
pub(crate) fn next_nonce() -> (u32, u64, u64) {
    let (pid, seq) = (std::process::id(), PART_SEQ.fetch_add(1, Ordering::Relaxed));
    (pid, seq, RandomState::new().hash_one((pid, seq)))
}
fn staging_key(target: &RelPath) -> Result<RelPath> {
    let (pid, seq, nonce) = next_nonce();
    let name = format!("{STAGING_PREFIX}{pid}-{seq}-{nonce:016x}");
    let p = target.parent_dir();
    let sep = if p.is_empty() { "" } else { "/" };
    RelPath::parse(&format!("{p}{sep}{name}"))
}
pub(crate) fn drain(resp: &mut Response<Body>) {
    let mut r = resp.body_mut().as_reader().take(4096);
    let _ = io::copy(&mut r, &mut io::sink());
}
fn dir_url(mut u: String) -> String {
    if !u.ends_with('/') && !u.contains('?') {
        u.push('/');
    }
    u
}
pub(crate) fn check_ok(st: u16, url: &str, op: &str) -> Result<()> {
    match st {
        200..=299 => Ok(()),
        404 => Err(TransferError::NotFound(url.to_owned())),
        _ => Err(TransferError::Http(st, format!("{op} {url}"))),
    }
}
pub(crate) fn hdr<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get(name)?.to_str().ok()
}
pub(crate) fn content_len(h: &HeaderMap) -> Option<u64> {
    hdr(h, "content-length")?.trim().parse().ok()
}
fn entry_from_headers(key: String, h: &HeaderMap) -> EntryMeta {
    let bh = hdr(h, HEADER_BLAKE3).and_then(|s| AssetId::from_hex(s.trim()).ok());
    EntryMeta {
        key,
        size_bytes: content_len(h),
        mtime_ns: None,
        etag: hdr(h, "etag").map(str::to_owned),
        blake3: bh,
    }
}
pub(crate) fn read_bounded(r: &mut dyn Read, max: u64, ctx: &str) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut lim = r.take(max.saturating_add(1));
    lim.read_to_end(&mut out).map_err(|e| io_err(ctx, e))?;
    if out.len() as u64 > max {
        return Err(TransferError::RangeUnsupported(format!("{ctx} > {max}B")));
    }
    Ok(out)
}
pub(crate) fn ureq_err(m: &str, url: &str, e: ureq::Error) -> TransferError {
    use ureq::Error::*;
    let retry = matches!(e, Timeout(_) | Io(_) | ConnectionFailed | HostNotFound);
    TransferError::Io(format!("{m} {url}: {e}"), retry)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContentRange {
    Bytes(u64, u64, Option<u64>),
    Unsatisfied(u64),
}
pub(crate) fn parse_content_range(s: &str) -> Option<ContentRange> {
    let (span, tot) = s.trim().strip_prefix("bytes ")?.split_once('/')?;
    if span == "*" {
        return Some(ContentRange::Unsatisfied(tot.parse().ok()?));
    }
    let (a, b) = span.split_once('-')?;
    let (start, end): (u64, u64) = (a.parse().ok()?, b.parse().ok()?);
    let total = (tot != "*").then(|| tot.parse().ok()).flatten();
    if tot != "*" && total.is_none() {
        return None;
    }
    let ok = start <= end && total.is_none_or(|t| end < t);
    ok.then_some(ContentRange::Bytes(start, end, total))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum JsonListing {
    Array(Vec<EntryMeta>),
    Wrapped { entries: Vec<EntryMeta> },
}
fn parse_json_listing(text: &str, url: &str) -> Result<Vec<EntryMeta>> {
    let bad = |e| TransferError::Io(format!("list JSON {url}: {e}"), false);
    let raw = match serde_json::from_str::<JsonListing>(text).map_err(bad)? {
        JsonListing::Array(v) | JsonListing::Wrapped { entries: v } => v,
    };
    let mut out = Vec::with_capacity(raw.len());
    for e in raw {
        if !RelPath::parse(&e.key)?
            .file_name()
            .starts_with(STAGING_PREFIX)
        {
            out.push(e);
        }
    }
    out.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(out)
}
fn parse_html_index_links(html: &str) -> Vec<RelPath> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let pat = r#"(?i)<a\s+[^>]*href\s*=\s*["']([^"']+)["']"#;
    let re = RE.get_or_init(|| Regex::new(pat).unwrap());
    let mut out = Vec::new();
    for cap in re.captures_iter(html) {
        let c = cap[1].split(['?', '#']).next().unwrap_or("");
        if c.is_empty() || c.starts_with('/') || c.ends_with('/') || c.contains("://") {
            continue;
        }
        if let Ok(dec) = percent_decode_utf8(c)
            && let Ok(rel) = RelPath::parse(&dec)
            && !rel.file_name().starts_with(STAGING_PREFIX)
            && !out.contains(&rel)
        {
            out.push(rel);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range_parser() {
        assert_eq!(
            parse_content_range("bytes 0-99/1000"),
            Some(ContentRange::Bytes(0, 99, Some(1000)))
        );
        assert_eq!(
            parse_content_range("bytes 10-10/*"),
            Some(ContentRange::Bytes(10, 10, None))
        );
        assert_eq!(
            parse_content_range("bytes */0"),
            Some(ContentRange::Unsatisfied(0))
        );
        assert_eq!(parse_content_range("bytes 100-50/1000"), None);
        assert_eq!(parse_content_range("bytes 0-100/100"), None);
        assert_eq!(parse_content_range("bytes 0-10/abc"), None);
    }

    #[test]
    fn html_index_decodes_hrefs_and_skips_unsafe_entries() {
        let html = r#"
            <a href="../">Parent</a>
            <a href="?C=N;O=D">Name</a>
            <a href="sub/">sub/</a>
            <a href="sub/?C=N">sub-q/</a>
            <a href="/abs/x.jpg">abs</a>
            <a href="https://evil.example/a.jpg">ext</a>
            <a href="%2e%2e/etc/passwd">dotdot</a>
            <a href="bad%00.jpg">nul</a>
            <a href="a%5cb.jpg">bs</a>
            <a href="dir%2F">enc-dir</a>
            <a href="IMG_0001.JPG">IMG_0001.JPG</a>
            <a href="IMG%200002.JPG?dl=1">IMG 0002.JPG</a>
            <a href="caf%C3%A9.jpg">café.jpg</a>
            <a href=".mudroom-part-1">tmp</a>
        "#;
        assert_eq!(
            parse_html_index_links(html),
            vec![
                RelPath::parse("IMG_0001.JPG").unwrap(),
                RelPath::parse("IMG 0002.JPG").unwrap(),
                RelPath::parse("café.jpg").unwrap(),
            ]
        );
    }

    #[test]
    fn staging_key_includes_pid_seq_and_unique_hex_nonce() {
        let target = RelPath::parse("nested/dir/photo.dng").unwrap();
        let a = staging_key(&target).unwrap();
        let b = staging_key(&target).unwrap();
        assert_eq!(a.parent_dir(), "nested/dir");
        assert_ne!(a, b);
        let pid = std::process::id().to_string();
        let mut nonces = Vec::new();
        for k in [&a, &b] {
            let rest = k.file_name().strip_prefix(STAGING_PREFIX).unwrap();
            let parts: Vec<&str> = rest.split('-').collect();
            assert_eq!(parts.len(), 3, "got {rest}");
            assert_eq!(parts[0], pid);
            assert!(parts[1].parse::<u64>().is_ok());
            assert_eq!(parts[2].len(), 16);
            assert!(parts[2].chars().all(|c| c.is_ascii_hexdigit()));
            nonces.push(parts[2].to_owned());
        }
        assert_ne!(nonces[0], nonces[1]);
        let root = staging_key(&RelPath::parse("photo.dng").unwrap()).unwrap();
        assert_eq!(root.parent_dir(), "");
    }
}
