//! Shared cloud REST/auth layer and object-storage / cloud-drive adapters
//! (`s3://`, `gs://`, `az://`, `gdrive://`, `dropbox://`, `box://`, `onedrive://`).

pub mod auth;
pub mod azure;
pub mod box_drive;
mod drive_io;
pub mod dropbox;
pub mod gcs;
pub mod gdrive;
pub mod onedrive;
pub mod s3;

use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::marker::PhantomData;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use libimg_core::{ImgError, ImgResult, IoErrorKind};
use libimg_io::{ByteSink, ByteSource, CancellationToken, MemorySource};
use mudroom_core::*;
use roxmltree::{Document, Node};
use ureq::{Agent, Body, http::HeaderMap, http::Request, http::Response};
use url::Url;

use crate::http::{
    RangeFetcher, RangeSource, build_agent, check_etag, check_ok, content_len, drain, hdr,
    read_bounded, resolve_target, ureq_err,
};
use crate::{
    CommitOutcome, DestEndpoint, HttpConfig, ListingResult, OpenedRandom, OpenedStream,
    RangeFallbackPolicy, STAGING_PREFIX, SourceEndpoint, StagedSink, TempStage, img_err, io_err,
    to_img_io,
};
use auth::{CloudAuth, Kv, SignInput, Signed, bad_cfg, enc_query, sha256_hex};

pub use auth::{
    AZURE_API_VERSION, AzureAuth, OAuth2Cache, OAuth2Credentials, OAuth2Defaults, SigV4Signer,
    SignInput as SigV4Input, TokenProvider, UNSIGNED_PAYLOAD,
};
pub use {
    azure::AzureEndpoint, box_drive::BoxEndpoint, dropbox::DropboxEndpoint, gcs::GcsEndpoint,
    gdrive::GDriveEndpoint, onedrive::OneDriveEndpoint, s3::S3Endpoint,
};

pub(crate) const MAX_LIST_PAGES: usize = 10_000;
pub(crate) const MAX_RETRY_DELAY: Duration = Duration::from_secs(5);
type Origin = (EndpointScheme, String, u16);
pub(crate) type Cancel<'a> = Option<&'a CancellationToken>;
pub(crate) type Req<'a> = (&'a str, &'a str, &'a [Kv<'a>], &'a [Kv<'a>], &'a [u8]);

/// Non-secret runtime options shared by cloud endpoints (never carries HTTP bearer tokens).
#[derive(Debug, Clone, Copy)]
pub struct CloudOptions {
    pub timeout: Duration,
    pub concurrency: usize,
    pub range_fallback: RangeFallbackPolicy,
    pub max_index_bytes: u64,
    pub part_size: usize,
    pub max_retries: u32,
    pub retry_base: Duration,
}
impl Default for CloudOptions {
    fn default() -> Self {
        Self::from_http(&HttpConfig::default(), &CloudConfig::default())
    }
}
impl CloudOptions {
    pub fn from_http(http: &HttpConfig, cloud: &CloudConfig) -> Self {
        Self {
            timeout: http.timeout,
            concurrency: http.concurrency,
            range_fallback: http.range_fallback,
            max_index_bytes: http.max_index_bytes,
            part_size: cloud.part_size,
            max_retries: cloud.max_retries,
            retry_base: Duration::from_millis(50),
        }
    }
    pub fn validate(&self) -> Result<()> {
        if !(1..=MAX_CHUNK_BYTES).contains(&self.part_size) {
            return Err(bad_cfg("cloud part_size must be 1..=64MiB"));
        }
        if self.max_retries > MAX_CLOUD_RETRIES {
            return Err(bad_cfg("cloud max_retries must be 0..=10"));
        }
        Ok(())
    }
}

pub(crate) fn redact(url: &str) -> &str {
    url.split('?').next().unwrap_or(url)
}
pub(crate) fn bad_io(m: impl Into<String>, retry: bool) -> TransferError {
    TransferError::Io(m.into(), retry)
}
pub(crate) fn check_cancel(c: Cancel<'_>, ctx: &str) -> Result<()> {
    c.map_or(Ok(()), |t| t.check(ctx).map_err(|e| img_err(ctx, e)))
}

pub(crate) fn parse_retry_after_value(raw: &str) -> Option<Duration> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(secs) = s.parse::<u64>() {
        return Some(Duration::from_secs(secs).min(MAX_RETRY_DELAY));
    }
    if let Ok(secs) = s.parse::<f64>()
        && secs.is_finite()
        && secs >= 0.0
    {
        return Some(Duration::from_secs_f64(
            secs.min(MAX_RETRY_DELAY.as_secs_f64()),
        ));
    }
    let dt = DateTime::parse_from_rfc2822(s).ok()?;
    let delta = dt.with_timezone(&Utc).signed_duration_since(Utc::now());
    Some(
        delta
            .to_std()
            .unwrap_or(Duration::ZERO)
            .min(MAX_RETRY_DELAY),
    )
}

pub(crate) fn extract_retry_after(resp: &mut Response<Body>) -> Option<Duration> {
    if let Some(ra) = hdr(resp.headers(), "retry-after").and_then(parse_retry_after_value) {
        drain(resp);
        return Some(ra);
    }
    let st = resp.status().as_u16();
    let is_json = hdr(resp.headers(), "content-type")
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("json"));
    if st == 429 && is_json {
        if let Ok(raw) = read_bounded(&mut resp.body_mut().as_reader(), 8 * 1024, "retry_after")
            && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&raw)
        {
            let ra = val
                .get("retry_after")
                .or_else(|| val.get("error").and_then(|e| e.get("retry_after")));
            if let Some(secs) = ra.and_then(|v| v.as_u64()) {
                return Some(Duration::from_secs(secs).min(MAX_RETRY_DELAY));
            }
            if let Some(secs) = ra.and_then(|v| v.as_f64())
                && secs.is_finite()
                && secs >= 0.0
            {
                return Some(Duration::from_secs_f64(
                    secs.min(MAX_RETRY_DELAY.as_secs_f64()),
                ));
            }
        }
        drain(resp);
        return None;
    }
    drain(resp);
    None
}

/// Origin-pinned, redirect-disabled (`max_redirects = 0`) pooled HTTP client for cloud REST APIs.
#[derive(Clone)]
pub(crate) struct CloudHttp {
    agent: Agent,
    origin: Origin,
    scheme_host: String,
    host: String,
    base_path: String,
    auth: CloudAuth,
    pub opts: CloudOptions,
}
impl CloudHttp {
    pub fn new(base: &str, auth: CloudAuth, opts: CloudOptions) -> Result<Self> {
        opts.validate()?;
        let ep = EndpointUri::parse_http_base(base)?;
        let origin = ep.http_origin().expect("http(s) origin");
        let u = Url::parse(ep.as_str()).expect("validated URL");
        let h = u.host_str().expect("validated host");
        let host = u.port().map_or_else(|| h.into(), |p| format!("{h}:{p}"));
        Ok(Self {
            agent: build_agent(opts.timeout, false, Some(0)),
            origin,
            scheme_host: format!("{}://{host}", u.scheme()),
            host,
            base_path: u.path().trim_end_matches('/').to_owned(),
            auth,
            opts,
        })
    }
    pub fn path(&self, rel: &str) -> String {
        match (self.base_path.as_str(), rel.trim_start_matches('/')) {
            ("", "") => "/".into(),
            (b, "") => b.into(),
            (b, p) => format!("{b}/{p}"),
        }
    }
    pub fn label(&self, path: &str) -> String {
        format!("{}{path}", self.scheme_host)
    }
    pub fn check_origin(&self, raw: &str) -> Result<()> {
        let orig = EndpointUri::parse(raw).ok().and_then(|u| u.http_origin());
        let no_user = Url::parse(raw).is_ok_and(|u| u.username().is_empty());
        if !no_user || orig.as_ref() != Some(&self.origin) {
            let m = format!("refusing cross-origin cloud URL {}", redact(raw));
            return Err(TransferError::InvalidUri(m));
        }
        Ok(())
    }
    pub fn send(&self, (m, path, q, hdrs, body): Req<'_>, c: Cancel<'_>) -> Result<Response<Body>> {
        let (cq, sas, base) = (enc_query(q), self.auth.sas(), self.label(path));
        let url = match (cq.is_empty(), sas) {
            (false, Some(s)) => format!("{base}?{cq}&{s}"),
            (false, None) => format!("{base}?{cq}"),
            (true, Some(s)) => format!("{base}?{s}"),
            (true, None) => base,
        };
        let ph = matches!(self.auth, CloudAuth::SigV4(_)).then(|| sha256_hex(body));
        self.run(
            &url,
            (m, hdrs, body),
            Some((path, q, ph.as_deref().unwrap_or(""))),
            c,
        )
    }
    /// Send to a same-origin session URL (e.g. GCS resumable `Location`) preserving its query.
    pub fn send_url(
        &self,
        url: &str,
        req: (&str, &[Kv<'_>], &[u8]),
        c: Cancel<'_>,
    ) -> Result<Response<Body>> {
        self.run(url, req, None, c)
    }
    pub fn send_ok(&self, req: Req<'_>, op: &str, c: Cancel<'_>) -> Result<()> {
        let mut r = self.send(req, c)?;
        drain(&mut r);
        check_ok(r.status().as_u16(), &self.label(req.1), op)
    }
    pub fn send_text(&self, req: Req<'_>, op: &str, c: Cancel<'_>) -> Result<String> {
        let mut r = self.send(req, c)?;
        check_ok(r.status().as_u16(), &self.label(req.1), op)?;
        self.read_text(&mut r, op)
    }
    pub fn read_text(&self, r: &mut Response<Body>, ctx: &str) -> Result<String> {
        let raw = read_bounded(
            &mut r.body_mut().as_reader(),
            self.opts.max_index_bytes,
            ctx,
        );
        let raw = raw.map_err(|e| match e {
            TransferError::RangeUnsupported(m) => bad_io(m, false),
            other => other,
        })?;
        String::from_utf8(raw).map_err(|e| bad_io(format!("{ctx} UTF-8: {e}"), false))
    }
    fn sign(
        &self,
        (m, hdrs, body): (&str, &[Kv<'_>], &[u8]),
        sig: Option<(&str, &[Kv<'_>], &str)>,
    ) -> Result<Signed> {
        let mk = || {
            let (canonical_uri, query, payload_hash) =
                sig.ok_or_else(|| bad_cfg("session URL requires Bearer or anonymous auth"))?;
            Ok(SignInput {
                method: m,
                canonical_uri,
                query,
                host: &self.host,
                headers: hdrs,
                payload_hash,
                now: DateTime::<Utc>::from(SystemTime::now()),
            })
        };
        match &self.auth {
            CloudAuth::Anonymous => Ok((Vec::new(), None)),
            CloudAuth::Bearer(tp) => {
                let t = tp.token()?;
                Ok((
                    vec![("authorization".into(), format!("Bearer {t}"))],
                    Some(t),
                ))
            }
            CloudAuth::SigV4(s) => Ok((s.sign(&mk()?), None)),
            CloudAuth::Azure(a) => a.sign(&mk()?, body.len()),
        }
    }
    fn run(
        &self,
        url: &str,
        req: (&str, &[Kv<'_>], &[u8]),
        sig: Option<(&str, &[Kv<'_>], &str)>,
        c: Cancel<'_>,
    ) -> Result<Response<Body>> {
        self.check_origin(url)?;
        let ((m, hdrs, body), lbl) = (req, redact(url));
        let (mut att, mut refreshed) = (0u32, false);
        loop {
            check_cancel(c, "cloud request")?;
            let (ah, tok) = self.sign(req, sig)?;
            let mut b = Request::builder().method(m).uri(url);
            b = b.header("Accept-Encoding", "identity");
            for &(k, v) in hdrs {
                b = b.header(k, v);
            }
            for (k, v) in &ah {
                b = b.header(k.as_str(), v.as_str());
            }
            let bad = |e| TransferError::InvalidUri(format!("{m} {lbl}: {e}"));
            let res = if !body.is_empty() || matches!(m, "PUT" | "POST") {
                let b = b.header("Content-Length", body.len().to_string());
                self.agent.run(b.body(body).map_err(bad)?)
            } else {
                self.agent.run(b.body(()).map_err(bad)?)
            };
            let mut retry_after = None;
            match res.map_err(|e| ureq_err(m, lbl, e)) {
                Ok(mut r) => {
                    let st = r.status().as_u16();
                    if st == 401
                        && !refreshed
                        && tok.as_deref().is_some_and(|t| self.auth.invalidate(t))
                    {
                        drain(&mut r);
                        refreshed = true;
                        continue;
                    }
                    let retry = st == 408 || st == 429 || (st >= 500 && st != 501);
                    if !retry || att >= self.opts.max_retries {
                        return Ok(r);
                    }
                    retry_after = extract_retry_after(&mut r);
                }
                Err(e) if e.is_retryable() && att < self.opts.max_retries => {}
                Err(e) => return Err(e),
            }
            let d = self
                .opts
                .retry_base
                .saturating_mul(1u32 << att.min(10))
                .max(retry_after.unwrap_or(Duration::ZERO))
                .min(MAX_RETRY_DELAY);
            att += 1;
            match c {
                Some(t) if t.wait_timeout(d) => {
                    return Err(TransferError::Cancelled("retry".into()));
                }
                Some(_) => {}
                None => std::thread::sleep(d),
            }
        }
    }
}

pub(crate) struct CloudFetcher {
    pub http: CloudHttp,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub label: String,
    pub gen_id: Option<String>,
}
impl RangeFetcher for CloudFetcher {
    fn get_range(&self, hdrs: &[Kv<'_>]) -> Result<Response<Body>> {
        let q: Vec<_> = self
            .query
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let r = self.http.send(("GET", &self.path, &q, hdrs, &[]), None)?;
        let got = hdr(r.headers(), "x-goog-generation");
        if let (Some(e), Some(g)) = (&self.gen_id, got)
            && e != g
        {
            return Err(TransferError::EtagChanged(format!("generation {e} -> {g}")));
        }
        Ok(r)
    }
    fn label(&self) -> &str {
        &self.label
    }
    fn etag_eq(&self, exp: &str, got: &str) -> bool {
        quote_etag(got) == quote_etag(exp)
    }
}

pub(crate) struct RangeSpec {
    pub len: Option<u64>,
    pub etag: Option<String>,
    pub range_ok: bool,
    pub fetcher: CloudFetcher,
}
pub(crate) trait MultipartSession: Send {
    fn upload_part(&mut self, data: &[u8], c: Cancel<'_>) -> Result<()>;
    fn complete(&mut self, tail: &[u8], total: u64, h: AssetId, c: Cancel<'_>) -> Result<()>;
    fn abort(&mut self);
}
pub(crate) struct SessionGuard(pub Option<Box<dyn MultipartSession>>);
impl Drop for SessionGuard {
    fn drop(&mut self) {
        if let Some(mut s) = self.0.take() {
            s.abort();
        }
    }
}

pub(crate) trait CloudStore: Send + Sync + 'static {
    fn http(&self) -> &CloudHttp;
    fn loc(&self) -> &CloudLocation;
    fn obj_path(&self, key: &RelPath) -> String;
    fn meta_hdr(&self) -> &'static str;
    fn list_page(&self, cursor: Option<&str>) -> Result<(Vec<EntryMeta>, Option<String>)>;
    fn stat_obj(&self, key: &RelPath) -> Result<Option<EntryMeta>> {
        let p = self.obj_path(key);
        let r = self.http().send(("HEAD", &p, &[], &[], &[]), None)?;
        if r.status().as_u16() == 404 {
            return Ok(None);
        }
        check_ok(r.status().as_u16(), &self.http().label(&p), "HEAD")?;
        Ok(Some(meta_from_hdrs(key, r.headers(), self.meta_hdr())))
    }
    fn open_obj(&self, key: &RelPath) -> Result<OpenedStream> {
        let p = self.obj_path(key);
        let r = self.http().send(("GET", &p, &[], &[], &[]), None)?;
        check_ok(r.status().as_u16(), &self.http().label(&p), "GET")?;
        let meta = meta_from_hdrs(key, r.headers(), self.meta_hdr());
        Ok(OpenedStream {
            reader: Box::new(r.into_body().into_reader()),
            meta,
        })
    }
    fn range_spec(&self, key: &RelPath) -> Result<RangeSpec> {
        let (http, path) = (self.http(), self.obj_path(key));
        let label = http.label(&path);
        let r = http.send(("HEAD", &path, &[], &[], &[]), None)?;
        check_ok(r.status().as_u16(), &label, "HEAD")?;
        let ar = hdr(r.headers(), "accept-ranges");
        let fetcher = CloudFetcher {
            http: http.clone(),
            path,
            query: Vec::new(),
            label,
            gen_id: None,
        };
        Ok(RangeSpec {
            len: content_len(r.headers()),
            etag: hdr(r.headers(), "etag").map(quote_etag),
            range_ok: !ar.is_some_and(|s| s.trim().eq_ignore_ascii_case("none")),
            fetcher,
        })
    }
    fn delete_obj(&self, key: &RelPath) -> Result<()> {
        let p = self.obj_path(key);
        self.http()
            .send_ok(("DELETE", &p, &[], &[], &[]), "DELETE", None)
    }
    fn put_single(&self, k: &RelPath, d: &[u8], h: AssetId, c: Cancel<'_>) -> Result<()>;
    fn start_mp(
        &self,
        k: &RelPath,
        h: Option<AssetId>,
        total: Option<u64>,
        c: Cancel<'_>,
    ) -> Result<Box<dyn MultipartSession>>;
}

/// Shared cloud endpoint implementing [`SourceEndpoint`] and [`DestEndpoint`] for a provider tag.
pub struct CloudEndpoint<P> {
    uri: EndpointUri,
    store: Arc<dyn CloudStore>,
    _tag: PhantomData<fn() -> P>,
}
impl<P> Clone for CloudEndpoint<P> {
    fn clone(&self) -> Self {
        Self {
            uri: self.uri.clone(),
            store: Arc::clone(&self.store),
            _tag: PhantomData,
        }
    }
}
impl<P> CloudEndpoint<P> {
    pub(crate) fn wrap(uri: EndpointUri, store: impl CloudStore) -> Self {
        Self {
            uri,
            store: Arc::new(store),
            _tag: PhantomData,
        }
    }
    fn open_range(&self, key: &RelPath, exp: Option<&str>, fb: bool) -> Result<OpenedRandom> {
        let sp = self.store.range_spec(key)?;
        let exp_q = exp.map(quote_etag);
        check_etag(key, exp_q.as_deref(), sp.etag.as_deref())?;
        let etag = sp.etag.or(exp_q);
        let mem = |v: Vec<u8>, etag| OpenedRandom {
            source: Arc::new(MemorySource::from(v)),
            etag,
        };
        if sp.len == Some(0) {
            return Ok(mem(Vec::new(), etag));
        }
        if sp.range_ok {
            let rs = RangeSource {
                fetcher: sp.fetcher,
                len: sp.len,
                etag: etag.clone(),
            };
            return Ok(OpenedRandom {
                source: Arc::new(rs),
                etag,
            });
        }
        let lbl = sp.fetcher.label;
        match (fb, self.store.http().opts.range_fallback) {
            (true, RangeFallbackPolicy::BufferFull(max)) => {
                if sp.len.is_some_and(|l| l > max) {
                    return Err(TransferError::RangeUnsupported(format!("{lbl} > {max}B")));
                }
                let mut s = self.store.open_obj(key)?;
                check_etag(key, etag.as_deref(), s.meta.etag.as_deref())?;
                let cl = s.meta.size_bytes.or(sp.len);
                let data = read_bounded(&mut s.reader, max, &lbl)?;
                if cl.is_some_and(|e| data.len() as u64 != e) {
                    let m = format!("{lbl}: {cl:?} != {}", data.len());
                    return Err(TransferError::SizeMismatch(m));
                }
                Ok(mem(data, s.meta.etag.or(etag)))
            }
            _ => Err(TransferError::RangeUnsupported(lbl)),
        }
    }
    fn upload_spool(
        &self,
        dst: &RelPath,
        st: &mut TempStage,
        h: AssetId,
        c: Cancel<'_>,
    ) -> Result<()> {
        let (total, ps) = (st.written, self.store.http().opts.part_size);
        let f = st.tmp.as_file_mut();
        f.seek(SeekFrom::Start(0)).map_err(|e| io_err("seek", e))?;
        let mut g = SessionGuard(Some(self.store.start_mp(dst, Some(h), Some(total), c)?));
        let cap = usize::try_from(total).unwrap_or(ps).min(ps);
        let (mut buf, mut rem) = (vec![0u8; cap], total);
        while rem > ps as u64 {
            check_cancel(c, "cloud upload")?;
            f.read_exact(&mut buf[..ps])
                .map_err(|e| io_err("stage", e))?;
            g.0.as_mut().unwrap().upload_part(&buf[..ps], c)?;
            rem -= ps as u64;
        }
        check_cancel(c, "cloud upload")?;
        let n = rem as usize;
        f.read_exact(&mut buf[..n])
            .map_err(|e| io_err("stage", e))?;
        g.0.as_mut().unwrap().complete(&buf[..n], total, h, c)?;
        g.0 = None;
        Ok(())
    }
}
impl<P> SourceEndpoint for CloudEndpoint<P> {
    fn uri(&self) -> &EndpointUri {
        &self.uri
    }
    fn concurrency(&self) -> usize {
        self.store.http().opts.concurrency.clamp(1, MAX_CONCURRENCY)
    }
    fn list(&self, inm: Option<&str>) -> Result<ListingResult> {
        let (mut out, mut seen, mut cur) = (Vec::new(), HashSet::new(), None::<String>);
        for _ in 0..MAX_LIST_PAGES {
            let (page, next) = self.store.list_page(cur.as_deref())?;
            for mut e in page {
                let Some(rel) = self.store.loc().strip_prefix(&e.key) else {
                    continue;
                };
                if rel.is_empty() || rel.ends_with('/') {
                    continue;
                }
                let rp = RelPath::parse(rel)?;
                if !rp.file_name().starts_with(STAGING_PREFIX) {
                    e.key = rp.into();
                    out.push(e);
                }
            }
            match next.filter(|t| !t.is_empty()) {
                None => {
                    out.sort_by(|a, b| a.key.cmp(&b.key));
                    let etag = listing_etag(&out);
                    if inm == Some(etag.as_str()) {
                        return Ok(ListingResult::NotModified);
                    }
                    return Ok(ListingResult::Entries {
                        entries: out,
                        etag: Some(etag),
                    });
                }
                Some(t) if !seen.insert(t.clone()) => {
                    return Err(bad_io("repeated cloud listing cursor", false));
                }
                Some(t) => cur = Some(t),
            }
        }
        Err(bad_io("cloud listing exceeded max pages", false))
    }
    fn probe(&self) -> Result<()> {
        self.store.list_page(None).map(|_| ())
    }
    fn stat(&self, key: &RelPath) -> Result<Option<EntryMeta>> {
        self.store.stat_obj(key)
    }
    fn open_stream(&self, key: &RelPath) -> Result<OpenedStream> {
        self.store.open_obj(key)
    }
    fn open_random(&self, key: &RelPath) -> Result<Arc<dyn ByteSource>> {
        self.open_range(key, None, true).map(|o| o.source)
    }
    fn open_random_checked(&self, key: &RelPath, et: Option<&str>) -> Result<OpenedRandom> {
        self.open_range(key, et, false)
    }
    fn remove(&self, key: &RelPath) -> Result<()> {
        self.store.delete_obj(key)
    }
}
impl<P: 'static> DestEndpoint for CloudEndpoint<P> {
    fn uri(&self) -> &EndpointUri {
        &self.uri
    }
    fn concurrency(&self) -> usize {
        self.store.http().opts.concurrency.clamp(1, MAX_CONCURRENCY)
    }
    fn stat(&self, key: &RelPath) -> Result<Option<EntryMeta>> {
        self.store.stat_obj(key)
    }
    fn open_staged(&self, hint: &RelPath) -> Result<Box<dyn StagedSink>> {
        self.open_staged_with(hint, false, None)
    }
    fn open_staged_with(
        &self,
        hint: &RelPath,
        kf: bool,
        c: Cancel<'_>,
    ) -> Result<Box<dyn StagedSink>> {
        Ok(Box::new(CloudSink {
            ep: self.clone(),
            hint: hint.clone(),
            key_final: kf,
            cancel: c.cloned(),
            buf: Vec::new(),
            mode: SinkMode::Buf,
            written: 0,
            hasher: blake3::Hasher::new(),
        }))
    }
}

enum SinkMode {
    Buf,
    Stream(SessionGuard),
    Spool(TempStage),
    Done,
}
struct CloudSink<P> {
    ep: CloudEndpoint<P>,
    hint: RelPath,
    key_final: bool,
    cancel: Option<CancellationToken>,
    buf: Vec<u8>,
    mode: SinkMode,
    written: u64,
    hasher: blake3::Hasher,
}
impl<P> CloudSink<P> {
    fn map_err(&self, e: TransferError) -> ImgError {
        match e {
            TransferError::Cancelled(reason) => ImgError::Cancelled { reason },
            o => {
                let k = match o.is_retryable() {
                    true => IoErrorKind::Other,
                    false => IoErrorKind::InvalidData,
                };
                to_img_io(k, o.to_string(), Some(self.written))
            }
        }
    }
    fn flush_part(&mut self) -> Result<()> {
        let c = self.cancel.as_ref();
        check_cancel(c, "cloud upload")?;
        if matches!(self.mode, SinkMode::Buf) {
            if self.key_final && self.ep.store.stat_obj(&self.hint)?.is_none() {
                let s = self.ep.store.start_mp(&self.hint, None, None, c)?;
                self.mode = SinkMode::Stream(SessionGuard(Some(s)));
            } else {
                let tmp = tempfile::Builder::new().prefix(STAGING_PREFIX).tempfile();
                let mut st = TempStage {
                    tmp: tmp.map_err(|e| io_err("stage", e))?,
                    written: 0,
                };
                st.write(&self.buf).map_err(|e| img_err("stage", e))?;
                self.buf = Vec::new();
                self.mode = SinkMode::Spool(st);
                return Ok(());
            }
        }
        if let SinkMode::Stream(g) = &mut self.mode {
            let res = g.0.as_mut().unwrap().upload_part(&self.buf, c);
            if res.is_err() {
                self.mode = SinkMode::Done; // drops SessionGuard -> aborts immediately
            }
            res?;
            self.buf.clear();
        }
        Ok(())
    }
}
impl<P> ByteSink for CloudSink<P> {
    fn write_chunk(&mut self, mut chunk: &[u8]) -> ImgResult<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        check_cancel(self.cancel.as_ref(), "cloud write").map_err(|e| self.map_err(e))?;
        let ps = self.ep.store.http().opts.part_size;
        while !chunk.is_empty() {
            if let SinkMode::Spool(st) = &mut self.mode {
                st.write(chunk)?;
                self.hasher.update(chunk);
                self.written = self.written.saturating_add(chunk.len() as u64);
                return Ok(());
            }
            if matches!(self.mode, SinkMode::Done) {
                return Err(self.map_err(bad_io("cloud sink closed", false)));
            }
            // Flush only when more bytes remain so the final part is always non-empty.
            if self.buf.len() == ps {
                self.flush_part().map_err(|e| self.map_err(e))?;
                continue;
            }
            let n = chunk.len().min(ps - self.buf.len());
            self.buf.extend_from_slice(&chunk[..n]);
            self.hasher.update(&chunk[..n]);
            self.written = self.written.saturating_add(n as u64);
            chunk = &chunk[n..];
        }
        Ok(())
    }
    fn finish(&mut self) -> ImgResult<()> {
        match &mut self.mode {
            SinkMode::Spool(st) => st.flush(false),
            _ => Ok(()),
        }
    }
}
impl<P> StagedSink for CloudSink<P> {
    fn bytes_written(&self) -> u64 {
        self.written
    }
    fn commit(
        mut self: Box<Self>,
        key: &RelPath,
        exp: u64,
        hash: AssetId,
        col: CollisionPolicy,
    ) -> Result<CommitOutcome> {
        let c = self.cancel.as_ref();
        check_cancel(c, "cloud commit")?;
        if self.written != exp {
            let m = format!("{key}: expected {exp}, got {}", self.written);
            return Err(TransferError::SizeMismatch(m));
        }
        let got = AssetId(self.hasher.finalize());
        if got != hash {
            return Err(TransferError::DigestMismatch(format!(
                "{key}: {hash} != {got}"
            )));
        }
        let Some(dst) = resolve_target(&self.ep, key, exp, hash, col)? else {
            self.mode = SinkMode::Done;
            return Ok(CommitOutcome::SkippedSameHash(key.clone()));
        };
        match std::mem::replace(&mut self.mode, SinkMode::Done) {
            SinkMode::Buf => self.ep.store.put_single(&dst, &self.buf, hash, c)?,
            SinkMode::Stream(mut g) => {
                if dst != self.hint {
                    return Err(TransferError::Collision(dst.to_string()));
                }
                g.0.as_mut().unwrap().complete(&self.buf, exp, hash, c)?;
                g.0 = None;
            }
            SinkMode::Spool(mut st) => self.ep.upload_spool(&dst, &mut st, hash, c)?,
            SinkMode::Done => return Err(bad_io("cloud sink already closed", false)),
        }
        Ok(CommitOutcome::Committed(dst, self.written))
    }
    fn abort(mut self: Box<Self>) {
        self.mode = SinkMode::Done;
    }
}

fn listing_etag(entries: &[EntryMeta]) -> String {
    let mut h = blake3::Hasher::new();
    for e in entries {
        let rec = format!(
            "{}\0{:?}\0{:?}\0{:?}",
            e.key, e.size_bytes, e.mtime_ns, e.etag
        );
        h.update(&(rec.len() as u64).to_le_bytes())
            .update(rec.as_bytes());
    }
    format!("\"{}\"", h.finalize().to_hex())
}
pub(crate) fn quote_etag(s: &str) -> String {
    let s = s.trim();
    match s.starts_with('"') || s.starts_with("W/") {
        true => s.to_owned(),
        false => format!("\"{s}\""),
    }
}
pub(crate) fn rfc3339_ns(s: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(s.trim())
        .ok()?
        .timestamp_nanos_opt()
}
pub(crate) fn rfc2822_ns(s: &str) -> Option<i64> {
    DateTime::parse_from_rfc2822(s.trim())
        .ok()?
        .timestamp_nanos_opt()
}
pub(crate) fn meta_from_hdrs(key: &RelPath, h: &HeaderMap, hash_hdr: &str) -> EntryMeta {
    EntryMeta {
        key: key.to_string(),
        size_bytes: content_len(h),
        mtime_ns: hdr(h, "last-modified").and_then(rfc2822_ns),
        etag: hdr(h, "etag").map(quote_etag),
        blake3: hdr(h, hash_hdr).and_then(|s| AssetId::from_hex(s.trim()).ok()),
    }
}
pub(crate) fn parse_xml<'a>(text: &'a str, ctx: &str) -> Result<Document<'a>> {
    // Strip optional BOM and leading whitespace (S3 streams keep-alive spaces before `<?xml`).
    let s = text.strip_prefix('\u{feff}').unwrap_or(text).trim_start();
    Document::parse(s).map_err(|e| bad_io(format!("{ctx} XML: {e}"), false))
}
pub(crate) fn expect_root(root: Node<'_, '_>, want: &str, ctx: &str, retry: bool) -> Result<()> {
    if root.has_tag_name(want) {
        return Ok(());
    }
    if root.has_tag_name("Error") {
        let code = child(root, "Code").unwrap_or("Unknown");
        return Err(bad_io(format!("{ctx} error: {code}"), retry));
    }
    let got = root.tag_name().name();
    Err(bad_io(format!("{ctx} unexpected XML root '{got}'"), retry))
}
pub(crate) fn child<'a>(n: Node<'a, 'a>, tag: &str) -> Option<&'a str> {
    n.children().find(|c| c.has_tag_name(tag))?.text()
}
pub(crate) fn parse_u64(s: Option<&str>, ctx: &str) -> Result<Option<u64>> {
    s.map(|v| v.trim().parse())
        .transpose()
        .map_err(|e| bad_io(format!("{ctx}: {e}"), false))
}
pub(crate) fn xml_esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

pub(crate) fn read_json<T: serde::de::DeserializeOwned>(
    http: &CloudHttp,
    r: &mut Response<Body>,
    ctx: &str,
) -> Result<T> {
    let text = http.read_text(r, ctx)?;
    serde_json::from_str(&text).map_err(|e| bad_io(format!("{ctx} JSON: {e}"), false))
}

pub(crate) fn check_range_total(h: &HeaderMap, exp_len: Option<u64>, label: &str) -> Result<()> {
    use crate::http::{ContentRange, parse_content_range};
    let Some(exp) = exp_len else { return Ok(()) };
    let tot = match hdr(h, "content-range").and_then(parse_content_range) {
        Some(ContentRange::Bytes(_, _, Some(t)) | ContentRange::Unsatisfied(t)) => t,
        _ => return Ok(()),
    };
    if tot != exp {
        return Err(TransferError::EtagChanged(format!(
            "size {exp} -> {tot} for {label}"
        )));
    }
    Ok(())
}

/// Per-key in-flight commit reservation so concurrent `AutoSuffix`/`Fail`/`SkipIfSameHash`
/// stay deterministic on cloud drives without serializing distinct destination keys.
#[derive(Clone, Default)]
pub(crate) struct TargetLocks(Arc<(std::sync::Mutex<HashSet<String>>, std::sync::Condvar)>);

pub(crate) struct TargetGuard {
    locks: TargetLocks,
    key: String,
}
impl Drop for TargetGuard {
    fn drop(&mut self) {
        let (m, cv) = &*self.locks.0;
        crate::lock(m).remove(&self.key);
        cv.notify_all();
    }
}
impl TargetLocks {
    fn try_acquire(&self, key: String) -> Option<TargetGuard> {
        crate::lock(&self.0.0)
            .insert(key.clone())
            .then(|| TargetGuard {
                locks: self.clone(),
                key,
            })
    }
    fn acquire(&self, key: String, cancel: Cancel<'_>) -> Result<TargetGuard> {
        let (m, cv) = &*self.0;
        let mut set = crate::lock(m);
        while !set.insert(key.clone()) {
            check_cancel(cancel, "cloud target lock")?;
            set = if cancel.is_some() {
                cv.wait_timeout(set, std::time::Duration::from_millis(50))
                    .unwrap_or_else(|p| p.into_inner())
                    .0
            } else {
                cv.wait(set).unwrap_or_else(|p| p.into_inner())
            };
        }
        Ok(TargetGuard {
            locks: self.clone(),
            key,
        })
    }
    pub fn resolve(
        &self,
        ep: &dyn SourceEndpoint,
        key: &RelPath,
        (exp, hash, col): (u64, AssetId, CollisionPolicy),
        (case_fold, start_suffix): (bool, u32),
        cancel: Cancel<'_>,
    ) -> Result<Option<(RelPath, TargetGuard, u32)>> {
        let norm = |k: &RelPath| {
            if case_fold {
                k.as_str().to_lowercase()
            } else {
                k.to_string()
            }
        };
        if col == CollisionPolicy::AutoSuffix {
            let mut n = start_suffix;
            loop {
                check_cancel(cancel, "cloud resolve target")?;
                if n > MAX_COLLISION_SUFFIX {
                    return Err(TransferError::Collision(key.to_string()));
                }
                let cand = if n == 0 {
                    key.clone()
                } else {
                    key.with_numeric_suffix(n)?
                };
                if let Some(g) = self.try_acquire(norm(&cand))
                    && ep.stat(&cand)?.is_none()
                {
                    return Ok(Some((cand, g, n)));
                }
                n += 1;
            }
        }
        let g = self.acquire(norm(key), cancel)?;
        Ok(resolve_target(ep, key, exp, hash, col)?.map(|t| (t, g, 0)))
    }
}

/// Verified, cancellation-aware [`TempStage`] sink shared by cloud-drive adapters.
pub(crate) trait SpoolUploader: SourceEndpoint + 'static {
    fn target_locks(&self) -> (&TargetLocks, bool);
    fn upload_spooled(
        &self,
        target: &RelPath,
        overwrite: bool,
        meta: (u64, AssetId),
        file: &mut std::fs::File,
        cancel: Cancel<'_>,
    ) -> Result<()>;
}

pub(crate) struct SpoolSink<U> {
    ep: U,
    stage: TempStage,
    hasher: blake3::Hasher,
    cancel: Option<CancellationToken>,
}
impl<U: SpoolUploader> SpoolSink<U> {
    pub fn open(ep: U, ctx: &str, cancel: Cancel<'_>) -> Result<Box<dyn StagedSink>> {
        let tmp = tempfile::Builder::new()
            .prefix(STAGING_PREFIX)
            .tempfile()
            .map_err(|e| io_err(ctx, e))?;
        Ok(Box::new(Self {
            ep,
            stage: TempStage { tmp, written: 0 },
            hasher: blake3::Hasher::new(),
            cancel: cancel.cloned(),
        }))
    }
}
impl<U: SpoolUploader> ByteSink for SpoolSink<U> {
    fn write_chunk(&mut self, chunk: &[u8]) -> ImgResult<()> {
        if let Some(c) = &self.cancel {
            c.check("cloud stage")?;
        }
        self.stage.write(chunk)?;
        self.hasher.update(chunk);
        Ok(())
    }
    fn finish(&mut self) -> ImgResult<()> {
        self.stage.flush(false)
    }
}
impl<U: SpoolUploader> StagedSink for SpoolSink<U> {
    fn bytes_written(&self) -> u64 {
        self.stage.written
    }
    fn commit(
        mut self: Box<Self>,
        key: &RelPath,
        exp: u64,
        hash: AssetId,
        col: CollisionPolicy,
    ) -> Result<CommitOutcome> {
        let c = self.cancel.as_ref();
        check_cancel(c, "cloud commit")?;
        self.stage.check_len(key, exp)?;
        let got = AssetId(self.hasher.finalize());
        if got != hash {
            return Err(TransferError::DigestMismatch(format!(
                "{key}: {hash} != {got}"
            )));
        }
        let (locks, fold) = self.ep.target_locks();
        let ow = col == CollisionPolicy::Overwrite;
        let mut start = 0u32;
        loop {
            let Some((target, _guard, n)) =
                locks.resolve(&self.ep, key, (exp, hash, col), (fold, start), c)?
            else {
                return Ok(CommitOutcome::SkippedSameHash(key.clone()));
            };
            match self
                .ep
                .upload_spooled(&target, ow, (exp, hash), self.stage.tmp.as_file_mut(), c)
            {
                Ok(()) => return Ok(CommitOutcome::Committed(target, exp)),
                Err(TransferError::Collision(_)) if col == CollisionPolicy::AutoSuffix => {
                    start = n.saturating_add(1);
                }
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_parsing_covers_seconds_rfc2822_cap_and_invalid() {
        assert_eq!(parse_retry_after_value("2"), Some(Duration::from_secs(2)));
        assert_eq!(parse_retry_after_value("999"), Some(MAX_RETRY_DELAY));
        assert_eq!(
            parse_retry_after_value("0.08"),
            Some(Duration::from_millis(80))
        );
        assert_eq!(parse_retry_after_value(""), None);
        assert_eq!(parse_retry_after_value("-1"), None);
        assert_eq!(parse_retry_after_value("NaN"), None);
        assert_eq!(parse_retry_after_value("inf"), None);
        assert_eq!(parse_retry_after_value("not-a-date"), None);

        let past = (Utc::now() - chrono::Duration::seconds(30)).to_rfc2822();
        assert_eq!(parse_retry_after_value(&past), Some(Duration::ZERO));

        let future = (Utc::now() + chrono::Duration::seconds(60)).to_rfc2822();
        assert_eq!(parse_retry_after_value(&future), Some(MAX_RETRY_DELAY));
    }
}
