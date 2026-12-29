use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use libimg_core::{ImgError, ImgResult, IoErrorKind};
use libimg_io::{ByteSink, ByteSource, MemorySource, RangeCoalescer};
use mudroom_core::transform::MAX_COLLISION_SUFFIX;
use mudroom_core::{
    AssetId, CollisionPolicy, ConcurrencyHint, EndpointUri, EntryMeta, RelPath, TransferError,
    percent_decode_utf8,
};
use regex::Regex;
use serde::Deserialize;
use tempfile::NamedTempFile;
use ureq::http::{HeaderMap, Request};
use ureq::{Agent, SendBody};

use crate::endpoint::{
    CoalescedByteSource, CommitOutcome, DestEndpoint, ListingResult, OpenedStream,
    RangeFallbackPolicy, SourceEndpoint, StagedSink,
};
use crate::{STAGING_PREFIX, io_error};

/// Header carrying the verified 64-char lowercase `blake3` digest on HTTP uploads/stats.
pub const HEADER_BLAKE3: &str = "X-Mudroom-Blake3";

static PART_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Upload strategy for [`HttpEndpoint`] destinations.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HttpUploadMode {
    /// Stage locally, verify byte count + `blake3`, then stream `PUT` to the final URL.
    #[default]
    Put,
    /// Stage locally, verify byte count + `blake3`, then stream `POST` to the final URL.
    Post,
    /// Upload to a sibling `.mudroom-part-<pid>-<n>` URL via `PUT`, then
    /// issue WebDAV `MOVE` to `<final>` (and best-effort `DELETE` the part on failure).
    WebDavMove,
}

/// Configuration for [`HttpEndpoint`].
#[derive(Debug, Clone)]
pub struct HttpConfig {
    /// Connect and per-read/per-write socket timeout (does not cap total large-file duration).
    pub timeout: Duration,
    /// Preferred concurrency hint for the adaptive read/write pools.
    pub concurrency: ConcurrencyHint,
    /// Behavior when a remote server does not support HTTP `Range` requests.
    pub range_fallback: RangeFallbackPolicy,
    /// Upload method / WebDAV commit hook.
    pub upload_mode: HttpUploadMode,
    /// Issue WebDAV `MKCOL` for parent directory segments before uploading.
    pub webdav_mkcol: bool,
    /// [`RangeCoalescer`] profile wrapping [`HttpEndpoint::open_random`].
    pub coalescer: RangeCoalescer,
    /// Small-read prefetch window for [`CoalescedByteSource`] (`0` disables caching).
    pub prefetch_bytes: usize,
    /// Maximum directory/index listing body size in bytes.
    pub max_index_bytes: u64,
    /// Optional environment variable name holding a Bearer token (never passed in argv).
    pub bearer_token_env: Option<String>,
    /// Additional non-secret request headers.
    pub extra_headers: Vec<(String, String)>,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            concurrency: ConcurrencyHint::default_remote(),
            range_fallback: RangeFallbackPolicy::Fail,
            upload_mode: HttpUploadMode::Put,
            webdav_mkcol: false,
            coalescer: RangeCoalescer::http_range(),
            prefetch_bytes: 64 * 1024,
            max_index_bytes: 16 * 1024 * 1024,
            bearer_token_env: None,
            extra_headers: Vec::new(),
        }
    }
}

/// HTTP/HTTPS source and destination endpoint backed by `ureq` (`rustls`,
/// `Accept-Encoding: identity` for bit-exact streaming and byte ranges).
#[derive(Clone)]
pub struct HttpEndpoint {
    uri: EndpointUri,
    agent: Agent,
    config: HttpConfig,
    auth_header: Option<Arc<str>>,
}

impl std::fmt::Debug for HttpEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpEndpoint")
            .field("uri", &self.uri)
            .field("config", &self.config)
            .field("has_auth", &self.auth_header.is_some())
            .finish()
    }
}

impl HttpEndpoint {
    /// Construct an [`HttpEndpoint`] for an `http://` or `https://` URI.
    pub fn new(uri: EndpointUri, config: HttpConfig) -> Result<Self, TransferError> {
        if !uri.scheme().is_http() {
            return Err(TransferError::InvalidUri(format!(
                "expected http:// or https:// URI, got {uri}"
            )));
        }
        let auth_header = match &config.bearer_token_env {
            Some(var) => {
                let token = std::env::var(var).map_err(|_| {
                    TransferError::InvalidConfig(format!(
                        "bearer token environment variable '{var}' is not set"
                    ))
                })?;
                if token.trim().is_empty() {
                    return Err(TransferError::InvalidConfig(format!(
                        "bearer token environment variable '{var}' is empty"
                    )));
                }
                Some(Arc::<str>::from(format!("Bearer {}", token.trim())))
            }
            None => None,
        };

        let allow_webdav = config.webdav_mkcol || config.upload_mode == HttpUploadMode::WebDavMove;
        let agent_cfg = Agent::config_builder()
            .http_status_as_error(false)
            .allow_non_standard_methods(allow_webdav)
            .timeout_connect(Some(config.timeout))
            .timeout_per_read(Some(config.timeout))
            .timeout_per_write(Some(config.timeout))
            .accept_encoding("identity")
            .build();

        Ok(Self {
            uri,
            agent: agent_cfg.into(),
            config,
            auth_header,
        })
    }

    /// Open a [`CoalescedByteSource`] directly (exposing `read_ranges` and `IoMeter`).
    pub fn open_random_coalesced(
        &self,
        key: &RelPath,
    ) -> Result<Arc<CoalescedByteSource>, TransferError> {
        let url = self.uri.join_key(key)?;
        let head = self.send_empty("HEAD", &url, &[])?;
        let status = head.status().as_u16();
        if status == 404 {
            return Err(TransferError::NotFound(url));
        }
        if !(200..300).contains(&status) {
            return Err(TransferError::Http {
                status,
                url,
                message: "HEAD probe failed".to_owned(),
            });
        }

        let headers = head.headers();
        let mut known_len = parse_content_length(headers);
        let mut etag = header_str(headers, "etag").map(str::to_owned);
        let accept_ranges =
            header_str(headers, "accept-ranges").map(|s| s.trim().to_ascii_lowercase());
        drop(head);

        if known_len == Some(0) {
            return Ok(Arc::new(CoalescedByteSource::new(
                Arc::new(MemorySource::from(Vec::new())),
                self.config.coalescer,
                0,
            )));
        }

        let range_supported = match accept_ranges.as_deref() {
            Some(v) if v.split(',').any(|t| t.trim() == "bytes") => true,
            Some("none") => false,
            _ => {
                // Probe with a 1-byte Range request when Accept-Ranges is omitted.
                let mut probe = self.send_empty("GET", &url, &[("Range", "bytes=0-0")])?;
                let pstatus = probe.status().as_u16();
                match pstatus {
                    206 => {
                        let cr = header_str(probe.headers(), "content-range")
                            .and_then(parse_content_range);
                        if let Some(ContentRange::Bytes {
                            start: 0,
                            end: 0,
                            total,
                        }) = cr
                        {
                            if known_len.is_none() {
                                known_len = total;
                            }
                            if etag.is_none() {
                                etag = header_str(probe.headers(), "etag").map(str::to_owned);
                            }
                            true
                        } else {
                            false
                        }
                    }
                    200 => {
                        // Server ignored Range and returned the full representation.
                        return self.handle_range_fallback_response(
                            &url,
                            key.as_str(),
                            &mut probe,
                            known_len,
                        );
                    }
                    404 => return Err(TransferError::NotFound(url)),
                    416 => {
                        let cr = header_str(probe.headers(), "content-range")
                            .and_then(parse_content_range);
                        if matches!(cr, Some(ContentRange::Unsatisfied { total: 0 })) {
                            return Ok(Arc::new(CoalescedByteSource::new(
                                Arc::new(MemorySource::from(Vec::new())),
                                self.config.coalescer,
                                0,
                            )));
                        }
                        false
                    }
                    _ => {
                        return Err(TransferError::Http {
                            status: pstatus,
                            url,
                            message: "Range probe failed".to_owned(),
                        });
                    }
                }
            }
        };

        if !range_supported {
            return self.handle_range_fallback_fetch(&url, key.as_str(), known_len);
        }

        let range_src = HttpRangeSource {
            endpoint: self.clone(),
            url,
            key: key.to_string(),
            known_len,
            expected_etag: etag,
        };
        Ok(Arc::new(CoalescedByteSource::new(
            Arc::new(range_src),
            self.config.coalescer,
            self.config.prefetch_bytes,
        )))
    }

    fn handle_range_fallback_fetch(
        &self,
        url: &str,
        key: &str,
        known_len: Option<u64>,
    ) -> Result<Arc<CoalescedByteSource>, TransferError> {
        let max_bytes = match self.config.range_fallback {
            RangeFallbackPolicy::Fail => {
                return Err(TransferError::RangeUnsupported(format!(
                    "{url} does not advertise or honor byte ranges"
                )));
            }
            RangeFallbackPolicy::BufferFull { max_bytes } => max_bytes,
        };
        if let Some(len) = known_len
            && len > max_bytes
        {
            return Err(TransferError::RangeUnsupported(format!(
                "{url} lacks Range support and size {len} exceeds fallback limit {max_bytes}"
            )));
        }
        let mut resp = self.send_empty("GET", url, &[])?;
        let status = resp.status().as_u16();
        if status == 404 {
            return Err(TransferError::NotFound(url.to_owned()));
        }
        if status != 200 {
            return Err(TransferError::Http {
                status,
                url: url.to_owned(),
                message: "full-body fallback GET failed".to_owned(),
            });
        }
        self.handle_range_fallback_response(url, key, &mut resp, known_len)
    }

    fn handle_range_fallback_response(
        &self,
        url: &str,
        key: &str,
        resp: &mut ureq::http::Response<ureq::Body>,
        head_len: Option<u64>,
    ) -> Result<Arc<CoalescedByteSource>, TransferError> {
        let max_bytes = match self.config.range_fallback {
            RangeFallbackPolicy::Fail => {
                return Err(TransferError::RangeUnsupported(format!(
                    "{url} returned 200 OK instead of 206 Partial Content"
                )));
            }
            RangeFallbackPolicy::BufferFull { max_bytes } => max_bytes,
        };
        let expected_len = parse_content_length(resp.headers()).or(head_len);
        if let Some(len) = expected_len
            && len > max_bytes
        {
            return Err(TransferError::RangeUnsupported(format!(
                "{url} lacks Range support and size {len} exceeds fallback limit {max_bytes}"
            )));
        }
        let bytes = read_bounded(
            &mut resp.body_mut().as_reader(),
            max_bytes,
            &format!("fallback GET {url}"),
        )?;
        if let Some(expected) = expected_len
            && (bytes.len() as u64) != expected
        {
            return Err(TransferError::SizeMismatch {
                key: key.to_owned(),
                expected,
                actual: bytes.len() as u64,
            });
        }
        Ok(Arc::new(CoalescedByteSource::new(
            Arc::new(MemorySource::from(bytes)),
            self.config.coalescer,
            0,
        )))
    }

    fn send_empty(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
    ) -> Result<ureq::http::Response<ureq::Body>, TransferError> {
        let mut builder = Request::builder()
            .method(method)
            .uri(url)
            .header("Accept-Encoding", "identity");
        if let Some(ref auth) = self.auth_header {
            builder = builder.header("Authorization", auth.as_ref());
        }
        for (k, v) in &self.config.extra_headers {
            builder = builder.header(k.as_str(), v.as_str());
        }
        for (k, v) in headers {
            builder = builder.header(*k, *v);
        }
        let req = builder
            .body(())
            .map_err(|e| TransferError::InvalidUri(format!("build {method} {url}: {e}")))?;
        self.agent
            .run(req)
            .map_err(|e| ureq_error(format!("{method} {url}"), e))
    }

    fn send_reader(
        &self,
        method: &str,
        url: &str,
        content_len: u64,
        digest: AssetId,
        reader: &mut dyn Read,
    ) -> Result<ureq::http::Response<ureq::Body>, TransferError> {
        let len_str = content_len.to_string();
        let hash_str = digest.to_hex();
        let mut builder = Request::builder()
            .method(method)
            .uri(url)
            .header("Accept-Encoding", "identity")
            .header("Content-Type", "application/octet-stream")
            .header("Content-Length", len_str.as_str())
            .header(HEADER_BLAKE3, hash_str.as_str());
        if let Some(ref auth) = self.auth_header {
            builder = builder.header("Authorization", auth.as_ref());
        }
        for (k, v) in &self.config.extra_headers {
            builder = builder.header(k.as_str(), v.as_str());
        }
        let req = builder
            .body(SendBody::from_reader(reader))
            .map_err(|e| TransferError::InvalidUri(format!("build {method} {url}: {e}")))?;
        self.agent
            .run(req)
            .map_err(|e| ureq_error(format!("{method} {url}"), e))
    }

    fn ensure_webdav_parents(&self, key: &RelPath) -> Result<(), TransferError> {
        let parent = key.parent_dir();
        if parent.is_empty() {
            return Ok(());
        }
        let mut acc = String::new();
        for seg in parent.split('/') {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(seg);
            let rel = RelPath::parse(&acc)?;
            let mut dir_url = self.uri.join_key(&rel)?;
            if !dir_url.ends_with('/') && !dir_url.contains('?') {
                dir_url.push('/');
            }
            let resp = self.send_empty("MKCOL", &dir_url, &[])?;
            let status = resp.status().as_u16();
            // 201 Created, 200/204 OK, 405 Method Not Allowed (already exists per RFC 4918).
            if !matches!(status, 200 | 201 | 204 | 405) {
                return Err(TransferError::Http {
                    status,
                    url: dir_url,
                    message: "WebDAV MKCOL failed".to_owned(),
                });
            }
        }
        Ok(())
    }

    fn hash_remote(&self, key: &RelPath) -> Result<AssetId, TransferError> {
        let mut opened = self.open_stream(key)?;
        let mut hasher = blake3::Hasher::new();
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            match opened.reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    hasher.update(&buf[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(io_error(format!("hash remote {key}"), e)),
            }
        }
        Ok(AssetId::from_bytes(*hasher.finalize().as_bytes()))
    }
}

impl SourceEndpoint for HttpEndpoint {
    fn uri(&self) -> &EndpointUri {
        &self.uri
    }

    fn concurrency_hint(&self) -> ConcurrencyHint {
        self.config.concurrency
    }

    fn range_coalescer(&self) -> RangeCoalescer {
        self.config.coalescer
    }

    fn list(&self, if_none_match: Option<&str>) -> Result<ListingResult, TransferError> {
        let mut url = self.uri.as_str().to_owned();
        if !url.ends_with('/') && !url.contains('?') {
            url.push('/');
        }
        let mut headers = Vec::new();
        if let Some(etag) = if_none_match {
            headers.push(("If-None-Match", etag));
        }
        let mut resp = self.send_empty("GET", &url, &headers)?;
        let status = resp.status().as_u16();
        if status == 304 {
            return Ok(ListingResult::NotModified);
        }
        if status == 404 {
            return Err(TransferError::NotFound(url));
        }
        if !(200..300).contains(&status) {
            return Err(TransferError::Http {
                status,
                url,
                message: "directory listing GET failed".to_owned(),
            });
        }

        let etag = header_str(resp.headers(), "etag").map(str::to_owned);
        let is_json_ct = header_str(resp.headers(), "content-type")
            .is_some_and(|s| s.to_ascii_lowercase().contains("json"));
        let bytes = read_bounded(
            &mut resp.body_mut().as_reader(),
            self.config.max_index_bytes,
            &format!("listing {url}"),
        )
        .map_err(|e| match e {
            TransferError::RangeUnsupported(message) => TransferError::Io {
                context: format!("listing {url}"),
                message,
                retryable: false,
            },
            other => other,
        })?;
        let text = String::from_utf8(bytes).map_err(|e| TransferError::Io {
            context: format!("listing {url}"),
            message: format!("non-UTF-8 listing body: {e}"),
            retryable: false,
        })?;

        let trimmed = text.trim_start();
        let entries = if is_json_ct || trimmed.starts_with('[') || trimmed.starts_with('{') {
            parse_json_listing(&text, &url)?
        } else {
            let keys = parse_html_index_links(&text);
            let mut out = Vec::with_capacity(keys.len());
            for key in keys {
                match SourceEndpoint::stat(self, &key)? {
                    Some(meta) => out.push(meta),
                    None => continue,
                }
            }
            out
        };

        Ok(ListingResult::Entries { entries, etag })
    }

    fn stat(&self, key: &RelPath) -> Result<Option<EntryMeta>, TransferError> {
        let url = self.uri.join_key(key)?;
        let resp = self.send_empty("HEAD", &url, &[])?;
        let status = resp.status().as_u16();
        if status == 404 {
            return Ok(None);
        }
        if !(200..300).contains(&status) {
            return Err(TransferError::Http {
                status,
                url,
                message: "HEAD failed".to_owned(),
            });
        }
        Ok(Some(entry_from_headers(key.to_string(), resp.headers())))
    }

    fn open_stream(&self, key: &RelPath) -> Result<OpenedStream, TransferError> {
        let url = self.uri.join_key(key)?;
        let resp = self.send_empty("GET", &url, &[])?;
        let status = resp.status().as_u16();
        if status == 404 {
            return Err(TransferError::NotFound(url));
        }
        if status != 200 {
            return Err(TransferError::Http {
                status,
                url,
                message: "GET stream failed".to_owned(),
            });
        }
        let meta = entry_from_headers(key.to_string(), resp.headers());
        let reader = resp.into_body().into_reader();
        Ok(OpenedStream {
            reader: Box::new(reader),
            meta,
        })
    }

    fn open_random(&self, key: &RelPath) -> Result<Arc<dyn ByteSource>, TransferError> {
        let src = self.open_random_coalesced(key)?;
        Ok(src)
    }

    fn remove(&self, key: &RelPath) -> Result<(), TransferError> {
        let url = self.uri.join_key(key)?;
        let resp = self.send_empty("DELETE", &url, &[])?;
        let status = resp.status().as_u16();
        if matches!(status, 200 | 202 | 204) {
            Ok(())
        } else if status == 404 {
            Err(TransferError::NotFound(url))
        } else {
            Err(TransferError::Http {
                status,
                url,
                message: "DELETE failed".to_owned(),
            })
        }
    }
}

impl DestEndpoint for HttpEndpoint {
    fn uri(&self) -> &EndpointUri {
        &self.uri
    }

    fn concurrency_hint(&self) -> ConcurrencyHint {
        self.config.concurrency
    }

    fn stat(&self, key: &RelPath) -> Result<Option<EntryMeta>, TransferError> {
        SourceEndpoint::stat(self, key)
    }

    fn open_staged(&self, hint_key: &RelPath) -> Result<Box<dyn StagedSink>, TransferError> {
        let tmp = tempfile::Builder::new()
            .prefix(STAGING_PREFIX)
            .tempfile()
            .map_err(|e| io_error("create HTTP staging tempfile", e))?;
        Ok(Box::new(HttpStagedSink {
            endpoint: self.clone(),
            label: format!("{}/{hint_key}", self.uri),
            tmp,
            written: 0,
        }))
    }
}

struct HttpRangeSource {
    endpoint: HttpEndpoint,
    url: String,
    key: String,
    known_len: Option<u64>,
    expected_etag: Option<String>,
}

impl ByteSource for HttpRangeSource {
    fn len(&self) -> Option<u64> {
        self.known_len
    }

    fn is_seekable(&self) -> bool {
        true
    }

    fn read_at(&self, offset: u64, dst: &mut [u8]) -> ImgResult<usize> {
        if dst.is_empty() {
            return Ok(0);
        }
        let want = match self.known_len {
            Some(total) if offset >= total => return Ok(0),
            Some(total) => (dst.len() as u64).min(total - offset),
            None => dst.len() as u64,
        };
        let end_inclusive = offset
            .checked_add(want - 1)
            .ok_or_else(|| ImgError::overflow("http_range_end", Some(offset), Some(want)))?;
        let range_hdr = format!("bytes={offset}-{end_inclusive}");

        let mut headers = vec![("Range", range_hdr.as_str())];
        if let Some(ref etag) = self.expected_etag
            && !etag.starts_with("W/")
        {
            headers.push(("If-Match", etag.as_str()));
        }

        let mut resp = self
            .endpoint
            .send_empty("GET", &self.url, &headers)
            .map_err(|e| ImgError::IoError {
                io_kind: IoErrorKind::Other,
                message: e.to_string(),
                offset: Some(offset),
            })?;

        let status = resp.status().as_u16();
        match status {
            412 => Err(ImgError::IoError {
                io_kind: IoErrorKind::InvalidData,
                message: format!(
                    "remote ETag changed for '{}' (HTTP 412 Precondition Failed)",
                    self.key
                ),
                offset: Some(offset),
            }),
            416 => {
                if let Some(ContentRange::Unsatisfied { total }) =
                    header_str(resp.headers(), "content-range").and_then(parse_content_range)
                    && offset >= total
                {
                    return Ok(0);
                }
                Err(ImgError::IoError {
                    io_kind: IoErrorKind::UnexpectedEof,
                    message: format!("HTTP 416 Range Not Satisfiable for '{}'", self.url),
                    offset: Some(offset),
                })
            }
            200 => Err(ImgError::IoError {
                io_kind: IoErrorKind::NonSeekable,
                message: format!(
                    "server ignored Range header for '{}' (returned 200 OK instead of 206)",
                    self.url
                ),
                offset: Some(offset),
            }),
            206 => {
                if let (Some(expected), Some(actual)) = (
                    self.expected_etag.as_deref(),
                    header_str(resp.headers(), "etag"),
                ) && expected != actual
                {
                    return Err(ImgError::IoError {
                        io_kind: IoErrorKind::InvalidData,
                        message: format!(
                            "remote ETag changed for '{}': expected {expected}, got {actual}",
                            self.key
                        ),
                        offset: Some(offset),
                    });
                }

                let cr_raw = header_str(resp.headers(), "content-range").ok_or_else(|| {
                    ImgError::IoError {
                        io_kind: IoErrorKind::InvalidData,
                        message: format!("missing Content-Range header on 206 from '{}'", self.url),
                        offset: Some(offset),
                    }
                })?;
                let Some(ContentRange::Bytes { start, end, total }) = parse_content_range(cr_raw)
                else {
                    return Err(ImgError::IoError {
                        io_kind: IoErrorKind::InvalidData,
                        message: format!("malformed Content-Range '{cr_raw}' from '{}'", self.url),
                        offset: Some(offset),
                    });
                };
                if start != offset || end < start || end > end_inclusive {
                    return Err(ImgError::IoError {
                        io_kind: IoErrorKind::InvalidData,
                        message: format!(
                            "unexpected Content-Range '{cr_raw}' for requested {range_hdr}"
                        ),
                        offset: Some(offset),
                    });
                }
                if let (Some(known), Some(reported)) = (self.known_len, total)
                    && known != reported
                {
                    return Err(ImgError::IoError {
                        io_kind: IoErrorKind::InvalidData,
                        message: format!(
                            "remote length changed for '{}': expected {known}, got {reported}",
                            self.key
                        ),
                        offset: Some(offset),
                    });
                }

                let expected_n = (end - start + 1) as usize;
                let mut reader = resp.body_mut().as_reader();
                let mut filled = 0usize;
                while filled < expected_n {
                    match reader.read(&mut dst[filled..expected_n]) {
                        Ok(0) => {
                            return Err(ImgError::IoError {
                                io_kind: IoErrorKind::UnexpectedEof,
                                message: format!(
                                    "truncated 206 body for '{}': expected {expected_n}, got {filled}",
                                    self.key
                                ),
                                offset: Some(offset + filled as u64),
                            });
                        }
                        Ok(n) => filled += n,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => {
                            return Err(ImgError::IoError {
                                io_kind: IoErrorKind::from(e.kind()),
                                message: format!("read 206 body '{}': {e}", self.key),
                                offset: Some(offset + filled as u64),
                            });
                        }
                    }
                }
                // Guard against trailing bytes beyond the declared Content-Range.
                let mut extra = [0u8; 1];
                if let Ok(1) = reader.read(&mut extra) {
                    return Err(ImgError::IoError {
                        io_kind: IoErrorKind::InvalidData,
                        message: format!(
                            "206 body exceeded Content-Range length {expected_n} for '{}'",
                            self.key
                        ),
                        offset: Some(offset + expected_n as u64),
                    });
                }
                Ok(expected_n)
            }
            other => Err(ImgError::IoError {
                io_kind: IoErrorKind::Other,
                message: format!("HTTP {other} on Range GET '{}'", self.url),
                offset: Some(offset),
            }),
        }
    }
}

struct HttpStagedSink {
    endpoint: HttpEndpoint,
    label: String,
    tmp: NamedTempFile,
    written: u64,
}

impl ByteSink for HttpStagedSink {
    fn write_chunk(&mut self, chunk: &[u8]) -> ImgResult<()> {
        self.tmp.write_all(chunk).map_err(|e| ImgError::IoError {
            io_kind: IoErrorKind::from(e.kind()),
            message: format!("{}: {e}", self.label),
            offset: Some(self.written),
        })?;
        self.written = self.written.saturating_add(chunk.len() as u64);
        Ok(())
    }

    fn finish(&mut self) -> ImgResult<()> {
        self.tmp.flush().map_err(|e| ImgError::IoError {
            io_kind: IoErrorKind::from(e.kind()),
            message: format!("flush {}: {e}", self.label),
            offset: Some(self.written),
        })
    }

    fn label(&self) -> &str {
        &self.label
    }
}

impl StagedSink for HttpStagedSink {
    fn as_byte_sink(&mut self) -> &mut dyn ByteSink {
        self
    }

    fn bytes_written(&self) -> u64 {
        self.written
    }

    fn commit(
        mut self: Box<Self>,
        final_key: &RelPath,
        expected_bytes: u64,
        expected_hash: AssetId,
        collision: CollisionPolicy,
    ) -> Result<CommitOutcome, TransferError> {
        if self.written != expected_bytes {
            return Err(TransferError::SizeMismatch {
                key: final_key.to_string(),
                expected: expected_bytes,
                actual: self.written,
            });
        }

        let target_key = match collision {
            CollisionPolicy::Overwrite => final_key.clone(),
            CollisionPolicy::Fail => {
                if SourceEndpoint::stat(&self.endpoint, final_key)?.is_some() {
                    return Err(TransferError::Collision {
                        dest_key: final_key.to_string(),
                        policy: CollisionPolicy::Fail,
                    });
                }
                final_key.clone()
            }
            CollisionPolicy::SkipIfSameHash => {
                if let Some(existing) = SourceEndpoint::stat(&self.endpoint, final_key)? {
                    let same = if let Some(h) = existing.blake3 {
                        h == expected_hash
                            && existing.size_bytes.is_none_or(|s| s == expected_bytes)
                    } else if existing.size_bytes.is_some_and(|s| s != expected_bytes) {
                        false
                    } else {
                        self.endpoint.hash_remote(final_key)? == expected_hash
                    };
                    if same {
                        return Ok(CommitOutcome::SkippedSameHash {
                            key: final_key.clone(),
                        });
                    }
                    return Err(TransferError::Collision {
                        dest_key: final_key.to_string(),
                        policy: CollisionPolicy::SkipIfSameHash,
                    });
                }
                final_key.clone()
            }
            CollisionPolicy::AutoSuffix => {
                let mut candidate = final_key.clone();
                let mut suffix = 0u32;
                while SourceEndpoint::stat(&self.endpoint, &candidate)?.is_some() {
                    suffix += 1;
                    if suffix > MAX_COLLISION_SUFFIX {
                        return Err(TransferError::Collision {
                            dest_key: final_key.to_string(),
                            policy: CollisionPolicy::AutoSuffix,
                        });
                    }
                    candidate = final_key.with_numeric_suffix(suffix)?;
                }
                candidate
            }
        };

        if self.endpoint.config.webdav_mkcol {
            self.endpoint.ensure_webdav_parents(&target_key)?;
        }

        self.tmp
            .as_file_mut()
            .seek(SeekFrom::Start(0))
            .map_err(|e| io_error("rewind HTTP staging file", e))?;

        let final_url = self.endpoint.uri.join_key(&target_key)?;
        match self.endpoint.config.upload_mode {
            HttpUploadMode::Put | HttpUploadMode::Post => {
                let method = if self.endpoint.config.upload_mode == HttpUploadMode::Put {
                    "PUT"
                } else {
                    "POST"
                };
                let resp = self.endpoint.send_reader(
                    method,
                    &final_url,
                    self.written,
                    expected_hash,
                    self.tmp.as_file_mut(),
                )?;
                let status = resp.status().as_u16();
                if !(200..300).contains(&status) {
                    return Err(TransferError::Http {
                        status,
                        url: final_url,
                        message: format!("{method} upload failed"),
                    });
                }
            }
            HttpUploadMode::WebDavMove => {
                let seq = PART_COUNTER.fetch_add(1, Ordering::Relaxed);
                let part_name = format!("{STAGING_PREFIX}{}-{seq}", std::process::id());
                let part_raw = if target_key.parent_dir().is_empty() {
                    part_name
                } else {
                    format!("{}/{part_name}", target_key.parent_dir())
                };
                let part_key = RelPath::parse(&part_raw)?;
                let part_url = self.endpoint.uri.join_key(&part_key)?;
                let put_resp = match self.endpoint.send_reader(
                    "PUT",
                    &part_url,
                    self.written,
                    expected_hash,
                    self.tmp.as_file_mut(),
                ) {
                    Ok(r) => r,
                    Err(err) => {
                        let _ = self.endpoint.send_empty("DELETE", &part_url, &[]);
                        return Err(err);
                    }
                };
                let put_status = put_resp.status().as_u16();
                if !(200..300).contains(&put_status) {
                    let _ = self.endpoint.send_empty("DELETE", &part_url, &[]);
                    return Err(TransferError::Http {
                        status: put_status,
                        url: part_url,
                        message: "WebDAV staged PUT failed".to_owned(),
                    });
                }
                let overwrite = if collision == CollisionPolicy::Overwrite {
                    "T"
                } else {
                    "F"
                };
                let mv_resp = match self.endpoint.send_empty(
                    "MOVE",
                    &part_url,
                    &[
                        ("Destination", final_url.as_str()),
                        ("Overwrite", overwrite),
                    ],
                ) {
                    Ok(r) => r,
                    Err(err) => {
                        let _ = self.endpoint.send_empty("DELETE", &part_url, &[]);
                        return Err(err);
                    }
                };
                let mv_status = mv_resp.status().as_u16();
                if !(200..300).contains(&mv_status) {
                    let _ = self.endpoint.send_empty("DELETE", &part_url, &[]);
                    if mv_status == 412 && collision != CollisionPolicy::Overwrite {
                        return Err(TransferError::Collision {
                            dest_key: target_key.to_string(),
                            policy: collision,
                        });
                    }
                    return Err(TransferError::Http {
                        status: mv_status,
                        url: final_url,
                        message: "WebDAV MOVE commit failed".to_owned(),
                    });
                }
            }
        }

        Ok(CommitOutcome::Committed {
            key: target_key,
            bytes_written: self.written,
        })
    }

    fn abort(self: Box<Self>) {
        let _ = self.tmp.close();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContentRange {
    Bytes {
        start: u64,
        end: u64,
        total: Option<u64>,
    },
    Unsatisfied {
        total: u64,
    },
}

fn parse_content_range(raw: &str) -> Option<ContentRange> {
    let rest = raw.trim().strip_prefix("bytes ")?;
    let (span, total_str) = rest.split_once('/')?;
    if span.trim() == "*" {
        let total = total_str.trim().parse::<u64>().ok()?;
        return Some(ContentRange::Unsatisfied { total });
    }
    let (s, e) = span.split_once('-')?;
    let start = s.trim().parse::<u64>().ok()?;
    let end = e.trim().parse::<u64>().ok()?;
    if end < start {
        return None;
    }
    let total = if total_str.trim() == "*" {
        None
    } else {
        let t = total_str.trim().parse::<u64>().ok()?;
        if end >= t {
            return None;
        }
        Some(t)
    };
    Some(ContentRange::Bytes { start, end, total })
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

fn parse_content_length(headers: &HeaderMap) -> Option<u64> {
    header_str(headers, "content-length").and_then(|s| s.trim().parse::<u64>().ok())
}

fn entry_from_headers(key: String, headers: &HeaderMap) -> EntryMeta {
    EntryMeta {
        key,
        size_bytes: parse_content_length(headers),
        mtime_ns: None,
        etag: header_str(headers, "etag").map(str::to_owned),
        blake3: header_str(headers, HEADER_BLAKE3).and_then(|s| AssetId::from_hex(s.trim()).ok()),
    }
}

fn read_bounded(
    reader: &mut dyn Read,
    max_bytes: u64,
    context: &str,
) -> Result<Vec<u8>, TransferError> {
    let mut out = Vec::new();
    let mut limited = reader.take(max_bytes.saturating_add(1));
    limited
        .read_to_end(&mut out)
        .map_err(|e| io_error(context, e))?;
    if (out.len() as u64) > max_bytes {
        return Err(TransferError::RangeUnsupported(format!(
            "{context} exceeded maximum buffer size {max_bytes} bytes"
        )));
    }
    Ok(out)
}

fn ureq_error(context: String, err: ureq::Error) -> TransferError {
    let retryable = matches!(
        err,
        ureq::Error::Timeout(_)
            | ureq::Error::Io(_)
            | ureq::Error::ConnectionFailed
            | ureq::Error::HostNotFound
    );
    TransferError::Io {
        context,
        message: err.to_string(),
        retryable,
    }
}

#[derive(Deserialize)]
struct JsonEntry {
    #[serde(alias = "name")]
    key: String,
    #[serde(default, alias = "size")]
    size_bytes: Option<u64>,
    #[serde(default)]
    mtime_ns: Option<i64>,
    #[serde(default)]
    etag: Option<String>,
    #[serde(default)]
    blake3: Option<AssetId>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum JsonListing {
    Array(Vec<JsonEntry>),
    Wrapped { entries: Vec<JsonEntry> },
}

fn parse_json_listing(text: &str, url: &str) -> Result<Vec<EntryMeta>, TransferError> {
    let parsed: JsonListing = serde_json::from_str(text).map_err(|e| TransferError::Io {
        context: format!("parse JSON listing {url}"),
        message: e.to_string(),
        retryable: false,
    })?;
    let raw = match parsed {
        JsonListing::Array(v) | JsonListing::Wrapped { entries: v } => v,
    };
    Ok(raw
        .into_iter()
        .filter(|e| {
            !e.key
                .rsplit('/')
                .next()
                .is_some_and(|n| n.starts_with(STAGING_PREFIX))
        })
        .map(|e| EntryMeta {
            key: e.key,
            size_bytes: e.size_bytes,
            mtime_ns: e.mtime_ns,
            etag: e.etag,
            blake3: e.blake3,
        })
        .collect())
}

fn parse_html_index_links(html: &str) -> Vec<RelPath> {
    static HREF_RE: OnceLock<Regex> = OnceLock::new();
    let re = HREF_RE.get_or_init(|| {
        Regex::new(r#"(?i)<a\s+[^>]*href\s*=\s*["']([^"']+)["']"#)
            .expect("static HTML href regex is valid")
    });
    let mut out = Vec::new();
    for cap in re.captures_iter(html) {
        let href = &cap[1];
        let cleaned = href.split(['?', '#']).next().unwrap_or(href);
        if cleaned.is_empty()
            || cleaned.starts_with('/')
            || cleaned.ends_with('/')
            || cleaned.contains("://")
        {
            continue;
        }
        let Ok(decoded) = percent_decode_utf8(cleaned) else {
            continue;
        };
        if let Ok(rel) = RelPath::parse(&decoded)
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
            Some(ContentRange::Bytes {
                start: 0,
                end: 99,
                total: Some(1000),
            })
        );
        assert_eq!(
            parse_content_range("bytes 10-10/*"),
            Some(ContentRange::Bytes {
                start: 10,
                end: 10,
                total: None,
            })
        );
        assert_eq!(
            parse_content_range("bytes */0"),
            Some(ContentRange::Unsatisfied { total: 0 })
        );
        assert_eq!(parse_content_range("bytes 100-50/1000"), None);
        assert_eq!(parse_content_range("bytes 0-100/100"), None);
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
        let links = parse_html_index_links(html);
        assert_eq!(
            links,
            vec![
                RelPath::parse("IMG_0001.JPG").unwrap(),
                RelPath::parse("IMG 0002.JPG").unwrap(),
                RelPath::parse("café.jpg").unwrap(),
            ]
        );
    }
}
