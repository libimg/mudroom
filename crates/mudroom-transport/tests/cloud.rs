use std::collections::{BTreeMap, HashMap};
use std::io::{self, Cursor};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use hmac::{Hmac, KeyInit, Mac};
use libimg_io::ByteSink;
use mudroom_core::*;
use mudroom_transport::cloud::{AZURE_API_VERSION, SigV4Input, auth::sha256_hex};
use mudroom_transport::*;
use roxmltree::Document;
use serde_json::{Value, json};
use sha2::Sha256;
use tempfile::TempDir;
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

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

fn req_hdr(req: &Request, name: &str) -> Option<String> {
    req.headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str().to_owned())
}

fn read_body(req: &mut Request) -> Vec<u8> {
    let mut b = Vec::new();
    req.as_reader().read_to_end(&mut b).unwrap();
    b
}

fn split_url(raw: &str) -> (&str, &str, Vec<(String, String)>) {
    let (path, qs) = raw.split_once('?').unwrap_or((raw, ""));
    let mut pairs = Vec::new();
    if !qs.is_empty() {
        for part in qs.split('&') {
            let (k, v) = part.split_once('=').unwrap_or((part, ""));
            pairs.push((
                percent_decode_utf8(k).unwrap_or_else(|_| k.into()),
                percent_decode_utf8(v).unwrap_or_else(|_| v.into()),
            ));
        }
    }
    (path, qs, pairs)
}

fn qget<'a>(q: &'a [(String, String)], k: &str) -> Option<&'a str> {
    q.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str())
}

fn parse_range(s: &str, len: usize) -> Option<(usize, usize)> {
    let (a, b) = s.strip_prefix("bytes=")?.split_once('-')?;
    let (start, end): (usize, usize) = (a.parse().ok()?, b.parse().ok()?);
    if start >= len || start > end {
        return None;
    }
    Some((start, end.min(len - 1)))
}

fn xml_esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn respond_bytes(req: Request, code: u16, hdrs: Vec<Header>, body: Vec<u8>) {
    let len = body.len();
    let r = Response::new(StatusCode(code), hdrs, Cursor::new(body), Some(len), None)
        .with_chunked_threshold(usize::MAX);
    let _ = req.respond(r);
}

fn respond_head(req: Request, code: u16, hdrs: Vec<Header>, len: usize) {
    let r = Response::new(StatusCode(code), hdrs, io::empty(), Some(len), None)
        .with_chunked_threshold(usize::MAX);
    let _ = req.respond(r);
}

struct MockServer {
    url: String,
    server: Arc<Server>,
    stop: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
}
impl MockServer {
    fn start(n: usize, f: impl Fn(Request, &str) + Send + Sync + 'static) -> Self {
        let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let f = Arc::new(f);
        let mut workers = Vec::with_capacity(n);
        for _ in 0..n {
            let (sv, st, fh, u) = (
                Arc::clone(&server),
                Arc::clone(&stop),
                Arc::clone(&f),
                url.clone(),
            );
            workers.push(thread::spawn(move || {
                while !st.load(Ordering::Acquire) {
                    match sv.recv() {
                        Ok(req) => fh(req, &u),
                        Err(_) => break,
                    }
                }
            }));
        }
        Self {
            url,
            server,
            stop,
            workers,
        }
    }
}
impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        for _ in &self.workers {
            self.server.unblock();
        }
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
    }
}

#[derive(Clone, Debug)]
struct RecReq {
    url: String,
    headers: Vec<(String, String)>,
}
impl RecReq {
    fn from(req: &Request) -> Self {
        let headers = req
            .headers()
            .iter()
            .map(|h| {
                (
                    h.field.as_str().as_str().to_ascii_lowercase(),
                    h.value.as_str().to_owned(),
                )
            })
            .collect();
        Self {
            url: req.url().to_owned(),
            headers,
        }
    }
    fn has_prefix(&self, p: &str) -> bool {
        self.headers.iter().any(|(k, _)| k.starts_with(p))
    }
    fn get(&self, k: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Clone)]
struct Obj {
    data: Vec<u8>,
    etag: String, // unquoted raw token, e.g. "v1" or "0x8D1"
    generation: u64,
    blake3: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    S3,
    Gcs,
    Azure,
}

type S3Mp = (String, Option<String>, BTreeMap<u32, (String, Vec<u8>)>);

#[derive(Default)]
struct CloudState {
    objs: BTreeMap<String, Obj>,
    page_size: usize,
    seq: u64,
    // S3 multipart: upload_id -> (key, blake3, parts: num -> (etag, bytes))
    s3_uploads: HashMap<String, S3Mp>,
    // GCS resumable: session_id -> (key, blake3, buf)
    gcs_sessions: HashMap<String, (String, Option<String>, Vec<u8>)>,
    // Azure uncommitted blocks: key -> (block_id -> bytes)
    az_blocks: HashMap<String, HashMap<String, Vec<u8>>>,
    az_blocklist_calls: usize,
    aborts: usize,
    mp_starts: usize,
    single_puts: usize,
    parts_uploaded: usize,
    get_calls: usize,
    // Fault injection
    fail_part_503_once: usize,
    fail_part_500_always: bool,
    fail_s3_complete_200_err: bool,
    s3_complete_override: Option<String>,
    s3_complete_keepalive_ws: bool,
    gcs_308_range_override: Option<Option<String>>,
    bad_list_xml: Option<String>,
    repeat_cursor: bool,
    missing_s3_cursor: bool,
    return_dtd: bool,
    fail_401_once: bool,
    redirect_to: Option<String>,
    evil_gcs_location: Option<String>,
    drift_on_range_ge: Option<usize>,
    drift_mode_header_only: bool,
    drift_gcs_gen_only: bool,
    cancel_after_part: Option<(usize, CancellationToken)>,
    verify_sigv4: Option<SigV4Signer>,
    sigv4_failures: Vec<String>,
    verify_az_key: Option<(String, Vec<u8>)>,
    az_key_failures: Vec<String>,
    recorded: Vec<RecReq>,
}

impl CloudState {
    fn put(&mut self, key: &str, data: Vec<u8>, etag: &str) {
        self.seq += 1;
        self.objs.insert(
            key.into(),
            Obj {
                data,
                etag: etag.into(),
                generation: self.seq,
                blake3: None,
            },
        );
    }
}

fn start_cloud(kind: Kind, state: Arc<Mutex<CloudState>>) -> MockServer {
    MockServer::start(8, move |mut req, base_url| {
        let body = read_body(&mut req);
        let raw_url = req.url().to_owned();
        let (path, _qs, query) = split_url(&raw_url);
        let method = req.method().clone();
        let rec = RecReq::from(&req);
        let mut st = state.lock().unwrap();
        st.recorded.push(rec);

        if let Some(target) = st.redirect_to.clone() {
            return respond_bytes(req, 307, vec![hdr("Location", &target)], Vec::new());
        }
        if st.fail_401_once {
            st.fail_401_once = false;
            return respond_bytes(req, 401, vec![], b"expired".to_vec());
        }
        if kind == Kind::S3
            && let Some(signer) = st.verify_sigv4.clone()
        {
            let auth = req_hdr(&req, "authorization").unwrap_or_default();
            let date = req_hdr(&req, "x-amz-date").unwrap_or_default();
            let ph = req_hdr(&req, "x-amz-content-sha256").unwrap_or_default();
            let host = req_hdr(&req, "host").unwrap_or_default();
            let exp_ph = sha256_hex(&body);
            if ph != exp_ph {
                st.sigv4_failures
                    .push(format!("payload hash {ph} != {exp_ph}"));
            } else if let Ok(ndt) = chrono::NaiveDateTime::parse_from_str(&date, "%Y%m%dT%H%M%SZ") {
                let sh = auth
                    .split("SignedHeaders=")
                    .nth(1)
                    .and_then(|s| s.split(',').next())
                    .unwrap_or("");
                let mut extra = Vec::new();
                for name in sh.split(';') {
                    if matches!(
                        name,
                        "host" | "x-amz-date" | "x-amz-content-sha256" | "x-amz-security-token"
                    ) {
                        continue;
                    }
                    if let Some(v) = req_hdr(&req, name) {
                        extra.push((name.to_owned(), v));
                    }
                }
                let qref: Vec<_> = query
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect();
                let href: Vec<_> = extra
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect();
                let signed = signer.sign(&SigV4Input {
                    method: method.as_str(),
                    canonical_uri: path,
                    query: &qref,
                    host: &host,
                    headers: &href,
                    payload_hash: &ph,
                    now: ndt.and_utc(),
                });
                let exp_auth = &signed.iter().find(|(k, _)| k == "authorization").unwrap().1;
                if &auth != exp_auth {
                    st.sigv4_failures
                        .push(format!("{method} {raw_url}: {auth} != {exp_auth}"));
                }
            } else {
                st.sigv4_failures.push(format!("bad x-amz-date '{date}'"));
            }
        }

        if kind == Kind::Azure
            && let Some((acct, key)) = st.verify_az_key.clone()
        {
            let h = |n: &str| req_hdr(&req, n).unwrap_or_default();
            let cl = match h("content-length").as_str() {
                "" | "0" => String::new(),
                v => v.to_owned(),
            };
            let mut ms = BTreeMap::new();
            for x in req.headers() {
                let lk = x.field.as_str().as_str().to_ascii_lowercase();
                if lk.starts_with("x-ms-") {
                    ms.insert(lk, x.value.as_str().trim().to_owned());
                }
            }
            let ch: String = ms.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
            let mut qp: BTreeMap<String, Vec<&str>> = BTreeMap::new();
            for (k, v) in &query {
                qp.entry(k.to_ascii_lowercase()).or_default().push(v);
            }
            let mut cr = format!("/{acct}{path}");
            for (k, mut vs) in qp {
                vs.sort_unstable();
                cr.push_str(&format!("\n{k}:{}", vs.join(",")));
            }
            let sts = format!(
                "{}\n{}\n{}\n{cl}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{ch}{cr}",
                method.as_str(),
                h("content-encoding"),
                h("content-language"),
                h("content-md5"),
                h("content-type"),
                h("date"),
                h("if-modified-since"),
                h("if-match"),
                h("if-none-match"),
                h("if-unmodified-since"),
                h("range"),
            );
            let mut mac = Hmac::<Sha256>::new_from_slice(&key).unwrap();
            mac.update(sts.as_bytes());
            let exp = format!(
                "SharedKey {acct}:{}",
                B64.encode(mac.finalize().into_bytes())
            );
            let got = h("authorization");
            if got != exp {
                st.az_key_failures
                    .push(format!("{method} {raw_url}: got {got}, want {exp}"));
            }
        }

        match kind {
            Kind::S3 => handle_s3(req, &method, path, &query, body, &mut st),
            Kind::Gcs => handle_gcs(req, &method, path, &query, body, base_url, &mut st),
            Kind::Azure => handle_azure(req, &method, path, &query, body, &mut st),
        }
    })
}

fn serve_get_or_range(
    req: Request,
    key: &str,
    meta_hdr: &str,
    with_gen: bool,
    gen_match: Option<&str>,
    st: &mut CloudState,
) {
    let Some(obj) = st.objs.get(key).cloned() else {
        return respond_bytes(req, 404, vec![], Vec::new());
    };
    st.get_calls += 1;
    let range = req_hdr(&req, "range");
    let mut etag = format!("\"{}\"", obj.etag);
    let mut generation = obj.generation;
    if let Some(r) = &range
        && let Some((start, _)) = parse_range(r, obj.data.len())
        && st.drift_on_range_ge.is_some_and(|off| start >= off)
    {
        if st.drift_gcs_gen_only {
            generation += 1;
        } else {
            etag = "\"drifted-v2\"".into();
            generation += 1;
        }
        if !st.drift_mode_header_only && !st.drift_gcs_gen_only {
            return respond_bytes(req, 412, vec![hdr("ETag", &etag)], Vec::new());
        }
    }
    if !st.drift_mode_header_only
        && let Some(im) = req_hdr(&req, "if-match")
        && im != etag
    {
        return respond_bytes(req, 412, vec![hdr("ETag", &etag)], Vec::new());
    }
    if !st.drift_gcs_gen_only
        && let Some(gm) = gen_match
        && gm != generation.to_string()
    {
        return respond_bytes(req, 412, vec![], Vec::new());
    }
    let mut hs = vec![
        hdr("ETag", &etag),
        hdr("Accept-Ranges", "bytes"),
        hdr("Last-Modified", "Wed, 30 Dec 2026 01:00:00 GMT"),
    ];
    if with_gen {
        hs.push(hdr("x-goog-generation", &generation.to_string()));
    }
    if let Some(b3) = &obj.blake3 {
        hs.push(hdr(meta_hdr, b3));
    }
    if let Some(r) = range {
        let Some((s, e)) = parse_range(&r, obj.data.len()) else {
            hs.push(hdr("Content-Range", &format!("bytes */{}", obj.data.len())));
            return respond_bytes(req, 416, hs, Vec::new());
        };
        hs.push(hdr(
            "Content-Range",
            &format!("bytes {s}-{e}/{}", obj.data.len()),
        ));
        return respond_bytes(req, 206, hs, obj.data[s..=e].to_vec());
    }
    respond_bytes(req, 200, hs, obj.data);
}

fn page_slice(
    st: &CloudState,
    pfx: &str,
    cursor: Option<&str>,
) -> (Vec<(String, Obj)>, Option<String>) {
    let all: Vec<_> = st
        .objs
        .iter()
        .filter(|(k, _)| k.starts_with(pfx))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let ps = if st.page_size == 0 {
        1000
    } else {
        st.page_size
    };
    let start: usize = cursor.and_then(|c| c.parse().ok()).unwrap_or(0);
    let end = (start + ps).min(all.len());
    let next = if st.repeat_cursor {
        Some("stuck-token".into())
    } else if end < all.len() {
        Some(end.to_string())
    } else {
        None
    };
    (all[start.min(all.len())..end].to_vec(), next)
}

fn maybe_fail_part(st: &mut CloudState) -> Option<u16> {
    if st.fail_part_500_always {
        return Some(500);
    }
    if st.fail_part_503_once > 0 {
        st.fail_part_503_once -= 1;
        return Some(503);
    }
    None
}

fn record_part_and_maybe_cancel(st: &mut CloudState) {
    st.parts_uploaded += 1;
    if let Some((n, tok)) = &st.cancel_after_part
        && st.parts_uploaded >= *n
    {
        tok.cancel();
    }
}

fn handle_s3(
    req: Request,
    m: &Method,
    path: &str,
    q: &[(String, String)],
    body: Vec<u8>,
    st: &mut CloudState,
) {
    let rest = path.trim_start_matches('/');
    let (_bucket, raw_key) = rest.split_once('/').unwrap_or((rest, ""));
    let key = percent_decode_utf8(raw_key).unwrap();
    if *m == Method::Get && raw_key.is_empty() && qget(q, "list-type") == Some("2") {
        if let Some(bad) = st.bad_list_xml.take() {
            return respond_bytes(req, 200, vec![], bad.into_bytes());
        }
        if st.return_dtd {
            let xxe = b"<!DOCTYPE foo [<!ENTITY xxe 'boom'>]><ListBucketResult/>";
            return respond_bytes(req, 200, vec![], xxe.to_vec());
        }
        let (items, next) = page_slice(
            st,
            qget(q, "prefix").unwrap_or(""),
            qget(q, "continuation-token"),
        );
        let mut xml =
            String::from("<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">");
        for (k, o) in items {
            let et = xml_esc(&format!("\"{}\"", o.etag));
            xml.push_str(&format!(
                "<Contents><Key>{}</Key><Size>{}</Size><ETag>{et}</ETag>\
                 <LastModified>2026-12-30T01:00:00.000Z</LastModified></Contents>",
                xml_esc(&k),
                o.data.len()
            ));
        }
        if let Some(tok) = next {
            xml.push_str("<IsTruncated>true</IsTruncated>");
            if !st.missing_s3_cursor {
                xml.push_str(&format!(
                    "<NextContinuationToken>{tok}</NextContinuationToken>"
                ));
            }
        } else {
            xml.push_str("<IsTruncated>false</IsTruncated>");
        }
        xml.push_str("</ListBucketResult>");
        return respond_bytes(
            req,
            200,
            vec![hdr("Content-Type", "application/xml")],
            xml.into(),
        );
    }
    match *m {
        Method::Head => {
            let Some(o) = st.objs.get(&key) else {
                return respond_head(req, 404, vec![], 0);
            };
            let mut hs = vec![
                hdr("ETag", &format!("\"{}\"", o.etag)),
                hdr("Accept-Ranges", "bytes"),
                hdr("Last-Modified", "Wed, 30 Dec 2026 01:00:00 GMT"),
            ];
            if let Some(b3) = &o.blake3 {
                hs.push(hdr("x-amz-meta-mudroom-blake3", b3));
            }
            respond_head(req, 200, hs, o.data.len());
        }
        Method::Get => serve_get_or_range(req, &key, "x-amz-meta-mudroom-blake3", false, None, st),
        Method::Post if qget(q, "uploads").is_some() => {
            st.seq += 1;
            st.mp_starts += 1;
            let id = format!("up-{}", st.seq);
            let b3 = req_hdr(&req, "x-amz-meta-mudroom-blake3");
            st.s3_uploads.insert(id.clone(), (key, b3, BTreeMap::new()));
            let xml = format!(
                "<InitiateMultipartUploadResult><UploadId>{id}</UploadId></InitiateMultipartUploadResult>"
            );
            respond_bytes(req, 200, vec![], xml.into());
        }
        Method::Put if qget(q, "uploadId").is_some() => {
            if let Some(code) = maybe_fail_part(st) {
                return respond_bytes(req, code, vec![], b"err".to_vec());
            }
            let id = qget(q, "uploadId").unwrap();
            let pn: u32 = qget(q, "partNumber").unwrap().parse().unwrap();
            let et = format!("\"p-{pn}-{}\"", body.len());
            let Some(up) = st.s3_uploads.get_mut(id) else {
                return respond_bytes(req, 404, vec![], Vec::new());
            };
            up.2.insert(pn, (et.clone(), body));
            record_part_and_maybe_cancel(st);
            respond_bytes(req, 200, vec![hdr("ETag", &et)], Vec::new());
        }
        Method::Post if qget(q, "uploadId").is_some() => {
            if let Some(raw) = st.s3_complete_override.take() {
                return respond_bytes(req, 200, vec![], raw.into_bytes());
            }
            if st.fail_s3_complete_200_err {
                st.fail_s3_complete_200_err = false;
                return respond_bytes(
                    req,
                    200,
                    vec![],
                    b"<Error><Code>InternalError</Code></Error>".to_vec(),
                );
            }
            let id = qget(q, "uploadId").unwrap();
            let Some((k, b3, parts)) = st.s3_uploads.remove(id) else {
                return respond_bytes(req, 404, vec![], Vec::new());
            };
            let text = String::from_utf8(body).unwrap();
            let doc = Document::parse(&text).unwrap();
            let mut data = Vec::new();
            for p in doc
                .root_element()
                .children()
                .filter(|n| n.has_tag_name("Part"))
            {
                let pn: u32 = p
                    .children()
                    .find(|n| n.has_tag_name("PartNumber"))
                    .unwrap()
                    .text()
                    .unwrap()
                    .parse()
                    .unwrap();
                let et = p
                    .children()
                    .find(|n| n.has_tag_name("ETag"))
                    .unwrap()
                    .text()
                    .unwrap();
                let (exp_et, bytes) = parts.get(&pn).expect("uploaded part");
                assert_eq!(et, exp_et);
                data.extend_from_slice(bytes);
            }
            st.seq += 1;
            let etag = format!("mp-{}", st.seq);
            let generation = st.seq;
            st.objs.insert(
                k,
                Obj {
                    data,
                    etag: etag.clone(),
                    generation,
                    blake3: b3,
                },
            );
            let pfx = if std::mem::take(&mut st.s3_complete_keepalive_ws) {
                "\u{feff}  \n\t<?xml version=\"1.0\" encoding=\"UTF-8\"?>"
            } else {
                ""
            };
            respond_bytes(
                req,
                200,
                vec![],
                format!("{pfx}<CompleteMultipartUploadResult><ETag>\"{etag}\"</ETag></CompleteMultipartUploadResult>").into(),
            );
        }
        Method::Delete if qget(q, "uploadId").is_some() => {
            let id = qget(q, "uploadId").unwrap();
            if st.s3_uploads.remove(id).is_some() {
                st.aborts += 1;
            }
            respond_bytes(req, 204, vec![], Vec::new());
        }
        Method::Put => {
            st.seq += 1;
            st.single_puts += 1;
            let b3 = req_hdr(&req, "x-amz-meta-mudroom-blake3");
            let etag = format!("s-{}", st.seq);
            let generation = st.seq;
            st.objs.insert(
                key,
                Obj {
                    data: body,
                    etag: etag.clone(),
                    generation,
                    blake3: b3,
                },
            );
            respond_bytes(
                req,
                200,
                vec![hdr("ETag", &format!("\"{etag}\""))],
                Vec::new(),
            );
        }
        Method::Delete => {
            st.objs.remove(&key);
            respond_bytes(req, 204, vec![], Vec::new());
        }
        _ => respond_bytes(req, 405, vec![], Vec::new()),
    }
}

fn handle_gcs(
    req: Request,
    m: &Method,
    path: &str,
    q: &[(String, String)],
    body: Vec<u8>,
    base_url: &str,
    st: &mut CloudState,
) {
    if let Some(sid) = path.strip_prefix("/session/") {
        match *m {
            Method::Delete => {
                if st.gcs_sessions.remove(sid).is_some() {
                    st.aborts += 1;
                }
                return respond_bytes(req, 499, vec![], Vec::new());
            }
            Method::Put => {
                if let Some(code) = maybe_fail_part(st) {
                    return respond_bytes(req, code, vec![], b"err".to_vec());
                }
                let cr = req_hdr(&req, "content-range").unwrap();
                let (span, tot) = cr.strip_prefix("bytes ").unwrap().split_once('/').unwrap();
                let Some(sess) = st.gcs_sessions.get_mut(sid) else {
                    return respond_bytes(req, 404, vec![], Vec::new());
                };
                if span != "*" {
                    let (s, e) = span.split_once('-').unwrap();
                    let (s, e): (usize, usize) = (s.parse().unwrap(), e.parse().unwrap());
                    assert_eq!(s, sess.2.len(), "contiguous GCS offset");
                    assert_eq!(e - s + 1, body.len());
                    sess.2.extend_from_slice(&body);
                }
                if tot == "*" {
                    let end = sess.2.len() - 1;
                    record_part_and_maybe_cancel(st);
                    let hs = match st.gcs_308_range_override.take() {
                        Some(None) => vec![],
                        Some(Some(r)) => vec![hdr("Range", &r)],
                        None => vec![hdr("Range", &format!("bytes=0-{end}"))],
                    };
                    return respond_bytes(req, 308, hs, Vec::new());
                }
                let total: usize = tot.parse().unwrap();
                let (k, b3, data) = st.gcs_sessions.remove(sid).unwrap();
                assert_eq!(data.len(), total);
                st.seq += 1;
                let etag = format!("g-{}", st.seq);
                let generation = st.seq;
                st.objs.insert(
                    k.clone(),
                    Obj {
                        data,
                        etag: etag.clone(),
                        generation,
                        blake3: b3,
                    },
                );
                let j = json!({ "name": k, "size": total.to_string(), "etag": etag, "generation": generation.to_string() });
                return respond_bytes(req, 200, vec![], j.to_string().into());
            }
            _ => return respond_bytes(req, 405, vec![], Vec::new()),
        }
    }
    if *m == Method::Post
        && path.starts_with("/upload/storage/v1/b/")
        && qget(q, "uploadType") == Some("resumable")
    {
        if let Some(evil) = st.evil_gcs_location.take() {
            return respond_bytes(req, 200, vec![hdr("Location", &evil)], Vec::new());
        }
        let v: Value = serde_json::from_slice(&body).unwrap();
        let name = v["name"].as_str().unwrap().to_owned();
        let b3 = v["metadata"]["mudroom-blake3"].as_str().map(str::to_owned);
        st.seq += 1;
        st.mp_starts += 1;
        let sid = format!("s-{}", st.seq);
        st.gcs_sessions.insert(sid.clone(), (name, b3, Vec::new()));
        let loc = format!("{base_url}/session/{sid}?upload_id={sid}");
        return respond_bytes(req, 200, vec![hdr("Location", &loc)], Vec::new());
    }
    let after = path.strip_prefix("/storage/v1/b/").unwrap();
    let (_bucket, tail) = after.split_once("/o").unwrap();
    let obj_json = |k: &str, o: &Obj| {
        let mut j = json!({
            "name": k,
            "size": o.data.len().to_string(),
            "etag": o.etag, // unquoted, matching real GCS JSON API
            "generation": o.generation.to_string(),
            "updated": "2026-12-30T01:00:00Z",
        });
        if let Some(b3) = &o.blake3 {
            j["metadata"] = json!({ "mudroom-blake3": b3 });
        }
        j
    };
    if tail.is_empty() && *m == Method::Get {
        let (items, next) = page_slice(st, qget(q, "prefix").unwrap_or(""), qget(q, "pageToken"));
        let mut j = json!({});
        if !items.is_empty() {
            j["items"] = Value::Array(items.iter().map(|(k, o)| obj_json(k, o)).collect());
        }
        if let Some(tok) = next {
            j["nextPageToken"] = Value::String(tok);
        }
        return respond_bytes(
            req,
            200,
            vec![hdr("Content-Type", "application/json")],
            j.to_string().into(),
        );
    }
    let enc_key = tail.strip_prefix('/').unwrap();
    assert!(
        !enc_key.contains('/'),
        "GCS object key must encode '/' as %2F: {enc_key}"
    );
    let key = percent_decode_utf8(enc_key).unwrap();
    match *m {
        Method::Get if qget(q, "alt") == Some("media") => serve_get_or_range(
            req,
            &key,
            "x-goog-meta-mudroom-blake3",
            true,
            qget(q, "ifGenerationMatch"),
            st,
        ),
        Method::Get => match st.objs.get(&key) {
            Some(o) => respond_bytes(req, 200, vec![], obj_json(&key, o).to_string().into()),
            None => respond_bytes(req, 404, vec![], Vec::new()),
        },
        Method::Delete => {
            st.objs.remove(&key);
            respond_bytes(req, 204, vec![], Vec::new());
        }
        _ => respond_bytes(req, 405, vec![], Vec::new()),
    }
}

fn handle_azure(
    req: Request,
    m: &Method,
    path: &str,
    q: &[(String, String)],
    body: Vec<u8>,
    st: &mut CloudState,
) {
    let rest = path.trim_start_matches('/');
    let (_acct, rest) = rest.split_once('/').unwrap();
    let (_cont, raw_key) = rest.split_once('/').unwrap_or((rest, ""));
    let key = percent_decode_utf8(raw_key).unwrap();
    if *m == Method::Get && raw_key.is_empty() && qget(q, "comp") == Some("list") {
        if let Some(bad) = st.bad_list_xml.take() {
            return respond_bytes(req, 200, vec![], bad.into_bytes());
        }
        let (items, next) = page_slice(st, qget(q, "prefix").unwrap_or(""), qget(q, "marker"));
        // Include UTF-8 BOM and unquoted <Etag>, matching real Azure Blob Storage.
        let mut xml = String::from(
            "\u{feff}<?xml version=\"1.0\" encoding=\"utf-8\"?><EnumerationResults><Blobs>",
        );
        for (k, o) in items {
            xml.push_str(&format!(
                "<Blob><Name>{}</Name><Properties><Content-Length>{}</Content-Length>\
                 <Etag>{}</Etag><Last-Modified>Wed, 30 Dec 2026 01:00:00 GMT</Last-Modified>\
                 </Properties></Blob>",
                xml_esc(&k),
                o.data.len(),
                xml_esc(&o.etag),
            ));
        }
        xml.push_str("</Blobs>");
        match next {
            Some(mk) => xml.push_str(&format!("<NextMarker>{mk}</NextMarker>")),
            None => xml.push_str("<NextMarker />"),
        }
        xml.push_str("</EnumerationResults>");
        return respond_bytes(
            req,
            200,
            vec![hdr("Content-Type", "application/xml")],
            xml.into(),
        );
    }
    match *m {
        Method::Head => {
            let Some(o) = st.objs.get(&key) else {
                return respond_head(req, 404, vec![], 0);
            };
            let mut hs = vec![
                hdr("ETag", &format!("\"{}\"", o.etag)),
                hdr("Accept-Ranges", "bytes"),
                hdr("Last-Modified", "Wed, 30 Dec 2026 01:00:00 GMT"),
            ];
            if let Some(b3) = &o.blake3 {
                hs.push(hdr("x-ms-meta-mudroom_blake3", b3));
            }
            respond_head(req, 200, hs, o.data.len());
        }
        Method::Get => serve_get_or_range(req, &key, "x-ms-meta-mudroom_blake3", false, None, st),
        Method::Put if qget(q, "comp") == Some("block") => {
            if let Some(code) = maybe_fail_part(st) {
                return respond_bytes(req, code, vec![], b"err".to_vec());
            }
            let bid = qget(q, "blockid").unwrap().to_owned();
            let raw_id = B64.decode(&bid).expect("valid base64 block id");
            assert_eq!(raw_id.len(), 25, "fixed-length Azure block ID");
            st.az_blocks.entry(key).or_default().insert(bid, body);
            record_part_and_maybe_cancel(st);
            respond_bytes(req, 201, vec![], Vec::new());
        }
        Method::Put if qget(q, "comp") == Some("blocklist") => {
            st.az_blocklist_calls += 1;
            let text = String::from_utf8(body).unwrap();
            let doc = Document::parse(&text).unwrap();
            let blocks = st.az_blocks.remove(&key).unwrap_or_default();
            let mut data = Vec::new();
            for n in doc
                .root_element()
                .children()
                .filter(|n| n.has_tag_name("Uncommitted"))
            {
                let bid = n.text().unwrap();
                data.extend_from_slice(blocks.get(bid).expect("staged uncommitted block"));
            }
            st.seq += 1;
            let b3 = req_hdr(&req, "x-ms-meta-mudroom_blake3");
            let etag = format!("0x8D{}", st.seq);
            let generation = st.seq;
            st.objs.insert(
                key,
                Obj {
                    data,
                    etag,
                    generation,
                    blake3: b3,
                },
            );
            respond_bytes(req, 201, vec![], Vec::new());
        }
        Method::Put => {
            assert_eq!(
                req_hdr(&req, "x-ms-blob-type").as_deref(),
                Some("BlockBlob")
            );
            st.seq += 1;
            st.single_puts += 1;
            let b3 = req_hdr(&req, "x-ms-meta-mudroom_blake3");
            let etag = format!("0x8D{}", st.seq);
            let generation = st.seq;
            st.objs.insert(
                key,
                Obj {
                    data: body,
                    etag,
                    generation,
                    blake3: b3,
                },
            );
            respond_bytes(req, 201, vec![], Vec::new());
        }
        Method::Delete => {
            st.objs.remove(&key);
            respond_bytes(req, 202, vec![], Vec::new());
        }
        _ => respond_bytes(req, 405, vec![], Vec::new()),
    }
}

fn fast_opts(part_size: usize) -> CloudOptions {
    CloudOptions {
        timeout: Duration::from_secs(5),
        part_size,
        max_retries: 2,
        retry_base: Duration::from_millis(2),
        ..Default::default()
    }
}

fn tx_with(template: &str, collision: CollisionPolicy) -> Arc<PathTransform> {
    Arc::new(
        PathTransform::compile(PathTransformConfig {
            template: template.into(),
            collision,
            ..Default::default()
        })
        .unwrap(),
    )
}

fn id_tx(col: CollisionPolicy) -> Arc<PathTransform> {
    tx_with(DEFAULT_TEMPLATE, col)
}

fn mk_s3(uri: &str, url: &str, opts: CloudOptions, signer: Option<SigV4Signer>) -> Arc<S3Endpoint> {
    let cfg = S3Config {
        endpoint: Some(url.into()),
        region: "us-west-2".into(),
        ..Default::default()
    };
    Arc::new(S3Endpoint::with_signer(EndpointUri::parse(uri).unwrap(), &cfg, opts, signer).unwrap())
}

fn mk_gcs(
    uri: &str,
    url: &str,
    opts: CloudOptions,
    tok: Option<TokenProvider>,
) -> Arc<GcsEndpoint> {
    let cfg = GcsConfig {
        endpoint: Some(url.into()),
        ..Default::default()
    };
    Arc::new(GcsEndpoint::with_token(EndpointUri::parse(uri).unwrap(), &cfg, opts, tok).unwrap())
}

fn mk_az(uri: &str, url: &str, opts: CloudOptions, auth: AzureAuth) -> Arc<AzureEndpoint> {
    let cfg = AzureConfig {
        endpoint: Some(url.into()),
        ..Default::default()
    };
    Arc::new(AzureEndpoint::with_auth(EndpointUri::parse(uri).unwrap(), &cfg, opts, auth).unwrap())
}

fn verify_watcher_restart(
    src: Arc<dyn SourceEndpoint>,
    state: &Arc<Mutex<CloudState>>,
    prefix: &str,
    expected_initial: usize,
) {
    let store = SeenStore::open_in_memory().unwrap();
    let wcfg = WatchConfig {
        quiescence: Duration::from_millis(30),
        poll_interval: Duration::from_millis(30),
        check_interval: Duration::from_millis(10),
        ..Default::default()
    };
    let h = Watcher::start_remote(Arc::clone(&src), wcfg, store.clone()).unwrap();
    let mut got = Vec::new();
    for _ in 0..expected_initial {
        let ev = h.events().recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(ev.kind, WatchEventKind::Created);
        h.mark_seen(&ev.entry, None).unwrap();
        got.push(ev.entry.key);
    }
    // Wait until watcher persists source_etag.
    let deadline = Instant::now() + Duration::from_secs(2);
    while store.get_source_etag(src.uri()).unwrap().is_none() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(15));
    }
    let saved = store
        .get_source_etag(src.uri())
        .unwrap()
        .expect("saved listing etag");
    assert_eq!(src.list(Some(&saved)).unwrap(), ListingResult::NotModified);
    h.stop();

    // Restart watcher: unchanged ETags produce zero events.
    let h2 = Watcher::start_remote(Arc::clone(&src), wcfg, store).unwrap();
    assert!(
        h2.events()
            .recv_timeout(Duration::from_millis(120))
            .is_err()
    );

    // Mutate one object's ETag -> Modified; delete another -> Removed.
    let first = &got[0];
    let second = &got[1];
    state
        .lock()
        .unwrap()
        .put(&format!("{prefix}{first}"), b"updated".to_vec(), "v-new");
    let ev = h2.events().recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(
        (ev.kind, ev.entry.key.as_str()),
        (WatchEventKind::Modified, first.as_str())
    );
    h2.mark_seen(&ev.entry, None).unwrap();

    state
        .lock()
        .unwrap()
        .objs
        .remove(&format!("{prefix}{second}"));
    let ev2 = h2.events().recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(
        (ev2.kind, ev2.entry.key.as_str()),
        (WatchEventKind::Removed, second.as_str())
    );
    h2.mark_removed(second).unwrap();
    h2.stop();
}

#[test]
fn oauth2_cache_single_flight_expiry_401_refresh_and_env_lookup() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mode = Arc::new(Mutex::new("normal"));
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let (cc, mc, bc) = (Arc::clone(&calls), Arc::clone(&mode), Arc::clone(&bodies));
    let tok_srv = MockServer::start(4, move |mut req, _| {
        let b = String::from_utf8(read_body(&mut req)).unwrap();
        bc.lock().unwrap().push(b);
        let n = cc.fetch_add(1, Ordering::SeqCst) + 1;
        thread::sleep(Duration::from_millis(30));
        let j = match *mc.lock().unwrap() {
            "zero" => {
                json!({ "access_token": format!("tok-{n}"), "expires_in": 0, "token_type": "Bearer" })
            }
            "huge" => json!({ "access_token": format!("tok-{n}"), "expires_in": u64::MAX }),
            "mac" => json!({ "access_token": "x", "token_type": "MAC" }),
            _ => {
                json!({ "access_token": format!("tok-{n}"), "expires_in": 3600, "token_type": "bearer" })
            }
        };
        respond_bytes(req, 200, vec![], j.to_string().into());
    });

    let creds = OAuth2Credentials {
        token_url: format!("{}/token", tok_srv.url),
        client_id: "cid".into(),
        client_secret: "csec".into(),
        refresh_token: "rtok".into(),
        scope: Some("read write".into()),
        expiry_margin: Duration::from_secs(60),
    };
    assert!(!format!("{creds:?}").contains("csec") && !format!("{creds:?}").contains("rtok"));
    let cache = Arc::new(OAuth2Cache::new(creds.clone(), Duration::from_secs(5)).unwrap());
    thread::scope(|sc| {
        let hs: Vec<_> = (0..8)
            .map(|_| sc.spawn(|| cache.access_token().unwrap()))
            .collect();
        for h in hs {
            assert_eq!(h.join().unwrap().as_ref(), "tok-1");
        }
    });
    assert_eq!(calls.load(Ordering::SeqCst), 1, "single-flight refresh");
    let form = bodies.lock().unwrap()[0].clone();
    for needle in [
        "grant_type=refresh_token",
        "client_id=cid",
        "client_secret=csec",
        "refresh_token=rtok",
        "scope=read+write",
    ] {
        assert!(form.contains(needle), "missing {needle} in {form}");
    }

    // 401 on GCS triggers single invalidation + refresh -> tok-2.
    let gstate = Arc::new(Mutex::new(CloudState {
        fail_401_once: true,
        ..Default::default()
    }));
    gstate.lock().unwrap().put("a.jpg", b"hi".to_vec(), "v1");
    let gsrv = start_cloud(Kind::Gcs, Arc::clone(&gstate));
    let gcs = mk_gcs(
        "gs://bucket",
        &gsrv.url,
        fast_opts(256 << 10),
        Some(TokenProvider::OAuth2(Arc::clone(&cache))),
    );
    let meta = SourceEndpoint::stat(&*gcs, &RelPath::parse("a.jpg").unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(meta.size_bytes, Some(2));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let auths: Vec<_> = gstate
        .lock()
        .unwrap()
        .recorded
        .iter()
        .map(|r| r.get("authorization").unwrap().to_owned())
        .collect();
    assert_eq!(auths, vec!["Bearer tok-1", "Bearer tok-2"]);

    // expires_in=0 refreshes immediately; u64::MAX doesn't overflow; non-Bearer rejected.
    *mode.lock().unwrap() = "zero";
    let c0 = OAuth2Cache::new(creds.clone(), Duration::from_secs(5)).unwrap();
    assert_ne!(c0.access_token().unwrap(), c0.access_token().unwrap());
    *mode.lock().unwrap() = "huge";
    let ch = OAuth2Cache::new(creds.clone(), Duration::from_secs(5)).unwrap();
    assert_eq!(ch.access_token().unwrap(), ch.access_token().unwrap());
    *mode.lock().unwrap() = "mac";
    let cm = OAuth2Cache::new(creds, Duration::from_secs(5)).unwrap();
    assert!(cm.access_token().is_err());

    // Deterministic env-lookup checks (no unsafe set_var).
    let empty = |_: &str| None;
    let opts = fast_opts(64 << 10);
    assert!(
        S3Endpoint::from_lookup(
            EndpointUri::parse("s3://bkt").unwrap(),
            &S3Config::default(),
            opts,
            &empty
        )
        .is_err()
    );
    assert!(
        S3Endpoint::from_lookup(
            EndpointUri::parse("s3://bkt").unwrap(),
            &S3Config {
                anonymous: true,
                ..Default::default()
            },
            opts,
            &empty
        )
        .is_ok()
    );
    assert!(
        S3Endpoint::from_lookup(
            EndpointUri::parse("s3://my.dotted.bkt").unwrap(),
            &S3Config {
                anonymous: true,
                ..Default::default()
            },
            opts,
            &empty
        )
        .is_ok()
    );
    let partial_gcs = |k: &str| (k == "MUDROOM_GCS_REFRESH_TOKEN").then(|| "rt".into());
    assert!(
        GcsEndpoint::from_lookup(
            EndpointUri::parse("gs://bkt").unwrap(),
            &GcsConfig::default(),
            opts,
            &partial_gcs
        )
        .is_err()
    );
    let wrong_acct = |k: &str| match k {
        "AZURE_STORAGE_ACCOUNT" => Some("acct1".into()),
        "AZURE_STORAGE_SAS" => Some("sv=1&sig=abc".into()),
        _ => None,
    };
    assert!(
        AzureEndpoint::from_lookup(
            EndpointUri::parse("az://acct2/cont").unwrap(),
            &AzureConfig::default(),
            opts,
            &wrong_acct
        )
        .is_err()
    );
    assert!(
        AzureEndpoint::from_lookup(
            EndpointUri::parse("az://acct1/cont").unwrap(),
            &AzureConfig::default(),
            opts,
            &wrong_acct
        )
        .is_ok()
    );
    let sk = AzureAuth::shared_key("acct1", &B64.encode(b"secret")).unwrap();
    assert!(
        AzureEndpoint::with_auth(
            EndpointUri::parse("az://acct2/cont").unwrap(),
            &AzureConfig::default(),
            opts,
            sk
        )
        .is_err()
    );
}

#[test]
fn s3_full_lifecycle_pagination_multipart_collision_and_watcher() {
    let signer = SigV4Signer::new("TESTAK", "TESTSK", Some("TESTSESS"), "us-west-2", "s3").unwrap();
    let state = Arc::new(Mutex::new(CloudState {
        page_size: 2,
        verify_sigv4: Some(signer.clone()),
        ..Default::default()
    }));
    {
        let mut s = state.lock().unwrap();
        s.put("raw/", Vec::new(), "dir");
        s.put("raw/sub/", Vec::new(), "dir2");
        s.put("raw/.mudroom-part-123", b"tmp".to_vec(), "tmp");
        s.put("raw2/outside.jpg", b"no".to_vec(), "out");
        s.put("raw/a&b.jpg", b"one".to_vec(), "e1");
        s.put("raw/café 1.jpg", b"two".to_vec(), "e2");
        s.put("raw/sub/c.dng", b"three".to_vec(), "e3");
        s.put("raw/d.jpg", b"four".to_vec(), "e4");
        s.put("raw/e.jpg", b"five".to_vec(), "e5");
    }
    let srv = start_cloud(Kind::S3, Arc::clone(&state));
    let part = 64 * 1024;
    let s3 = mk_s3("s3://photos/raw", &srv.url, fast_opts(part), Some(signer));

    // 3+ page ListObjectsV2 with prefix, escaping, dir/staging skips.
    let ListingResult::Entries { entries, etag } = s3.list(None).unwrap() else {
        panic!("expected entries");
    };
    let keys: Vec<_> = entries.iter().map(|e| e.key.as_str()).collect();
    assert_eq!(
        keys,
        vec!["a&b.jpg", "café 1.jpg", "d.jpg", "e.jpg", "sub/c.dng"]
    );
    assert!(
        entries
            .iter()
            .all(|e| e.mtime_ns.is_some() && e.etag.is_some())
    );
    assert_eq!(
        s3.list(etag.as_deref()).unwrap(),
        ListingResult::NotModified
    );

    // Pagination loop, missing token, and DTD/XXE guards.
    state.lock().unwrap().repeat_cursor = true;
    assert!(s3.list(None).is_err());
    {
        let mut s = state.lock().unwrap();
        s.repeat_cursor = false;
        s.missing_s3_cursor = true;
    }
    assert!(s3.list(None).is_err());
    {
        let mut s = state.lock().unwrap();
        s.missing_s3_cursor = false;
        s.return_dtd = true;
    }
    assert!(s3.list(None).is_err());
    state.lock().unwrap().return_dtd = false;

    // Upload 0 B, exact part_size (single PutObject), and 2.5 * part_size (multipart).
    let dir = TempDir::new().unwrap();
    let local_src = dir.path().join("src");
    let local_dst = dir.path().join("dst");
    std::fs::create_dir_all(&local_src).unwrap();
    let exact = payload(part, 1);
    let big = payload(part * 2 + 1234, 2);
    std::fs::write(local_src.join("zero.bin"), []).unwrap();
    std::fs::write(local_src.join("exact.bin"), &exact).unwrap();
    std::fs::write(local_src.join("big.bin"), &big).unwrap();
    let fsrc = Arc::new(FileEndpoint::from_path(&local_src).unwrap());
    let fdst = Arc::new(FileEndpoint::from_path(&local_dst).unwrap());

    let eng = TransportEngine::new(
        TransportConfig {
            chunk_size: 32 * 1024,
            stripe_threshold_bytes: 64 * 1024,
            threads: Some(4),
            ..Default::default()
        },
        None,
    )
    .unwrap();
    let rep = eng
        .transfer_batch(BatchTransferRequest {
            source: fsrc.clone(),
            destinations: vec![s3.clone()],
            entries: None,
            transform: id_tx(CollisionPolicy::Fail),
            mode: TransferMode::Copy,
            resume: false,
        })
        .unwrap();
    assert_eq!((rep.files_succeeded, rep.files_failed), (3, 0));
    {
        let s = state.lock().unwrap();
        assert_eq!(s.single_puts, 2, "0B and exact part_size use PutObject");
        assert_eq!(s.mp_starts, 1, "big uses multipart");
        assert!(s.s3_uploads.is_empty());
        assert_eq!(s.objs["raw/zero.bin"].data, b"");
        assert_eq!(s.objs["raw/exact.bin"].data, exact);
        assert_eq!(s.objs["raw/big.bin"].data, big);
    }

    // CollisionPolicy: SkipIfSameHash (metadata fast-path on exact, stream hash on big).
    let gets_before = state.lock().unwrap().get_calls;
    let r_skip = eng
        .transfer_one(TransferRequest {
            source: fsrc.clone(),
            destinations: vec![s3.clone()],
            entry: EntryMeta::new("exact.bin"),
            transform: id_tx(CollisionPolicy::SkipIfSameHash),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert_eq!(r_skip.destinations[0].status, TransferStatus::Skipped);
    assert_eq!(
        state.lock().unwrap().get_calls,
        gets_before,
        "metadata blake3 avoided GET"
    );

    let r_skip_big = eng
        .transfer_one(TransferRequest {
            source: fsrc.clone(),
            destinations: vec![s3.clone()],
            entry: EntryMeta::new("big.bin"),
            transform: id_tx(CollisionPolicy::SkipIfSameHash),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert_eq!(r_skip_big.destinations[0].status, TransferStatus::Skipped);

    // Fail, AutoSuffix (large -> spool -> big_1.bin), Overwrite, and {blake3_8} parent dir!
    let r_fail = eng
        .transfer_one(TransferRequest {
            source: fsrc.clone(),
            destinations: vec![s3.clone()],
            entry: EntryMeta::new("exact.bin"),
            transform: id_tx(CollisionPolicy::Fail),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert_eq!(r_fail.destinations[0].status, TransferStatus::Failed);

    let r_suf = eng
        .transfer_one(TransferRequest {
            source: fsrc.clone(),
            destinations: vec![s3.clone()],
            entry: EntryMeta::new("big.bin"),
            transform: id_tx(CollisionPolicy::AutoSuffix),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert_eq!(
        r_suf.destinations[0].dest_key.as_ref().unwrap().as_str(),
        "big_1.bin"
    );
    assert_eq!(state.lock().unwrap().objs["raw/big_1.bin"].data, big);

    let r_hash = eng
        .transfer_one(TransferRequest {
            source: fsrc.clone(),
            destinations: vec![s3.clone()],
            entry: EntryMeta::new("big.bin"),
            transform: tx_with("{blake3_8}/{stem}.{ext}", CollisionPolicy::Fail),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    let hk = format!("{}/big.bin", hash_bytes(&big).short_hex_8());
    assert_eq!(
        r_hash.destinations[0].dest_key.as_ref().unwrap().as_str(),
        hk
    );
    assert_eq!(state.lock().unwrap().objs[&format!("raw/{hk}")].data, big);

    // S3 HTTP 200 <Error> on CompleteMultipartUpload fails & aborts.
    state.lock().unwrap().fail_s3_complete_200_err = true;
    let r_200err = eng
        .transfer_one(TransferRequest {
            source: fsrc,
            destinations: vec![s3.clone()],
            entry: EntryMeta::new("big.bin"),
            transform: tx_with("err200.bin", CollisionPolicy::Overwrite),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert_eq!(r_200err.destinations[0].status, TransferStatus::Failed);
    {
        let s = state.lock().unwrap();
        assert_eq!(s.aborts, 1);
        assert!(!s.objs.contains_key("raw/err200.bin"));
        assert!(s.s3_uploads.is_empty());
    }

    // Striped Move download from S3 -> local file (verifies Range/206 + blake3 + DELETE).
    let r_mv = eng
        .transfer_one(TransferRequest {
            source: s3.clone(),
            destinations: vec![fdst],
            entry: EntryMeta {
                key: "big.bin".into(),
                size_bytes: Some(big.len() as u64),
                ..Default::default()
            },
            transform: id_tx(CollisionPolicy::Fail),
            mode: TransferMode::Move,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert_eq!(r_mv.method, Some(TransferMethod::Striped));
    assert!(r_mv.source_removed);
    assert_eq!(
        hash_file(&local_dst.join("big.bin")).unwrap().0,
        hash_bytes(&big)
    );
    assert!(!state.lock().unwrap().objs.contains_key("raw/big.bin"));

    // Watcher pagination + restart ETag dedup + Modified + Removed.
    let ListingResult::Entries { entries: cur, .. } = s3.list(None).unwrap() else {
        unreachable!()
    };
    verify_watcher_restart(s3, &state, "raw/", cur.len());

    // Every single S3 request passed strict SigV4 verification!
    let fails = state.lock().unwrap().sigv4_failures.clone();
    assert!(fails.is_empty(), "SigV4 failures: {fails:?}");
}

#[test]
fn gcs_full_lifecycle_pagination_resumable_collision_and_watcher() {
    let state = Arc::new(Mutex::new(CloudState {
        page_size: 2,
        ..Default::default()
    }));
    let srv = start_cloud(Kind::Gcs, Arc::clone(&state));
    let part = 256 * 1024; // real GCS 256 KiB granularity
    let gcs = mk_gcs(
        "gs://archive/2026",
        &srv.url,
        fast_opts(part),
        Some(TokenProvider::bearer("gcs-secret-tok").unwrap()),
    );

    // Empty bucket (no `items` key).
    let ListingResult::Entries { entries, .. } = gcs.list(None).unwrap() else {
        unreachable!()
    };
    assert!(entries.is_empty());

    {
        let mut s = state.lock().unwrap();
        for i in 0..5 {
            s.put(
                &format!("2026/img_{i}.jpg"),
                vec![i as u8; 16],
                &format!("g{i}"),
            );
        }
    }
    let ListingResult::Entries { entries, .. } = gcs.list(None).unwrap() else {
        unreachable!()
    };
    assert_eq!(entries.len(), 5);
    assert_eq!(entries[0].etag.as_deref(), Some("\"g0\"")); // normalized to quoted

    state.lock().unwrap().repeat_cursor = true;
    assert!(gcs.list(None).is_err());
    state.lock().unwrap().repeat_cursor = false;

    // Upload 0 B and 600 KiB (3 resumable chunks: 256K, 256K, 88K).
    let dir = TempDir::new().unwrap();
    let (lsrc, ldst) = (dir.path().join("src"), dir.path().join("dst"));
    std::fs::create_dir_all(&lsrc).unwrap();
    let big = payload(600 * 1024, 7);
    std::fs::write(lsrc.join("empty.bin"), []).unwrap();
    std::fs::write(lsrc.join("big.bin"), &big).unwrap();
    let fsrc = Arc::new(FileEndpoint::from_path(&lsrc).unwrap());
    let fdst = Arc::new(FileEndpoint::from_path(&ldst).unwrap());
    let eng = TransportEngine::new(
        TransportConfig {
            chunk_size: 128 * 1024,
            stripe_threshold_bytes: 256 * 1024,
            threads: Some(4),
            ..Default::default()
        },
        None,
    )
    .unwrap();
    let rep = eng
        .transfer_batch(BatchTransferRequest {
            source: fsrc.clone(),
            destinations: vec![gcs.clone()],
            entries: None,
            transform: id_tx(CollisionPolicy::Fail),
            mode: TransferMode::Copy,
            resume: false,
        })
        .unwrap();
    assert_eq!((rep.files_succeeded, rep.files_failed), (2, 0));
    {
        let s = state.lock().unwrap();
        assert_eq!(
            s.parts_uploaded, 2,
            "two 308 intermediate chunks + final 200"
        );
        assert!(s.gcs_sessions.is_empty());
        assert_eq!(s.objs["2026/empty.bin"].data, b"");
        assert_eq!(s.objs["2026/big.bin"].data, big);
    }

    // CollisionPolicy: SkipIfSameHash, AutoSuffix, Overwrite.
    let r_sk = eng
        .transfer_one(TransferRequest {
            source: fsrc.clone(),
            destinations: vec![gcs.clone()],
            entry: EntryMeta::new("empty.bin"),
            transform: id_tx(CollisionPolicy::SkipIfSameHash),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert_eq!(r_sk.destinations[0].status, TransferStatus::Skipped);
    let r_ow = eng
        .transfer_one(TransferRequest {
            source: fsrc.clone(),
            destinations: vec![gcs.clone()],
            entry: EntryMeta::new("empty.bin"),
            transform: id_tx(CollisionPolicy::Overwrite),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert_eq!(r_ow.destinations[0].status, TransferStatus::Committed);

    // Cross-origin resumable Location is rejected fail-closed with 0 hits to evil server.
    let evil_hits = Arc::new(AtomicUsize::new(0));
    let eh = Arc::clone(&evil_hits);
    let evil = MockServer::start(1, move |req, _| {
        eh.fetch_add(1, Ordering::SeqCst);
        respond_bytes(req, 200, vec![], Vec::new());
    });
    state.lock().unwrap().evil_gcs_location = Some(format!("{}/steal", evil.url));
    let r_evil = eng
        .transfer_one(TransferRequest {
            source: fsrc,
            destinations: vec![gcs.clone()],
            entry: EntryMeta::new("empty.bin"),
            transform: tx_with("evil.bin", CollisionPolicy::Fail),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert_eq!(r_evil.destinations[0].status, TransferStatus::Failed);
    assert_eq!(evil_hits.load(Ordering::SeqCst), 0);

    // Striped Move download (verifies ifGenerationMatch + Range/206 + DELETE).
    let r_mv = eng
        .transfer_one(TransferRequest {
            source: gcs.clone(),
            destinations: vec![fdst],
            entry: EntryMeta {
                key: "big.bin".into(),
                size_bytes: Some(big.len() as u64),
                ..Default::default()
            },
            transform: id_tx(CollisionPolicy::Fail),
            mode: TransferMode::Move,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert_eq!(r_mv.method, Some(TransferMethod::Striped));
    assert!(r_mv.source_removed);
    assert_eq!(
        hash_file(&ldst.join("big.bin")).unwrap().0,
        hash_bytes(&big)
    );
    assert!(
        state
            .lock()
            .unwrap()
            .recorded
            .iter()
            .any(|r| r.url.contains("ifGenerationMatch="))
    );

    verify_watcher_restart(gcs, &state, "2026/", 6);
}

#[test]
fn azure_full_lifecycle_sas_bearer_sharedkey_blocks_and_watcher() {
    let state = Arc::new(Mutex::new(CloudState {
        page_size: 2,
        ..Default::default()
    }));
    {
        let mut s = state.lock().unwrap();
        for i in 0..5 {
            s.put(
                &format!("p/f{i}.dng"),
                vec![i as u8; 32],
                &format!("0x8D0{i}"),
            );
        }
    }
    let srv = start_cloud(Kind::Azure, Arc::clone(&state));
    let raw_sas = "sv=2023-11-03&sp=racwdl&sig=AbC%2BdEf%2FgHi%3D";
    let part = 64 * 1024;
    let az_sas = mk_az(
        "az://myacct/photos/p",
        &srv.url,
        fast_opts(part),
        AzureAuth::sas(&format!("?{raw_sas}")).unwrap(),
    );

    // 3-page NextMarker listing with BOM & unquoted Etag normalization.
    let ListingResult::Entries { entries, .. } = az_sas.list(None).unwrap() else {
        unreachable!()
    };
    assert_eq!(entries.len(), 5);
    assert_eq!(entries[0].etag.as_deref(), Some("\"0x8D00\""));
    for r in &state.lock().unwrap().recorded {
        assert!(
            r.url.contains(raw_sas),
            "SAS must not be double-encoded: {}",
            r.url
        );
        assert_eq!(r.get("x-ms-version"), Some(AZURE_API_VERSION));
        assert!(r.get("x-ms-date").is_some());
        assert!(r.get("authorization").is_none());
    }

    // SAS secret redacted from error messages.
    let err = az_sas
        .open_stream(&RelPath::parse("missing.dng").unwrap())
        .err()
        .unwrap();
    assert!(
        !err.to_string().contains("AbC"),
        "SAS leaked in error: {err}"
    );

    // Repeated NextMarker rejected.
    state.lock().unwrap().repeat_cursor = true;
    assert!(az_sas.list(None).is_err());
    state.lock().unwrap().repeat_cursor = false;

    // Upload 0 B (Put Blob) + large (Put Block + Put Block List) with SharedKey, read with Bearer.
    let sk_raw = b"0123456789abcdef";
    state.lock().unwrap().verify_az_key = Some(("myacct".into(), sk_raw.to_vec()));
    let az_sk = mk_az(
        "az://myacct/photos/p",
        &srv.url,
        fast_opts(part),
        AzureAuth::shared_key("myacct", &B64.encode(sk_raw)).unwrap(),
    );
    let dir = TempDir::new().unwrap();
    let (lsrc, ldst) = (dir.path().join("src"), dir.path().join("dst"));
    std::fs::create_dir_all(&lsrc).unwrap();
    let big = payload(part * 2 + 555, 11);
    std::fs::write(lsrc.join("zero.bin"), []).unwrap();
    std::fs::write(lsrc.join("big.bin"), &big).unwrap();
    let fsrc = Arc::new(FileEndpoint::from_path(&lsrc).unwrap());
    let fdst = Arc::new(FileEndpoint::from_path(&ldst).unwrap());
    let eng = TransportEngine::new(
        TransportConfig {
            chunk_size: 32 * 1024,
            stripe_threshold_bytes: 64 * 1024,
            threads: Some(4),
            ..Default::default()
        },
        None,
    )
    .unwrap();
    let rep = eng
        .transfer_batch(BatchTransferRequest {
            source: fsrc.clone(),
            destinations: vec![az_sk.clone()],
            entries: None,
            transform: id_tx(CollisionPolicy::Fail),
            mode: TransferMode::Copy,
            resume: false,
        })
        .unwrap();
    assert_eq!((rep.files_succeeded, rep.files_failed), (2, 0));
    {
        let s = state.lock().unwrap();
        assert_eq!(s.single_puts, 1);
        assert_eq!(s.parts_uploaded, 3);
        assert_eq!(s.az_blocklist_calls, 1);
        assert!(s.az_blocks.is_empty());
        assert_eq!(s.objs["p/big.bin"].data, big);
        assert_eq!(
            s.objs["p/big.bin"].blake3.as_deref(),
            Some(hash_bytes(&big).to_hex().as_str())
        );
    }

    // SkipIfSameHash on large Azure blob uses x-ms-meta-mudroom_blake3 (0 GETs!).
    let gets0 = state.lock().unwrap().get_calls;
    let r_sk = eng
        .transfer_one(TransferRequest {
            source: fsrc,
            destinations: vec![az_sk],
            entry: EntryMeta::new("big.bin"),
            transform: id_tx(CollisionPolicy::SkipIfSameHash),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert_eq!(r_sk.destinations[0].status, TransferStatus::Skipped);
    assert_eq!(state.lock().unwrap().get_calls, gets0);

    {
        let mut s = state.lock().unwrap();
        assert!(
            s.az_key_failures.is_empty(),
            "SharedKey failures: {:?}",
            s.az_key_failures
        );
        s.verify_az_key = None;
    }

    // Striped Move with Bearer auth.
    let az_br = mk_az(
        "az://myacct/photos/p",
        &srv.url,
        fast_opts(part),
        AzureAuth::Bearer(TokenProvider::bearer("az-bearer-tok").unwrap()),
    );
    let r_mv = eng
        .transfer_one(TransferRequest {
            source: az_br.clone(),
            destinations: vec![fdst],
            entry: EntryMeta {
                key: "big.bin".into(),
                size_bytes: Some(big.len() as u64),
                ..Default::default()
            },
            transform: id_tx(CollisionPolicy::Fail),
            mode: TransferMode::Move,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert_eq!(r_mv.method, Some(TransferMethod::Striped));
    assert!(r_mv.source_removed);
    assert_eq!(
        hash_file(&ldst.join("big.bin")).unwrap().0,
        hash_bytes(&big)
    );

    verify_watcher_restart(az_br, &state, "p/", 6);
}

#[test]
fn cloud_abort_cleanup_retry_cancel_and_etag_drift() {
    let part = 64 * 1024;
    let big = payload(part * 3, 42);
    let dir = TempDir::new().unwrap();
    let lsrc = dir.path().join("src");
    std::fs::create_dir_all(&lsrc).unwrap();
    std::fs::write(lsrc.join("big.bin"), &big).unwrap();
    let fsrc = Arc::new(FileEndpoint::from_path(&lsrc).unwrap());

    let make_pair = |kind: Kind, url: &str| -> (Arc<dyn SourceEndpoint>, Arc<dyn DestEndpoint>) {
        let o = fast_opts(part);
        match kind {
            Kind::S3 => {
                let e = mk_s3("s3://bkt", url, o, None);
                (e.clone(), e)
            }
            Kind::Gcs => {
                let e = mk_gcs("gs://bkt", url, o, None);
                (e.clone(), e)
            }
            Kind::Azure => {
                let e = mk_az("az://acct/bkt", url, o, AzureAuth::Anonymous);
                (e.clone(), e)
            }
        }
    };

    for kind in [Kind::S3, Kind::Gcs, Kind::Azure] {
        // 1. Transient 503 retries and succeeds bit-accurately.
        let st = Arc::new(Mutex::new(CloudState {
            fail_part_503_once: 1,
            ..Default::default()
        }));
        let srv = start_cloud(kind, Arc::clone(&st));
        let (_, dst) = make_pair(kind, &srv.url);
        let eng = TransportEngine::new(
            TransportConfig {
                chunk_size: part,
                stripe_threshold_bytes: part as u64,
                threads: Some(1),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        let r = eng
            .transfer_one(TransferRequest {
                source: fsrc.clone(),
                destinations: vec![dst.clone()],
                entry: EntryMeta::new("big.bin"),
                transform: id_tx(CollisionPolicy::Fail),
                mode: TransferMode::Copy,
                sequence: 1,
                resume: false,
            })
            .unwrap();
        assert!(r.is_ok());
        assert_eq!(st.lock().unwrap().objs["big.bin"].data, big);

        // 2. Persistent mid-upload 500 aborts cleanly with zero committed objects.
        {
            let mut s = st.lock().unwrap();
            s.objs.clear();
            s.aborts = 0;
            s.az_blocklist_calls = 0;
            s.fail_part_500_always = true;
        }
        let r500 = eng
            .transfer_one(TransferRequest {
                source: fsrc.clone(),
                destinations: vec![dst.clone()],
                entry: EntryMeta::new("big.bin"),
                transform: id_tx(CollisionPolicy::Fail),
                mode: TransferMode::Copy,
                sequence: 1,
                resume: false,
            })
            .unwrap();
        assert_eq!(r500.destinations[0].status, TransferStatus::Failed);
        assert!(r500.destinations[0].retryable);
        {
            let s = st.lock().unwrap();
            assert!(s.objs.is_empty());
            match kind {
                Kind::S3 => assert!(s.aborts == 1 && s.s3_uploads.is_empty()),
                Kind::Gcs => assert!(s.aborts == 1 && s.gcs_sessions.is_empty()),
                Kind::Azure => assert_eq!(s.az_blocklist_calls, 0),
            }
        }

        // 3. CancellationToken triggered after part 1 uploaded -> abort & 0 committed.
        let eng_c = TransportEngine::new(
            TransportConfig {
                chunk_size: part,
                stripe_threshold_bytes: part as u64,
                threads: Some(1),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        {
            let mut s = st.lock().unwrap();
            s.fail_part_500_always = false;
            s.aborts = 0;
            s.parts_uploaded = 0;
            s.az_blocklist_calls = 0;
            s.cancel_after_part = Some((1, eng_c.cancel_token()));
        }
        let rc = eng_c.transfer_one(TransferRequest {
            source: fsrc.clone(),
            destinations: vec![dst.clone()],
            entry: EntryMeta::new("big.bin"),
            transform: id_tx(CollisionPolicy::Fail),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        });
        assert!(matches!(rc, Err(TransferError::Cancelled(_))), "got {rc:?}");
        {
            let s = st.lock().unwrap();
            assert!(s.objs.is_empty());
            assert!(s.parts_uploaded >= 1);
            match kind {
                Kind::S3 => assert!(s.aborts == 1 && s.s3_uploads.is_empty()),
                Kind::Gcs => assert!(s.aborts == 1 && s.gcs_sessions.is_empty()),
                Kind::Azure => assert_eq!(s.az_blocklist_calls, 0),
            }
        }

        // 4. Striped Range ETag drift (412 & header-only, plus GCS generation) aborts cloud dest!
        for header_only in [false, true] {
            let src_st = Arc::new(Mutex::new(CloudState {
                drift_on_range_ge: Some(part * 2),
                drift_mode_header_only: header_only,
                drift_gcs_gen_only: header_only && kind == Kind::Gcs,
                ..Default::default()
            }));
            src_st.lock().unwrap().put("big.bin", big.clone(), "v1");
            let src_srv = start_cloud(kind, src_st);
            let (csrc, _) = make_pair(kind, &src_srv.url);
            {
                let mut s = st.lock().unwrap();
                s.cancel_after_part = None;
                s.aborts = 0;
                s.parts_uploaded = 0;
                s.az_blocklist_calls = 0;
            }
            let rd = eng.transfer_one(TransferRequest {
                source: csrc,
                destinations: vec![dst.clone()],
                entry: EntryMeta {
                    key: "big.bin".into(),
                    size_bytes: Some(big.len() as u64),
                    ..Default::default()
                },
                transform: id_tx(CollisionPolicy::Fail),
                mode: TransferMode::Copy,
                sequence: 1,
                resume: false,
            });
            assert!(
                matches!(rd, Err(TransferError::EtagChanged(_))),
                "got {rd:?}"
            );
            let s = st.lock().unwrap();
            assert!(s.objs.is_empty());
            assert!(s.parts_uploaded >= 1, "multipart started before drift");
            match kind {
                Kind::S3 => assert!(s.aborts == 1 && s.s3_uploads.is_empty()),
                Kind::Gcs => assert!(s.aborts == 1 && s.gcs_sessions.is_empty()),
                Kind::Azure => assert_eq!(s.az_blocklist_calls, 0),
            }
        }
    }
}

#[test]
fn cloud_cross_endpoint_credential_and_redirect_isolation() {
    let s3_st = Arc::new(Mutex::new(CloudState::default()));
    s3_st
        .lock()
        .unwrap()
        .put("a.jpg", b"from-s3".to_vec(), "e1");
    let gcs_st = Arc::new(Mutex::new(CloudState::default()));
    let az_st = Arc::new(Mutex::new(CloudState::default()));
    let s3_srv = start_cloud(Kind::S3, Arc::clone(&s3_st));
    let gcs_srv = start_cloud(Kind::Gcs, Arc::clone(&gcs_st));
    let az_srv = start_cloud(Kind::Azure, Arc::clone(&az_st));

    let pub_recs = Arc::new(Mutex::new(Vec::new()));
    let pr = Arc::clone(&pub_recs);
    let pub_srv = MockServer::start(2, move |req, _| {
        pr.lock().unwrap().push(RecReq::from(&req));
        respond_bytes(req, 200, vec![hdr("ETag", "\"p1\"")], b"public".to_vec());
    });

    let opts = fast_opts(64 << 10);
    let s3 = mk_s3(
        "s3://src",
        &s3_srv.url,
        opts,
        Some(SigV4Signer::new("S3KEY", "S3SEC", Some("S3SESS"), "us-west-2", "s3").unwrap()),
    );
    let gcs = mk_gcs(
        "gs://dst",
        &gcs_srv.url,
        opts,
        Some(TokenProvider::bearer("GCS_ONLY_TOKEN").unwrap()),
    );
    let az = mk_az(
        "az://acct/dst",
        &az_srv.url,
        opts,
        AzureAuth::sas("sv=2023&sig=AZ_ONLY_SAS").unwrap(),
    );
    let pub_ep = Arc::new(
        HttpEndpoint::new(
            EndpointUri::parse(&pub_srv.url).unwrap(),
            HttpConfig::default(),
        )
        .unwrap(),
    );

    let eng = TransportEngine::new(TransportConfig::default(), None).unwrap();
    // s3://src -> gs://dst + az://acct/dst
    let r1 = eng
        .transfer_one(TransferRequest {
            source: s3.clone(),
            destinations: vec![gcs.clone(), az.clone()],
            entry: EntryMeta::new("a.jpg"),
            transform: id_tx(CollisionPolicy::Fail),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert!(r1.is_ok());
    // http://public -> az://acct/dst
    let r2 = eng
        .transfer_one(TransferRequest {
            source: pub_ep,
            destinations: vec![az.clone()],
            entry: EntryMeta::new("pub.jpg"),
            transform: id_tx(CollisionPolicy::Fail),
            mode: TransferMode::Copy,
            sequence: 2,
            resume: false,
        })
        .unwrap();
    assert!(r2.is_ok());

    for r in &s3_st.lock().unwrap().recorded {
        assert!(!r.has_prefix("x-ms-") && !r.url.contains("AZ_ONLY_SAS"));
        assert!(!r.get("authorization").unwrap().contains("GCS_ONLY_TOKEN"));
    }
    for r in &gcs_st.lock().unwrap().recorded {
        assert!(!r.has_prefix("x-amz-") && !r.has_prefix("x-ms-"));
        assert!(!r.url.contains("AZ_ONLY_SAS"));
        assert_eq!(r.get("authorization"), Some("Bearer GCS_ONLY_TOKEN"));
    }
    for r in &az_st.lock().unwrap().recorded {
        assert!(!r.has_prefix("x-amz-") && r.get("authorization").is_none());
        assert!(r.url.contains("AZ_ONLY_SAS"));
    }
    for r in pub_recs.lock().unwrap().iter() {
        assert!(!r.has_prefix("x-amz-") && !r.has_prefix("x-ms-"));
        assert!(r.get("authorization").is_none() && !r.url.contains("AZ_ONLY_SAS"));
    }

    // 307 redirects are NEVER followed (zero auth header/SAS leakage to evil origin).
    let evil_hits = Arc::new(AtomicUsize::new(0));
    let eh = Arc::clone(&evil_hits);
    let evil = MockServer::start(1, move |req, _| {
        eh.fetch_add(1, Ordering::SeqCst);
        respond_bytes(req, 200, vec![], Vec::new());
    });
    for st in [&s3_st, &gcs_st, &az_st] {
        st.lock().unwrap().redirect_to = Some(format!("{}/leak", evil.url));
    }
    let k = RelPath::parse("a.jpg").unwrap();
    assert!(matches!(
        SourceEndpoint::stat(&*s3, &k),
        Err(TransferError::Http(307, _))
    ));
    assert!(matches!(
        SourceEndpoint::stat(&*gcs, &k),
        Err(TransferError::Http(307, _))
    ));
    assert!(matches!(
        SourceEndpoint::stat(&*az, &k),
        Err(TransferError::Http(307, _))
    ));
    assert_eq!(evil_hits.load(Ordering::SeqCst), 0);
}

#[test]
fn wave3_p2_batch_stripe_cap_and_head_fallback_and_etag() {
    // P2.1: transfer_batch caps concurrent Range requests at source_concurrency across files.
    let data = Arc::new(payload(128 * 1024, 99));
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let overlap = Arc::new((Mutex::new(false), Condvar::new()));
    let (dc, ac, pc, oc) = (
        Arc::clone(&data),
        Arc::clone(&active),
        Arc::clone(&peak),
        Arc::clone(&overlap),
    );
    let srv = MockServer::start(16, move |req, _| {
        let p = req.url().to_owned();
        if *req.method() == Method::Head {
            if p == "/nohead405.bin" {
                return respond_head(req, 405, vec![], 0);
            }
            if p == "/nohead501.bin" {
                return respond_head(req, 501, vec![], 0);
            }
            let hs = vec![hdr("ETag", "\"head-v1\""), hdr("Accept-Ranges", "bytes")];
            return respond_head(req, 200, hs, dc.len());
        }
        if let Some(r) = req_hdr(&req, "range") {
            let cur = ac.fetch_add(1, Ordering::SeqCst) + 1;
            pc.fetch_max(cur, Ordering::SeqCst);
            if p == "/single.bin" {
                let (mu, cv) = &*oc;
                let mut seen = mu.lock().unwrap();
                if cur >= 2 {
                    *seen = true;
                    cv.notify_all();
                } else {
                    let _ = cv
                        .wait_timeout_while(seen, Duration::from_millis(500), |s| !*s)
                        .unwrap();
                }
            } else {
                thread::sleep(Duration::from_millis(25));
            }
            ac.fetch_sub(1, Ordering::SeqCst);
            let (s, e) = parse_range(&r, dc.len()).unwrap();
            let hs = vec![
                hdr("ETag", "\"head-v1\""),
                hdr("Content-Range", &format!("bytes {s}-{e}/{}", dc.len())),
            ];
            return respond_bytes(req, 206, hs, dc[s..=e].to_vec());
        }
        respond_bytes(req, 200, vec![hdr("ETag", "\"get-v1\"")], (*dc).clone());
    });

    let src = Arc::new(
        HttpEndpoint::new(EndpointUri::parse(&srv.url).unwrap(), HttpConfig::default()).unwrap(),
    );
    let store = SeenStore::open_in_memory().unwrap();
    let eng = TransportEngine::new(
        TransportConfig {
            threads: Some(8),
            source_concurrency: Some(4),
            in_flight_chunks: 4,
            chunk_size: 32 * 1024,
            stripe_threshold_bytes: 64 * 1024,
            ..Default::default()
        },
        Some(store.clone()),
    )
    .unwrap();
    let dir = TempDir::new().unwrap();
    let dst = Arc::new(FileEndpoint::from_path(dir.path()).unwrap());

    for n_files in [4usize, 2usize] {
        peak.store(0, Ordering::SeqCst);
        let entries = (0..n_files)
            .map(|i| EntryMeta {
                key: format!("f_{n_files}_{i}.bin"),
                size_bytes: Some(data.len() as u64),
                ..Default::default()
            })
            .collect();
        let rep = eng
            .transfer_batch(BatchTransferRequest {
                source: src.clone(),
                destinations: vec![dst.clone()],
                entries: Some(entries),
                transform: id_tx(CollisionPolicy::Fail),
                mode: TransferMode::Copy,
                resume: false,
            })
            .unwrap();
        assert_eq!(rep.files_succeeded, n_files);
        assert_eq!(rep.stats.striped_reads, n_files as u64);
        let got_peak = peak.load(Ordering::SeqCst);
        assert!(
            got_peak <= 4,
            "n_files={n_files}: peak {got_peak} exceeded concurrency 4"
        );
    }

    // 1-file batch still uses full stripe concurrency, and P2.2b records HEAD ETag in journal!
    peak.store(0, Ordering::SeqCst);
    let rep1 = eng
        .transfer_batch(BatchTransferRequest {
            source: src.clone(),
            destinations: vec![dst.clone()],
            entries: Some(vec![EntryMeta {
                key: "single.bin".into(),
                size_bytes: Some(data.len() as u64),
                etag: None,
                ..Default::default()
            }]),
            transform: id_tx(CollisionPolicy::Fail),
            mode: TransferMode::Copy,
            resume: false,
        })
        .unwrap();
    assert_eq!(rep1.stats.striped_reads, 1);
    assert!(
        peak.load(Ordering::SeqCst) >= 2,
        "1-file batch should stripe in parallel"
    );
    assert!(peak.load(Ordering::SeqCst) <= 4);
    let rec = store
        .get_transfer(
            SourceEndpoint::uri(&*src),
            "single.bin",
            DestEndpoint::uri(&*dst),
        )
        .unwrap()
        .unwrap();
    assert_eq!(rec.source.etag.as_deref(), Some("\"head-v1\""));

    // P2.2a: HEAD 405 and 501 fall back cleanly to open_checked streaming.
    for name in ["nohead405.bin", "nohead501.bin"] {
        let r = eng
            .transfer_one(TransferRequest {
                source: src.clone(),
                destinations: vec![dst.clone()],
                entry: EntryMeta {
                    key: name.into(),
                    size_bytes: Some(data.len() as u64),
                    ..Default::default()
                },
                transform: id_tx(CollisionPolicy::Fail),
                mode: TransferMode::Copy,
                sequence: 1,
                resume: false,
            })
            .unwrap();
        assert!(r.is_ok());
        assert_eq!(r.method, Some(TransferMethod::Stream));
        assert_eq!(
            hash_file(&dir.path().join(name)).unwrap().0,
            hash_bytes(&data)
        );
        let rec = store
            .get_transfer(SourceEndpoint::uri(&*src), name, DestEndpoint::uri(&*dst))
            .unwrap()
            .unwrap();
        assert_eq!(rec.source.etag.as_deref(), Some("\"get-v1\""));
    }
}

#[test]
fn cloud_self_move_s3_complete_gcs_308_and_xml_root_regressions() {
    let part = 64 * 1024;
    let opts = fast_opts(part);
    let eng = TransportEngine::new(
        TransportConfig {
            chunk_size: part,
            stripe_threshold_bytes: part as u64,
            threads: Some(1),
            ..Default::default()
        },
        None,
    )
    .unwrap();

    // P1.1: cloud self-Move with non-canonical percent-encoding must NOT delete the only copy.
    let s3_st = Arc::new(Mutex::new(CloudState::default()));
    let s3_srv = start_cloud(Kind::S3, Arc::clone(&s3_st));
    for (src_u, dst_u, obj_key, col) in [
        (
            "s3://bkt/a%2Bb",
            "s3://bkt/a+b",
            "a+b/p.jpg",
            CollisionPolicy::SkipIfSameHash,
        ),
        (
            "s3://bkt/a%2Bb",
            "s3://bkt/a+b",
            "a+b/p.jpg",
            CollisionPolicy::Overwrite,
        ),
        (
            "s3://bkt/caf%c3%a9",
            "s3://bkt/café",
            "café/p.jpg",
            CollisionPolicy::SkipIfSameHash,
        ),
    ] {
        s3_st
            .lock()
            .unwrap()
            .put(obj_key, b"precious".to_vec(), "v1");
        let r = eng
            .transfer_one(TransferRequest {
                source: mk_s3(src_u, &s3_srv.url, opts, None),
                destinations: vec![mk_s3(dst_u, &s3_srv.url, opts, None)],
                entry: EntryMeta::new("p.jpg"),
                transform: id_tx(col),
                mode: TransferMode::Move,
                sequence: 1,
                resume: false,
            })
            .unwrap();
        assert!(r.is_ok());
        assert!(!r.source_removed, "self-move removed {src_u} -> {dst_u}");
        assert_eq!(s3_st.lock().unwrap().objs[obj_key].data, b"precious");
    }

    // P1.2: S3 CompleteMultipartUpload rejects empty/whitespace/unexpected 200 OK (and preserves
    // source on Move), while accepting BOM + leading keep-alive whitespace before `<?xml`.
    let dir = TempDir::new().unwrap();
    let big = payload(part * 2 + 17, 77);
    let src_file = dir.path().join("big.bin");
    std::fs::write(&src_file, &big).unwrap();
    let fsrc = Arc::new(FileEndpoint::from_path(dir.path()).unwrap());
    let s3 = mk_s3("s3://bkt", &s3_srv.url, opts, None);
    for (idx, bad_body) in ["", "   \n\t ", "<Unexpected/>"].into_iter().enumerate() {
        {
            let mut s = s3_st.lock().unwrap();
            s.aborts = 0;
            s.s3_complete_override = Some(bad_body.into());
        }
        let key = format!("bad_{idx}.bin");
        let r = eng
            .transfer_one(TransferRequest {
                source: fsrc.clone(),
                destinations: vec![s3.clone()],
                entry: EntryMeta::new("big.bin"),
                transform: tx_with(&key, CollisionPolicy::Fail),
                mode: TransferMode::Move,
                sequence: 1,
                resume: false,
            })
            .unwrap();
        assert_eq!(
            r.destinations[0].status,
            TransferStatus::Failed,
            "body={bad_body:?}"
        );
        assert!(r.destinations[0].retryable, "body={bad_body:?}");
        assert!(!r.source_removed && src_file.exists());
        let s = s3_st.lock().unwrap();
        assert_eq!(s.aborts, 1, "body={bad_body:?}");
        assert!(s.s3_uploads.is_empty() && !s.objs.contains_key(&key));
    }
    s3_st.lock().unwrap().s3_complete_keepalive_ws = true;
    let r_ok = eng
        .transfer_one(TransferRequest {
            source: fsrc.clone(),
            destinations: vec![s3.clone()],
            entry: EntryMeta::new("big.bin"),
            transform: tx_with("keepalive.bin", CollisionPolicy::Fail),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert!(r_ok.is_ok(), "{r_ok:?}");
    assert_eq!(s3_st.lock().unwrap().objs["keepalive.bin"].data, big);

    // P2.1: direct open_staged(&hint) allows committing > part_size under a different final key.
    let mut sink = s3
        .open_staged(&RelPath::parse("hint.bin").unwrap())
        .unwrap();
    sink.write_chunk(&big).unwrap();
    sink.finish().unwrap();
    let final_k = RelPath::parse("renamed.bin").unwrap();
    let out = sink
        .commit(
            &final_k,
            big.len() as u64,
            hash_bytes(&big),
            CollisionPolicy::Fail,
        )
        .unwrap();
    assert_eq!(out, CommitOutcome::Committed(final_k, big.len() as u64));
    assert_eq!(s3_st.lock().unwrap().objs["renamed.bin"].data, big);

    // P1.3: GCS 308 without Range or with short Range fails closed (retryable) and aborts session.
    let gcs_st = Arc::new(Mutex::new(CloudState::default()));
    let gcs_srv = start_cloud(Kind::Gcs, Arc::clone(&gcs_st));
    let gcs = mk_gcs("gs://bkt", &gcs_srv.url, opts, None);
    for (idx, ov) in [None, Some("bytes=0-10".to_owned())]
        .into_iter()
        .enumerate()
    {
        {
            let mut s = gcs_st.lock().unwrap();
            s.aborts = 0;
            s.gcs_308_range_override = Some(ov.clone());
        }
        let r = eng
            .transfer_one(TransferRequest {
                source: fsrc.clone(),
                destinations: vec![gcs.clone()],
                entry: EntryMeta::new("big.bin"),
                transform: tx_with(&format!("g_{idx}.bin"), CollisionPolicy::Fail),
                mode: TransferMode::Copy,
                sequence: 1,
                resume: false,
            })
            .unwrap();
        assert_eq!(
            r.destinations[0].status,
            TransferStatus::Failed,
            "ov={ov:?}"
        );
        assert!(r.destinations[0].retryable, "ov={ov:?}");
        let s = gcs_st.lock().unwrap();
        assert_eq!(s.aborts, 1, "ov={ov:?}");
        assert!(s.gcs_sessions.is_empty() && s.objs.is_empty());
    }

    // P3.2: bare userinfo in same-origin GCS resumable Location is rejected.
    let user_loc = gcs_srv.url.replacen("http://", "http://user@", 1) + "/session/x";
    gcs_st.lock().unwrap().evil_gcs_location = Some(user_loc);
    let r_user = eng
        .transfer_one(TransferRequest {
            source: fsrc,
            destinations: vec![gcs],
            entry: EntryMeta::new("big.bin"),
            transform: tx_with("user.bin", CollisionPolicy::Fail),
            mode: TransferMode::Copy,
            sequence: 1,
            resume: false,
        })
        .unwrap();
    assert_eq!(r_user.destinations[0].status, TransferStatus::Failed);

    // P2.2: S3 and Azure list reject unexpected / <Error> 200 OK XML roots.
    let az_st = Arc::new(Mutex::new(CloudState::default()));
    let az_srv = start_cloud(Kind::Azure, Arc::clone(&az_st));
    let az = mk_az("az://acct/cnt", &az_srv.url, opts, AzureAuth::Anonymous);
    for bad in ["<Unexpected/>", "<Error><Code>InternalError</Code></Error>"] {
        s3_st.lock().unwrap().bad_list_xml = Some(bad.into());
        assert!(s3.list(None).is_err(), "S3 list accepted {bad}");
        az_st.lock().unwrap().bad_list_xml = Some(bad.into());
        assert!(az.list(None).is_err(), "Azure list accepted {bad}");
    }
}
