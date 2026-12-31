//! Shared streaming, redirect-safe download, and staging helpers for `box://` and `onedrive://`.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Mutex;
use std::time::Duration;

use libimg_core::ImgResult;
use libimg_io::{ByteSink, CancellationToken};
use mudroom_core::{AssetId, CollisionPolicy, OAuth2EnvConfig, RelPath, Result, TransferError};
use serde::de::DeserializeOwned;
use sha1::Digest;
use ureq::http::{Request, Response};
use ureq::{Body, SendBody};
use url::Url;

use super::auth::{Env, Kv, env_opt, hex_lower};
use super::{
    Cancel, CloudHttp, MAX_RETRY_DELAY, bad_io, check_cancel, extract_retry_after, quote_etag,
    redact,
};
use crate::http::{RangeFetcher, check_ok, drain, hdr, read_bounded, ureq_err};
use crate::{CommitOutcome, ETAG_CHANGED, STAGING_PREFIX, StagedSink, TempStage, io_err, lock};

const MAX_REDIRECTS: usize = 5;
const HASH_BUF_BYTES: usize = 64 * 1024;

pub(super) fn join_rel(prefix: &str, child: &str) -> String {
    match (prefix.is_empty(), child.is_empty()) {
        (true, _) => child.to_owned(),
        (_, true) => prefix.to_owned(),
        (false, false) => format!("{prefix}/{child}"),
    }
}

pub(super) fn oauth_with_env(
    base: &OAuth2EnvConfig,
    token_url_env: &str,
    scope_env: Option<&str>,
    get: Env<'_>,
) -> OAuth2EnvConfig {
    let mut out = base.clone();
    if out.token_url.is_none() {
        out.token_url = env_opt(get, token_url_env);
    }
    if out.scope.is_none()
        && let Some(var) = scope_env
    {
        out.scope = env_opt(get, var);
    }
    out
}

pub(super) fn validate_http_url(raw: &str, label: &str) -> Result<Url> {
    let safe = redact(raw);
    let bad = |m: &str| TransferError::InvalidUri(format!("{label} ({safe}): {m}"));
    let url = Url::parse(raw.trim()).map_err(|e| bad(&format!("invalid URL: {e}")))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(TransferError::InvalidUri(format!(
            "{label}: embedded credentials are forbidden"
        )));
    }
    if !matches!(url.scheme(), "http" | "https") {
        return Err(bad("must use http:// or https://"));
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err(bad("missing host"));
    }
    Ok(url)
}

pub(super) fn read_json<T: DeserializeOwned>(
    http: &CloudHttp,
    resp: &mut Response<Body>,
    url: &str,
) -> Result<T> {
    let safe = redact(url);
    let raw = read_bytes(http, resp, safe)?;
    if raw.trim_ascii().is_empty() {
        return Err(bad_io(format!("empty JSON body from {safe}"), true));
    }
    serde_json::from_slice(&raw).map_err(|e| bad_io(format!("JSON {safe}: {e}"), false))
}

fn read_bytes(http: &CloudHttp, resp: &mut Response<Body>, ctx: &str) -> Result<Vec<u8>> {
    read_bounded(
        &mut resp.body_mut().as_reader(),
        http.opts.max_index_bytes,
        ctx,
    )
    .map_err(|e| match e {
        TransferError::RangeUnsupported(m) => bad_io(m, false),
        other => other,
    })
}

fn sleep_retry(
    http: &CloudHttp,
    att: u32,
    retry_after: Option<Duration>,
    c: Cancel<'_>,
) -> Result<()> {
    let d = http
        .opts
        .retry_base
        .saturating_mul(1u32 << att.min(10))
        .max(retry_after.unwrap_or(Duration::ZERO))
        .min(MAX_RETRY_DELAY);
    match c {
        Some(t) if t.wait_timeout(d) => Err(TransferError::Cancelled("retry".into())),
        Some(_) => Ok(()),
        None => {
            std::thread::sleep(d);
            Ok(())
        }
    }
}

fn is_retryable_status(st: u16) -> bool {
    st == 408 || st == 429 || (st >= 500 && st != 501)
}

/// Stream a request body via `SendBody::from_reader` with `CloudHttp` retry/cancel semantics.
/// When `authed` is `true`, pins `url` to `http`'s origin and refreshes Bearer tokens once on 401.
/// When `authed` is `false`, never attaches `Authorization` (for pre-authenticated upload URLs).
pub(super) fn send_reader<R: Read>(
    http: &CloudHttp,
    (method, url, hdrs): (&str, &str, &[Kv<'_>]),
    authed: bool,
    c: Cancel<'_>,
    mut open: impl FnMut() -> Result<R>,
) -> Result<Response<Body>> {
    if authed {
        http.check_origin(url)?;
    } else {
        validate_http_url(url, "upload URL")?;
    }
    let lbl = redact(url);
    let (mut att, mut refreshed) = (0u32, false);
    loop {
        check_cancel(c, "cloud upload")?;
        let (ah, tok) = if authed {
            http.sign((method, hdrs, &[]), None)?
        } else {
            (Vec::new(), None)
        };
        let mut b = Request::builder()
            .method(method)
            .uri(url)
            .header("Accept-Encoding", "identity");
        for &(k, v) in hdrs {
            b = b.header(k, v);
        }
        for (k, v) in &ah {
            b = b.header(k.as_str(), v.as_str());
        }
        let mut r = open()?;
        let req = b
            .body(SendBody::from_reader(&mut r))
            .map_err(|e| TransferError::InvalidUri(format!("{method} {lbl}: {e}")))?;
        let mut retry_after = None;
        match http.agent.run(req).map_err(|e| ureq_err(method, lbl, e)) {
            Ok(mut resp) => {
                let st = resp.status().as_u16();
                if authed
                    && st == 401
                    && !refreshed
                    && tok.as_deref().is_some_and(|t| http.auth.invalidate(t))
                {
                    drain(&mut resp);
                    refreshed = true;
                    continue;
                }
                if !is_retryable_status(st) || att >= http.opts.max_retries {
                    return Ok(resp);
                }
                retry_after = extract_retry_after(&mut resp);
            }
            Err(e) if e.is_retryable() && att < http.opts.max_retries => {}
            Err(e) => return Err(e),
        }
        sleep_retry(http, att, retry_after, c)?;
        att += 1;
    }
}

pub(super) fn send_file_slice(
    http: &CloudHttp,
    req: (&str, &str, &[Kv<'_>]),
    authed: bool,
    (file, off, len): (&File, u64, u64),
    c: Cancel<'_>,
) -> Result<Response<Body>> {
    send_reader(http, req, authed, c, || {
        let mut f = file.try_clone().map_err(|e| io_err("clone stage", e))?;
        f.seek(SeekFrom::Start(off))
            .map_err(|e| io_err("seek stage", e))?;
        Ok(f.take(len))
    })
}

pub(super) fn send_unauthed(
    http: &CloudHttp,
    method: &str,
    url: &str,
    hdrs: &[Kv<'_>],
) -> Result<Response<Body>> {
    validate_http_url(url, "request URL")?;
    let lbl = redact(url);
    let mut b = Request::builder()
        .method(method)
        .uri(url)
        .header("Accept-Encoding", "identity");
    for &(k, v) in hdrs {
        b = b.header(k, v);
    }
    let req = b
        .body(())
        .map_err(|e| TransferError::InvalidUri(format!("{method} {lbl}: {e}")))?;
    http.agent.run(req).map_err(|e| ureq_err(method, lbl, e))
}

fn send_unauthed_get(http: &CloudHttp, url: &str, hdrs: &[Kv<'_>]) -> Result<Response<Body>> {
    let mut att = 0;
    loop {
        let mut retry_after = None;
        match send_unauthed(http, "GET", url, hdrs) {
            Ok(mut resp) => {
                if !is_retryable_status(resp.status().as_u16()) || att >= http.opts.max_retries {
                    return Ok(resp);
                }
                retry_after = extract_retry_after(&mut resp);
            }
            Err(e) if e.is_retryable() && att < http.opts.max_retries => {}
            Err(e) => return Err(e),
        }
        sleep_retry(http, att, retry_after, None)?;
        att += 1;
    }
}

/// Require an exact `200 OK` for a full-file `open_stream` download, rejecting `202 Accepted`
/// (e.g. Box "not yet ready" empty body) as retryable and other non-`200` `2xx` fail-closed.
pub(super) fn check_stream_200(
    resp: &mut Response<Body>,
    key: &RelPath,
    url: &str,
    op: &str,
) -> Result<()> {
    let st = resp.status().as_u16();
    if st == 200 {
        return Ok(());
    }
    drain(resp);
    let safe = redact(url);
    match st {
        412 => Err(TransferError::EtagChanged(format!("{key}: 412"))),
        202 => Err(bad_io(
            format!("{op} {safe}: 202 Accepted (not ready)"),
            true,
        )),
        201..=299 => Err(TransferError::Http(
            st,
            format!("{op} {safe}: unexpected status"),
        )),
        _ => check_ok(st, safe, op),
    }
}

/// Authenticated `GET` following up to `MAX_REDIRECTS` redirects to pre-signed CDN URLs while
/// unconditionally stripping `Authorization`/`Cookie` and rejecting `https -> http` downgrades.
pub(super) fn get_download(http: &CloudHttp, url: &str, hdrs: &[Kv<'_>]) -> Result<Response<Body>> {
    let mut cur = validate_http_url(url, "download URL")?;
    let mut resp = http.send_url(url, ("GET", hdrs, &[]), None)?;
    let fwd: Vec<Kv<'_>> = hdrs
        .iter()
        .copied()
        .filter(|(k, _)| {
            !k.eq_ignore_ascii_case("authorization") && !k.eq_ignore_ascii_case("cookie")
        })
        .collect();
    for _ in 0..MAX_REDIRECTS {
        let st = resp.status().as_u16();
        if !matches!(st, 301 | 302 | 303 | 307 | 308) {
            return Ok(resp);
        }
        let loc = hdr(resp.headers(), "location")
            .map(str::to_owned)
            .ok_or_else(|| {
                TransferError::Http(
                    st,
                    format!("redirect missing Location: {}", redact(cur.as_str())),
                )
            })?;
        drain(&mut resp);
        let joined = cur.join(&loc).map_err(|e| {
            TransferError::InvalidUri(format!(
                "bad redirect Location from {}: {e}",
                redact(cur.as_str())
            ))
        })?;
        let next = validate_http_url(joined.as_str(), "redirect Location")?;
        if cur.scheme() == "https" && next.scheme() == "http" {
            return Err(TransferError::InvalidUri(format!(
                "refusing https->http redirect downgrade to {}",
                redact(next.as_str())
            )));
        }
        resp = send_unauthed_get(http, next.as_str(), &fwd)?;
        cur = next;
    }
    let st = resp.status().as_u16();
    if matches!(st, 301 | 302 | 303 | 307 | 308) {
        drain(&mut resp);
        return Err(TransferError::Http(
            st,
            format!("too many redirects for {}", redact(url)),
        ));
    }
    Ok(resp)
}

/// [`RangeFetcher`] over [`get_download`] that also pins the first observed `ETag` when absent
/// from initial metadata and compares quoted/unquoted `ETag`s consistently.
pub(super) struct RedirectFetcher {
    http: CloudHttp,
    url: String,
    label: String,
    pinned_etag: Mutex<Option<String>>,
}
impl RedirectFetcher {
    pub(super) fn new(http: CloudHttp, url: String, etag: Option<String>) -> Self {
        let label = redact(&url).to_owned();
        Self {
            http,
            url,
            label,
            pinned_etag: Mutex::new(etag),
        }
    }
}
impl RangeFetcher for RedirectFetcher {
    fn get_range(&self, hdrs: &[Kv<'_>]) -> Result<Response<Body>> {
        let resp = get_download(&self.http, &self.url, hdrs)?;
        if resp.status().as_u16() == 206
            && let Some(got) = hdr(resp.headers(), "etag")
        {
            let mut pin = lock(&self.pinned_etag);
            match pin.as_deref() {
                Some(exp) if !self.etag_eq(exp, got) => {
                    return Err(TransferError::EtagChanged(format!("{exp} -> {got}")));
                }
                None => *pin = Some(got.to_owned()),
                Some(_) => {}
            }
        }
        Ok(resp)
    }
    fn label(&self) -> &str {
        &self.label
    }
    fn etag_eq(&self, exp: &str, got: &str) -> bool {
        quote_etag(exp) == quote_etag(got)
    }
}

/// Best-effort `DELETE` cleanup guard for in-flight cloud upload sessions.
pub(super) struct AbortGuard<'a> {
    http: &'a CloudHttp,
    url: Option<String>,
    authed: bool,
}
impl<'a> AbortGuard<'a> {
    pub(super) fn new(http: &'a CloudHttp, url: String, authed: bool) -> Self {
        Self {
            http,
            url: Some(url),
            authed,
        }
    }
    pub(super) fn disarm(&mut self) {
        self.url = None;
    }
}
impl Drop for AbortGuard<'_> {
    fn drop(&mut self) {
        let Some(url) = self.url.take() else { return };
        let res = if self.authed {
            self.http.send_url(&url, ("DELETE", &[], &[]), None)
        } else {
            send_unauthed(self.http, "DELETE", &url, &[])
        };
        if let Ok(mut r) = res {
            drain(&mut r);
        }
    }
}

/// Streaming reader verifying a provider-reported hex digest once EOF is reached.
pub(super) struct DigestReader<D: Digest> {
    inner: Box<dyn Read + Send>,
    hasher: Option<D>,
    expected_hex: String,
    label: &'static str,
    key: String,
}
impl<D: Digest> DigestReader<D> {
    pub(super) fn new(
        inner: Box<dyn Read + Send>,
        expected_hex: String,
        label: &'static str,
        key: String,
    ) -> Self {
        Self {
            inner,
            hasher: Some(D::new()),
            expected_hex,
            label,
            key,
        }
    }
}
impl<D: Digest> Read for DigestReader<D> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            if let Some(h) = &mut self.hasher {
                h.update(&buf[..n]);
            }
        } else if !buf.is_empty()
            && let Some(h) = self.hasher.take()
        {
            let got = hex_lower(&h.finalize());
            if !got.eq_ignore_ascii_case(&self.expected_hex) {
                return Err(io::Error::other(format!(
                    "{ETAG_CHANGED} ({} {} -> {got}) for {}",
                    self.label, self.expected_hex, self.key
                )));
            }
        }
        Ok(n)
    }
}

pub(super) fn hash_file_slice<D: Digest>(
    file: &File,
    off: u64,
    len: u64,
    mut whole: Option<&mut D>,
) -> Result<D> {
    let mut f = file.try_clone().map_err(|e| io_err("clone stage", e))?;
    f.seek(SeekFrom::Start(off))
        .map_err(|e| io_err("seek stage", e))?;
    let mut part = D::new();
    let mut buf = vec![0u8; HASH_BUF_BYTES];
    let mut rem = len;
    while rem > 0 {
        let want = rem.min(buf.len() as u64) as usize;
        f.read_exact(&mut buf[..want])
            .map_err(|e| io_err("read stage", e))?;
        part.update(&buf[..want]);
        if let Some(w) = whole.as_deref_mut() {
            w.update(&buf[..want]);
        }
        rem -= want as u64;
    }
    Ok(part)
}

pub(super) fn sleep_cancellable(d: Duration, c: Cancel<'_>) {
    if let Some(t) = c {
        t.wait_timeout(d);
    } else {
        std::thread::sleep(d);
    }
}

pub(super) struct CommitArgs<'a> {
    pub file: &'a File,
    pub key: &'a RelPath,
    pub len: u64,
    pub hash: AssetId,
    pub col: CollisionPolicy,
    pub cancel: Cancel<'a>,
}

/// Shared `TempStage`-backed [`StagedSink`] for drives whose chunked upload APIs require the
/// total file size upfront (Box `upload_sessions`, OneDrive `createUploadSession`).
pub(super) struct DriveSink<F> {
    stage: TempStage,
    hasher: blake3::Hasher,
    cancel: Option<CancellationToken>,
    commit_fn: F,
}
impl<F> DriveSink<F>
where
    F: FnOnce(CommitArgs<'_>) -> Result<CommitOutcome> + Send,
{
    pub(super) fn open(ctx: &str, cancel: Cancel<'_>, commit_fn: F) -> Result<Self> {
        let tmp = tempfile::Builder::new()
            .prefix(STAGING_PREFIX)
            .tempfile()
            .map_err(|e| io_err(ctx, e))?;
        Ok(Self {
            stage: TempStage { tmp, written: 0 },
            hasher: blake3::Hasher::new(),
            cancel: cancel.cloned(),
            commit_fn,
        })
    }
}
impl<F: Send> ByteSink for DriveSink<F> {
    fn write_chunk(&mut self, chunk: &[u8]) -> ImgResult<()> {
        if let Some(c) = &self.cancel {
            c.check("drive stage")?;
        }
        self.stage.write(chunk)?;
        self.hasher.update(chunk);
        Ok(())
    }
    fn finish(&mut self) -> ImgResult<()> {
        self.stage.flush(false)
    }
}
impl<F> StagedSink for DriveSink<F>
where
    F: FnOnce(CommitArgs<'_>) -> Result<CommitOutcome> + Send,
{
    fn bytes_written(&self) -> u64 {
        self.stage.written
    }
    fn commit(
        self: Box<Self>,
        key: &RelPath,
        expected: u64,
        hash: AssetId,
        col: CollisionPolicy,
    ) -> Result<CommitOutcome> {
        self.stage.check_len(key, expected)?;
        let got = AssetId(self.hasher.finalize());
        if got != hash {
            return Err(TransferError::DigestMismatch(format!(
                "{key}: {hash} != {got}"
            )));
        }
        check_cancel(self.cancel.as_ref(), "drive commit")?;
        (self.commit_fn)(CommitArgs {
            file: self.stage.tmp.as_file(),
            key,
            len: self.stage.written,
            hash,
            col,
            cancel: self.cancel.as_ref(),
        })
    }
}
