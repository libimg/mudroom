use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mudroom_core::*;
use mudroom_io::*;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use tempfile::TempDir;
use tiny_http::{Header, Method, Request, Response, Server};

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

fn qget(raw_url: &str, key: &str) -> Option<String> {
    let (_, qs) = raw_url.split_once('?')?;
    for part in qs.split('&') {
        let (k, v) = part.split_once('=').unwrap_or((part, ""));
        if k == key {
            return Some(percent_decode_utf8(v).unwrap_or_else(|_| v.to_owned()));
        }
    }
    None
}

struct LoopbackServer {
    url: String,
    stop: Arc<AtomicBool>,
    srv: Arc<Server>,
    join: Option<JoinHandle<()>>,
}

impl LoopbackServer {
    fn start(handler: impl Fn(Request, &str) + Send + Sync + 'static) -> Self {
        let srv = Arc::new(Server::http("127.0.0.1:0").expect("bind 127.0.0.1:0"));
        let addr = srv.server_addr().to_ip().unwrap();
        let url = format!("http://127.0.0.1:{}", addr.port());
        let stop = Arc::new(AtomicBool::new(false));
        let srv_c = Arc::clone(&srv);
        let stop_c = Arc::clone(&stop);
        let url_c = url.clone();
        let handler = Arc::new(handler);
        let join = thread::spawn(move || {
            while !stop_c.load(Ordering::Acquire) {
                match srv_c.recv_timeout(Duration::from_millis(25)) {
                    Ok(Some(req)) => handler(req, &url_c),
                    Ok(None) => {}
                    Err(_) => break,
                }
            }
        });
        Self {
            url,
            stop,
            srv,
            join: Some(join),
        }
    }
}

impl Drop for LoopbackServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.srv.unblock();
        if let Some(j) = self.join.take()
            && let Err(e) = j.join()
            && !std::thread::panicking()
        {
            std::panic::resume_unwind(e);
        }
    }
}

fn fast_opts(part_size: usize) -> CloudOptions {
    CloudOptions {
        timeout: Duration::from_secs(5),
        part_size,
        max_retries: 3,
        retry_base: Duration::from_millis(5),
        ..Default::default()
    }
}

#[test]
fn s3_wire_sigv4_case_insensitive_pagination_multipart_and_503_retry_after() {
    #[derive(Default)]
    struct S3Mock {
        objects: BTreeMap<String, Vec<u8>>,
        uploads: HashMap<String, BTreeMap<usize, Vec<u8>>>,
        next_uid: usize,
        saw_sigv4: usize,
        fail_503_once: bool,
    }

    let state = Arc::new(Mutex::new(S3Mock {
        fail_503_once: true,
        ..Default::default()
    }));
    {
        let mut s = state.lock().unwrap();
        s.objects.insert("seed/01.dng".into(), payload(2048, 1));
        s.objects.insert("seed/02.dng".into(), payload(2048, 2));
    }

    let st_c = Arc::clone(&state);
    let srv = LoopbackServer::start(move |mut req, _| {
        let auth = req_hdr(&req, "authorization").unwrap_or_default();
        let amz_date = req_hdr(&req, "x-amz-date").unwrap_or_default();
        let amz_hash = req_hdr(&req, "x-amz-content-sha256").unwrap_or_default();
        assert!(
            auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIA_SPEC/")
                && auth.contains("SignedHeaders=")
                && auth.contains("Signature="),
            "missing/malformed SigV4 header: {auth}"
        );
        assert_eq!(amz_date.len(), 16, "unexpected x-amz-date: {amz_date}");
        assert_eq!(
            amz_hash.len(),
            64,
            "unexpected x-amz-content-sha256: {amz_hash}"
        );

        let raw_url = req.url().to_owned();
        let (path, qs) = raw_url.split_once('?').unwrap_or((&raw_url, ""));
        let method = req.method().clone();

        if method == Method::Get && path == "/bucket" && qs.contains("list-type=2") {
            let mut st = st_c.lock().unwrap();
            st.saw_sigv4 += 1;
            let token = qget(&raw_url, "continuation-token");
            let keys: Vec<String> = st.objects.keys().cloned().collect();
            let (page, next_tok) = match token.as_deref() {
                None => (&keys[..1.min(keys.len())], (keys.len() > 1).then_some("p2")),
                Some("p2") => (&keys[1..], None),
                _ => (&[][..], None),
            };
            let mut xml = String::from(
                r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult><Name>bucket</Name>"#,
            );
            // Intentionally uppercase TRUE to test case-insensitive XML parsing.
            xml.push_str(&format!(
                "<IsTruncated>{}</IsTruncated>",
                if next_tok.is_some() { "TRUE" } else { "false" }
            ));
            if let Some(nt) = next_tok {
                xml.push_str(&format!(
                    "<NextContinuationToken>{nt}</NextContinuationToken>"
                ));
            }
            for k in page {
                let len = st.objects[k].len();
                xml.push_str(&format!(
                    "<Contents><Key>{k}</Key><Size>{len}</Size><ETag>\"etag-{k}\"</ETag></Contents>"
                ));
            }
            xml.push_str("</ListBucketResult>");
            let _ = req.respond(
                Response::from_string(xml)
                    .with_status_code(200)
                    .with_header(hdr("Content-Type", "application/xml")),
            );
            return;
        }

        let key = path.strip_prefix("/bucket/").unwrap_or("").to_owned();
        if method == Method::Head {
            let st = st_c.lock().unwrap();
            if let Some(data) = st.objects.get(&key) {
                let _ = req.respond(
                    Response::empty(200)
                        .with_header(hdr("Content-Length", &data.len().to_string()))
                        .with_header(hdr("ETag", &format!("\"etag-{key}\""))),
                );
            } else {
                let _ = req.respond(Response::empty(404));
            }
            return;
        }

        if method == Method::Get {
            let st = st_c.lock().unwrap();
            let Some(data) = st.objects.get(&key) else {
                let _ = req.respond(Response::empty(404));
                return;
            };
            let _ = req.respond(
                Response::from_data(data.clone())
                    .with_status_code(200)
                    .with_header(hdr("ETag", &format!("\"etag-{key}\""))),
            );
            return;
        }

        if method == Method::Post && (qs == "uploads" || qs == "uploads=") {
            let mut st = st_c.lock().unwrap();
            st.next_uid += 1;
            let uid = format!("mp-{}", st.next_uid);
            st.uploads.insert(uid.clone(), BTreeMap::new());
            let xml = format!(
                "<InitiateMultipartUploadResult><Bucket>bucket</Bucket><Key>{key}</Key><UploadId>{uid}</UploadId></InitiateMultipartUploadResult>"
            );
            let _ = req.respond(Response::from_string(xml).with_status_code(200));
            return;
        }

        if method == Method::Put
            && let (Some(uid), Some(pn)) =
                (qget(&raw_url, "uploadId"), qget(&raw_url, "partNumber"))
        {
            let body = read_body(&mut req);
            let mut st = st_c.lock().unwrap();
            if st.fail_503_once {
                st.fail_503_once = false;
                let _ = req.respond(
                    Response::from_string("<Error><Code>SlowDown</Code></Error>")
                        .with_status_code(503)
                        .with_header(hdr("Retry-After", "0.08")),
                );
                return;
            }
            let pnum: usize = pn.parse().unwrap();
            st.uploads.get_mut(&uid).unwrap().insert(pnum, body);
            let _ = req.respond(
                Response::empty(200).with_header(hdr("ETag", &format!("\"part-{pnum}\""))),
            );
            return;
        }

        if method == Method::Post
            && let Some(uid) = qget(&raw_url, "uploadId")
        {
            let _body = read_body(&mut req);
            let mut st = st_c.lock().unwrap();
            let parts = st.uploads.remove(&uid).unwrap();
            let mut merged = Vec::new();
            for (_, p) in parts {
                merged.extend_from_slice(&p);
            }
            st.objects.insert(key.clone(), merged);
            let xml = format!(
                "<CompleteMultipartUploadResult><Bucket>bucket</Bucket><Key>{key}</Key><ETag>\"etag-{key}\"</ETag></CompleteMultipartUploadResult>"
            );
            let _ = req.respond(Response::from_string(xml).with_status_code(200));
            return;
        }

        let _ = req.respond(Response::empty(400));
    });

    let cfg = S3Config {
        endpoint: Some(srv.url.clone()),
        region: "us-west-2".into(),
        ..Default::default()
    };
    let signer = SigV4Signer::new("AKIA_SPEC", "secret_spec", None, "us-west-2", "s3").unwrap();
    let opts = fast_opts(64 * 1024);
    let ep = S3Endpoint::with_signer(
        EndpointUri::parse("s3://bucket").unwrap(),
        &cfg,
        opts,
        Some(signer),
    )
    .unwrap();

    // Verify 2-page ListObjectsV2 pagination with uppercase IsTruncated=TRUE.
    let ListingResult::Entries { entries, .. } = ep.list(None).unwrap() else {
        panic!("expected entries");
    };
    assert_eq!(entries.len(), 2);

    // Verify multipart upload + 503 SlowDown Retry-After honor + read-back blake3.
    let big = payload(160 * 1024, 0xABCD_1234);
    let h = hash_bytes(&big);
    let key = RelPath::parse("ingest/shot.dng").unwrap();
    let t0 = Instant::now();
    let mut sink = ep.open_staged(&key).unwrap();
    sink.write_chunk(&big).unwrap();
    sink.finish().unwrap();
    sink.commit(&key, big.len() as u64, h, CollisionPolicy::Fail)
        .unwrap();
    assert!(
        t0.elapsed() >= Duration::from_millis(70),
        "must honor 503 Retry-After delay"
    );

    let mut stream = ep.open_stream(&key).unwrap();
    let mut got = Vec::new();
    std::io::Read::read_to_end(&mut stream.reader, &mut got).unwrap();
    assert_eq!(hash_bytes(&got), h);
    assert!(state.lock().unwrap().saw_sigv4 >= 1);
}

#[test]
fn gdrive_wire_308_partial_range_rewind_429_retry_after_and_next_page_token() {
    #[derive(Default)]
    struct DriveMock {
        files: HashMap<String, (String, Vec<u8>)>,
        sessions: HashMap<String, Vec<u8>>,
        next_id: usize,
        saw_all_drives: usize,
        send_429_once: bool,
        send_partial_308_once: bool,
    }

    let state = Arc::new(Mutex::new(DriveMock {
        send_429_once: true,
        send_partial_308_once: true,
        ..Default::default()
    }));
    {
        let mut st = state.lock().unwrap();
        st.files
            .insert("f1".into(), ("a.dng".into(), b"aaa".to_vec()));
        st.files
            .insert("f2".into(), ("b.dng".into(), b"bbb".to_vec()));
    }

    let st_c = Arc::clone(&state);
    let srv = LoopbackServer::start(move |mut req, base_url| {
        let auth = req_hdr(&req, "authorization").unwrap_or_default();
        assert_eq!(auth, "Bearer gdrive-spec-tok");

        let raw_url = req.url().to_owned();
        let (path, _) = raw_url.split_once('?').unwrap_or((&raw_url, ""));
        let method = req.method().clone();

        if method == Method::Get && path == "/drive/v3/files/root" {
            let _ = req.respond(
                Response::from_string(r#"{"id":"root","name":"My Drive","mimeType":"application/vnd.google-apps.folder"}"#)
                    .with_status_code(200)
                    .with_header(hdr("Content-Type", "application/json")),
            );
            return;
        }

        if method == Method::Get && path == "/drive/v3/changes/startPageToken" {
            let _ = req.respond(
                Response::from_string(r#"{"startPageToken":"100"}"#)
                    .with_status_code(200)
                    .with_header(hdr("Content-Type", "application/json")),
            );
            return;
        }

        if method == Method::Get && path == "/drive/v3/files" {
            let q = qget(&raw_url, "q").unwrap_or_default();
            let mut st = st_c.lock().unwrap();
            assert_eq!(qget(&raw_url, "supportsAllDrives").as_deref(), Some("true"));
            st.saw_all_drives += 1;

            if q.contains("name =") || q.contains("name=") {
                // Folder/file lookup by name -> none found so root/upload proceeds.
                let _ = req.respond(
                    Response::from_string(r#"{"files":[]}"#)
                        .with_status_code(200)
                        .with_header(hdr("Content-Type", "application/json")),
                );
                return;
            }
            let page_tok = qget(&raw_url, "pageToken");
            let resp = match page_tok.as_deref() {
                None => json!({
                    "nextPageToken": "tok-2",
                    "files": [{"id":"f1","name":"a.dng","mimeType":"application/octet-stream","size":"3","md5Checksum":"47bce5c74f589f4867dbd57e9ca9f808"}]
                }),
                Some("tok-2") => json!({
                    "files": [{"id":"f2","name":"b.dng","mimeType":"application/octet-stream","size":"3","md5Checksum":"08f8e0260c64418510cefb2b06eee5cd"}]
                }),
                _ => json!({"files":[]}),
            };
            let _ = req.respond(
                Response::from_string(resp.to_string())
                    .with_status_code(200)
                    .with_header(hdr("Content-Type", "application/json")),
            );
            return;
        }

        if method == Method::Post && path == "/upload/drive/v3/files" {
            let meta: Value = serde_json::from_slice(&read_body(&mut req)).unwrap();
            let name = meta["name"].as_str().unwrap().to_owned();
            let mut st = st_c.lock().unwrap();
            st.next_id += 1;
            let sid = format!("gsess-{}", st.next_id);
            st.sessions.insert(sid.clone(), Vec::new());
            st.files.insert(format!("name:{sid}"), (name, Vec::new()));
            let _ = req.respond(
                Response::empty(200)
                    .with_header(hdr("Location", &format!("{base_url}/upload/session/{sid}"))),
            );
            return;
        }

        if method == Method::Put && path.starts_with("/upload/session/") {
            let sid = path.strip_prefix("/upload/session/").unwrap().to_owned();
            let cr = req_hdr(&req, "content-range").expect("Content-Range required");
            let body = read_body(&mut req);
            let (range_part, total_str) =
                cr.strip_prefix("bytes ").unwrap().split_once('/').unwrap();
            let (s_str, e_str) = range_part.split_once('-').unwrap();
            let start: usize = s_str.parse().unwrap();
            let end: usize = e_str.parse().unwrap();
            let total: usize = total_str.parse().unwrap();
            assert_eq!(body.len(), end - start + 1);

            let mut st = st_c.lock().unwrap();
            if st.send_429_once {
                st.send_429_once = false;
                let _ = req.respond(
                    Response::from_string("{}")
                        .with_status_code(429)
                        .with_header(hdr("Retry-After", "0.08")),
                );
                return;
            }
            if st.send_partial_308_once {
                st.send_partial_308_once = false;
                let half = body.len() / 2;
                let buf = st.sessions.get_mut(&sid).unwrap();
                buf.truncate(start);
                buf.extend_from_slice(&body[..half]);
                let ack_end = start + half - 1;
                let _ = req.respond(
                    Response::empty(308).with_header(hdr("Range", &format!("bytes=0-{ack_end}"))),
                );
                return;
            }

            let buf = st.sessions.get_mut(&sid).unwrap();
            assert_eq!(
                buf.len(),
                start,
                "client must rewind to acked offset {start}"
            );
            buf.extend_from_slice(&body);
            if buf.len() < total {
                let _ = req.respond(
                    Response::empty(308).with_header(hdr("Range", &format!("bytes=0-{end}"))),
                );
            } else {
                let full = st.sessions.remove(&sid).unwrap();
                let name = st.files.remove(&format!("name:{sid}")).unwrap().0;
                let md5 = hash_bytes(&full).short_hex_8();
                st.files.insert(sid.clone(), (name.clone(), full.clone()));
                let _ = req.respond(
                    Response::from_string(
                        json!({
                            "id": sid,
                            "name": name,
                            "size": total.to_string(),
                            "md5Checksum": md5,
                        })
                        .to_string(),
                    )
                    .with_status_code(200)
                    .with_header(hdr("Content-Type", "application/json")),
                );
            }
            return;
        }

        let _ = req.respond(Response::empty(404));
    });

    let cfg = GDriveConfig {
        endpoint: Some(srv.url.clone()),
        ..Default::default()
    };
    let ep = GDriveEndpoint::with_token(
        EndpointUri::parse("gdrive://my-drive").unwrap(),
        &cfg,
        fast_opts(256 * 1024),
        TokenProvider::bearer("gdrive-spec-tok").unwrap(),
    )
    .unwrap();

    // Verify 2-page nextPageToken pagination + supportsAllDrives=true.
    let ListingResult::Entries { entries, .. } = ep.list(None).unwrap() else {
        panic!("expected entries");
    };
    assert_eq!(entries.len(), 2);

    // Verify 429 Retry-After + 308 partial Range rewind + final 200 md5Checksum verification.
    let big = payload(512 * 1024, 0xFACE_B00C);
    let h = hash_bytes(&big);
    let key = RelPath::parse("partial_rewind.dng").unwrap();
    let t0 = Instant::now();
    let mut sink = ep.open_staged(&key).unwrap();
    sink.write_chunk(&big).unwrap();
    sink.finish().unwrap();
    sink.commit(&key, big.len() as u64, h, CollisionPolicy::Fail)
        .unwrap();
    assert!(t0.elapsed() >= Duration::from_millis(70));

    let stored = state.lock().unwrap();
    assert!(stored.saw_all_drives >= 2);
    let uploaded = stored
        .files
        .values()
        .find(|(n, _)| n == "partial_rewind.dng")
        .unwrap();
    assert_eq!(hash_bytes(&uploaded.1), h);
}

#[test]
fn dropbox_and_onedrive_wire_429_json_202_partial_ranges_and_cursor_pagination() {
    // 1. Dropbox: 429 JSON retry_after + list_folder/continue + upload_session start/append_v2/finish.
    #[derive(Default)]
    struct DbxMock {
        files: BTreeMap<String, Vec<u8>>,
        sessions: HashMap<String, Vec<u8>>,
        fail_429_json_once: bool,
    }
    let dbx_state = Arc::new(Mutex::new(DbxMock {
        fail_429_json_once: true,
        ..Default::default()
    }));
    {
        let mut s = dbx_state.lock().unwrap();
        s.files.insert("/p1.dng".into(), b"p1".to_vec());
        s.files.insert("/p2.dng".into(), b"p2".to_vec());
    }
    let dbx_c = Arc::clone(&dbx_state);
    let dbx_srv = LoopbackServer::start(move |mut req, _| {
        assert_eq!(
            req_hdr(&req, "authorization").as_deref(),
            Some("Bearer dbx-tok")
        );
        let path = req.url().to_owned();
        if path == "/2/files/get_metadata" {
            let body: Value = serde_json::from_slice(&read_body(&mut req)).unwrap();
            let p = body["path"].as_str().unwrap_or("");
            let st = dbx_c.lock().unwrap();
            if let Some(data) = st.files.get(p) {
                let _ = req.respond(
                    Response::from_string(
                        json!({".tag":"file","name":p.trim_start_matches('/'),"path_display":p,"size":data.len(),"rev":"r1"})
                            .to_string(),
                    )
                    .with_status_code(200)
                    .with_header(hdr("Content-Type", "application/json")),
                );
            } else {
                let _ = req.respond(
                    Response::from_string(
                        json!({"error_summary":"path/not_found/.","error":{".tag":"path","path":{".tag":"not_found"}}})
                            .to_string(),
                    )
                    .with_status_code(409)
                    .with_header(hdr("Content-Type", "application/json")),
                );
            }
            return;
        }
        if path == "/2/files/list_folder" {
            let _ = read_body(&mut req);
            let resp = json!({
                "entries": [{".tag": "file", "name": "p1.dng", "path_display": "/p1.dng", "size": 2}],
                "cursor": "cur-1",
                "has_more": true
            });
            let _ = req.respond(
                Response::from_string(resp.to_string())
                    .with_status_code(200)
                    .with_header(hdr("Content-Type", "application/json")),
            );
            return;
        }
        if path == "/2/files/list_folder/continue" {
            let body: Value = serde_json::from_slice(&read_body(&mut req)).unwrap();
            assert_eq!(body["cursor"].as_str(), Some("cur-1"));
            let resp = json!({
                "entries": [{".tag": "file", "name": "p2.dng", "path_display": "/p2.dng", "size": 2}],
                "cursor": "cur-2",
                "has_more": false
            });
            let _ = req.respond(
                Response::from_string(resp.to_string())
                    .with_status_code(200)
                    .with_header(hdr("Content-Type", "application/json")),
            );
            return;
        }
        if path == "/2/files/upload_session/start" {
            let body = read_body(&mut req);
            let mut st = dbx_c.lock().unwrap();
            st.sessions.insert("dbx-s1".into(), body);
            let _ = req.respond(
                Response::from_string(r#"{"session_id":"dbx-s1"}"#)
                    .with_status_code(200)
                    .with_header(hdr("Content-Type", "application/json")),
            );
            return;
        }
        if path == "/2/files/upload_session/append_v2" {
            let arg: Value =
                serde_json::from_str(&req_hdr(&req, "dropbox-api-arg").unwrap()).unwrap();
            let body = read_body(&mut req);
            let mut st = dbx_c.lock().unwrap();
            if st.fail_429_json_once {
                st.fail_429_json_once = false;
                let _ = req.respond(
                    Response::from_string(
                        json!({"error":{".tag":"too_many_requests"},"retry_after": 0.08})
                            .to_string(),
                    )
                    .with_status_code(429)
                    .with_header(hdr("Content-Type", "application/json")),
                );
                return;
            }
            let sid = arg["cursor"]["session_id"].as_str().unwrap();
            let off = arg["cursor"]["offset"].as_u64().unwrap() as usize;
            let buf = st.sessions.get_mut(sid).unwrap();
            assert_eq!(buf.len(), off);
            buf.extend_from_slice(&body);
            let _ = req.respond(Response::empty(200));
            return;
        }
        if path == "/2/files/upload_session/finish" {
            let arg: Value =
                serde_json::from_str(&req_hdr(&req, "dropbox-api-arg").unwrap()).unwrap();
            let body = read_body(&mut req);
            let mut st = dbx_c.lock().unwrap();
            let sid = arg["cursor"]["session_id"].as_str().unwrap();
            let mut buf = st.sessions.remove(sid).unwrap();
            buf.extend_from_slice(&body);
            let p = arg["commit"]["path"].as_str().unwrap().to_owned();
            let len = buf.len();
            st.files.insert(p.clone(), buf);
            let _ = req.respond(
                Response::from_string(
                    json!({"name":"shot.dng","path_display":p,"size":len,"rev":"rev1"}).to_string(),
                )
                .with_status_code(200)
                .with_header(hdr("Content-Type", "application/json")),
            );
            return;
        }
        let _ = req.respond(Response::empty(404));
    });

    let dbx_cfg = DropboxConfig {
        endpoint: Some(dbx_srv.url.clone()),
        content_endpoint: Some(dbx_srv.url.clone()),
        ..Default::default()
    };
    let dbx_ep = DropboxEndpoint::with_token(
        EndpointUri::parse("dropbox://").unwrap(),
        &dbx_cfg,
        fast_opts(64 * 1024),
        TokenProvider::bearer("dbx-tok").unwrap(),
    )
    .unwrap();
    let ListingResult::Entries {
        entries: dbx_entries,
        ..
    } = dbx_ep.list(None).unwrap()
    else {
        panic!("expected entries");
    };
    assert_eq!(dbx_entries.len(), 2);

    let big_dbx = payload(180 * 1024, 0xD0B0_1234);
    let h_dbx = hash_bytes(&big_dbx);
    let key_dbx = RelPath::parse("shot.dng").unwrap();
    let t0 = Instant::now();
    let mut sink = dbx_ep.open_staged(&key_dbx).unwrap();
    sink.write_chunk(&big_dbx).unwrap();
    sink.finish().unwrap();
    sink.commit(&key_dbx, big_dbx.len() as u64, h_dbx, CollisionPolicy::Fail)
        .unwrap();
    assert!(t0.elapsed() >= Duration::from_millis(70));
    assert_eq!(
        hash_bytes(&dbx_state.lock().unwrap().files["/shot.dng"]),
        h_dbx
    );

    // 2. OneDrive / Graph v1.0: @odata.nextLink + 202 partial nextExpectedRanges resume.
    #[derive(Default)]
    struct OdMock {
        items: HashMap<String, Vec<u8>>,
        session: Vec<u8>,
        partial_202_once: bool,
    }
    let od_state = Arc::new(Mutex::new(OdMock {
        partial_202_once: true,
        ..Default::default()
    }));
    let od_c = Arc::clone(&od_state);
    let od_srv = LoopbackServer::start(move |mut req, base_url| {
        let raw_url = req.url().to_owned();
        let method = req.method().clone();
        if method == Method::Get && raw_url.starts_with("/me/drive/root/delta") {
            let _ = req.respond(
                Response::from_string(
                    json!({"value": [], "@odata.deltaLink": format!("{base_url}/me/drive/root/delta?token=dl-1")})
                        .to_string(),
                )
                .with_status_code(200)
                .with_header(hdr("Content-Type", "application/json")),
            );
            return;
        }
        if method == Method::Get && raw_url == "/me/drive/root/children" {
            let _ = req.respond(
                Response::from_string(
                    json!({
                        "value": [{"id":"1","name":"a.dng","size":1,"file":{}}],
                        "@odata.nextLink": format!("{base_url}/me/drive/root/children?page=2")
                    })
                    .to_string(),
                )
                .with_status_code(200)
                .with_header(hdr("Content-Type", "application/json")),
            );
            return;
        }
        if method == Method::Get && raw_url == "/me/drive/root/children?page=2" {
            let _ = req.respond(
                Response::from_string(
                    json!({"value": [{"id":"2","name":"b.dng","size":1,"file":{}}]}).to_string(),
                )
                .with_status_code(200)
                .with_header(hdr("Content-Type", "application/json")),
            );
            return;
        }
        if method == Method::Get && raw_url.contains(":/od_partial.dng") {
            let _ = req.respond(Response::empty(404));
            return;
        }
        if method == Method::Post && raw_url.contains(":/od_partial.dng:/createUploadSession") {
            let _ = read_body(&mut req);
            let _ = req.respond(
                Response::from_string(
                    json!({"uploadUrl": format!("{base_url}/upload/od-s1")}).to_string(),
                )
                .with_status_code(200)
                .with_header(hdr("Content-Type", "application/json")),
            );
            return;
        }
        if method == Method::Put && raw_url == "/upload/od-s1" {
            assert!(
                req_hdr(&req, "authorization").is_none(),
                "pre-authenticated uploadUrl must not leak Authorization"
            );
            let cr = req_hdr(&req, "content-range").unwrap();
            let body = read_body(&mut req);
            let (rp, tot_s) = cr.strip_prefix("bytes ").unwrap().split_once('/').unwrap();
            let (s_s, e_s) = rp.split_once('-').unwrap();
            let start: usize = s_s.parse().unwrap();
            let end: usize = e_s.parse().unwrap();
            let total: usize = tot_s.parse().unwrap();

            let mut st = od_c.lock().unwrap();
            if st.partial_202_once {
                st.partial_202_once = false;
                let half = body.len() / 2;
                st.session.truncate(start);
                st.session.extend_from_slice(&body[..half]);
                let next = start + half;
                let _ = req.respond(
                    Response::from_string(
                        json!({"nextExpectedRanges": [format!("{next}-")]}).to_string(),
                    )
                    .with_status_code(202)
                    .with_header(hdr("Content-Type", "application/json")),
                );
                return;
            }
            assert_eq!(st.session.len(), start);
            st.session.extend_from_slice(&body);
            if end + 1 < total {
                let next = end + 1;
                let _ = req.respond(
                    Response::from_string(
                        json!({"nextExpectedRanges": [format!("{next}-")]}).to_string(),
                    )
                    .with_status_code(202)
                    .with_header(hdr("Content-Type", "application/json")),
                );
            } else {
                let full = std::mem::take(&mut st.session);
                st.items.insert("od_partial.dng".into(), full);
                let _ = req.respond(
                    Response::from_string(
                        json!({"id":"od-1","name":"od_partial.dng","size":total,"file":{}})
                            .to_string(),
                    )
                    .with_status_code(201)
                    .with_header(hdr("Content-Type", "application/json")),
                );
            }
            return;
        }
        let _ = req.respond(Response::empty(404));
    });

    let od_cfg = OneDriveConfig {
        endpoint: Some(od_srv.url.clone()),
        chunk_threshold_bytes: 64 * 1024,
        chunk_size_bytes: 320 * 1024,
        ..Default::default()
    };
    let od_ep = OneDriveEndpoint::with_token(
        EndpointUri::parse("onedrive://me").unwrap(),
        &od_cfg,
        fast_opts(320 * 1024),
        TokenProvider::bearer("od-tok").unwrap(),
    )
    .unwrap();
    let ListingResult::Entries {
        entries: od_entries,
        ..
    } = od_ep.list(None).unwrap()
    else {
        panic!("expected entries");
    };
    assert_eq!(od_entries.len(), 2);

    let big_od = payload(640 * 1024, 0x0D0D_5678);
    let h_od = hash_bytes(&big_od);
    let key_od = RelPath::parse("od_partial.dng").unwrap();
    let mut od_sink = od_ep.open_staged(&key_od).unwrap();
    od_sink.write_chunk(&big_od).unwrap();
    od_sink.finish().unwrap();
    od_sink
        .commit(&key_od, big_od.len() as u64, h_od, CollisionPolicy::Fail)
        .unwrap();
    assert_eq!(
        hash_bytes(&od_state.lock().unwrap().items["od_partial.dng"]),
        h_od
    );
}

#[test]
fn http_truncation_rejection_and_seen_store_crash_resume_idempotency() {
    let body_a = payload(96 * 1024, 0x1111_2222);
    let hash_a = hash_bytes(&body_a);
    let body_a_c = body_a.clone();
    let corrupt_once = Arc::new(AtomicBool::new(true));
    let corrupt_c = Arc::clone(&corrupt_once);

    let srv = LoopbackServer::start(move |req, _| {
        if req.method() == &Method::Head && req.url() == "/card/A.DNG" {
            let _ = req.respond(
                Response::empty(200)
                    .with_header(hdr("Content-Length", &body_a_c.len().to_string()))
                    .with_header(hdr("ETag", "\"etag-a\"")),
            );
            return;
        }
        if req.method() == &Method::Get && req.url() == "/card/A.DNG" {
            if corrupt_c.swap(false, Ordering::AcqRel) {
                // Corrupt one byte inside full-length payload -> blake3 read/dest check or
                // truncated response must fail closed before committing.
                let mut truncated = body_a_c[..body_a_c.len() / 2].to_vec();
                truncated.truncate(1024);
                let _ = req.respond(
                    Response::from_data(truncated)
                        .with_status_code(200)
                        .with_header(hdr("ETag", "\"etag-a\"")),
                );
                return;
            }
            let _ = req.respond(
                Response::from_data(body_a_c.clone())
                    .with_status_code(200)
                    .with_header(hdr("ETag", "\"etag-a\"")),
            );
            return;
        }
        let _ = req.respond(Response::empty(404));
    });

    let dir = TempDir::new().unwrap();
    let d1 = dir.path().join("d1");
    let d2 = dir.path().join("d2");
    std::fs::create_dir_all(&d1).unwrap();
    std::fs::create_dir_all(&d2).unwrap();

    let seen = SeenStore::open(dir.path().join("seen.sqlite")).unwrap();
    let eng = TransportEngine::new(TransportConfig::default(), Some(seen.clone())).unwrap();
    let src: Arc<dyn SourceEndpoint> = Arc::new(
        HttpEndpoint::new(
            EndpointUri::parse(&format!("{}/card/", srv.url)).unwrap(),
            HttpConfig::default(),
        )
        .unwrap(),
    );
    let ep1: Arc<dyn DestEndpoint> = Arc::new(FileEndpoint::from_path(&d1).unwrap());
    let ep2: Arc<dyn DestEndpoint> = Arc::new(FileEndpoint::from_path(&d2).unwrap());
    let tx = Arc::new(PathTransform::compile(PathTransformConfig::default()).unwrap());

    // 1. Truncated HTTP stream fails closed without committing to d1 or d2.
    let entry = EntryMeta {
        key: "A.DNG".into(),
        size_bytes: Some(body_a.len() as u64),
        etag: Some("\"etag-a\"".into()),
        ..EntryMeta::new("A.DNG")
    };
    let rep_fail = eng
        .transfer_multi_source(MultiSourceTransferRequest {
            sources: vec![MultiSourceInput {
                source: Arc::clone(&src),
                entries: Some(vec![entry.clone()]),
            }],
            destinations: vec![Arc::clone(&ep1), Arc::clone(&ep2)],
            transform: Arc::clone(&tx),
            mode: TransferMode::Copy,
            resume: true,
        })
        .unwrap();
    assert_eq!(rep_fail.files_failed, 1);
    assert!(!d1.join("A.DNG").exists());
    assert!(!d2.join("A.DNG").exists());

    // 2. Retry after server heals -> commits cleanly to both d1 and d2 with verified blake3.
    let rep_ok = eng
        .transfer_multi_source(MultiSourceTransferRequest {
            sources: vec![MultiSourceInput {
                source: Arc::clone(&src),
                entries: Some(vec![entry.clone()]),
            }],
            destinations: vec![Arc::clone(&ep1), Arc::clone(&ep2)],
            transform: Arc::clone(&tx),
            mode: TransferMode::Copy,
            resume: true,
        })
        .unwrap();
    assert_eq!(rep_ok.files_failed, 0);
    assert_eq!(rep_ok.files_succeeded, 1);
    assert_eq!(hash_file(&d1.join("A.DNG")).unwrap().0, hash_a);
    assert_eq!(hash_file(&d2.join("A.DNG")).unwrap().0, hash_a);

    // 3. Re-running with resume=true is strictly idempotent (both destinations skipped).
    let rep_idem = eng
        .transfer_multi_source(MultiSourceTransferRequest {
            sources: vec![MultiSourceInput {
                source: src,
                entries: Some(vec![entry]),
            }],
            destinations: vec![ep1, ep2],
            transform: tx,
            mode: TransferMode::Copy,
            resume: true,
        })
        .unwrap();
    assert_eq!(rep_idem.files_failed, 0);
    assert_eq!(
        rep_idem.files[0].destinations[0].status,
        TransferStatus::Skipped
    );
    assert_eq!(
        rep_idem.files[0].destinations[1].status,
        TransferStatus::Skipped
    );
}

#[test]
fn box_wire_marker_pagination_202_and_409_conflict_handling() {
    #[derive(Default)]
    struct BoxMock {
        files: HashMap<String, (String, Vec<u8>)>,
        sessions: HashMap<String, (String, Vec<u8>)>,
        fail_429_once: bool,
    }
    let state = Arc::new(Mutex::new(BoxMock {
        fail_429_once: true,
        ..Default::default()
    }));
    {
        let mut s = state.lock().unwrap();
        s.files
            .insert("b1".into(), ("box1.dng".into(), b"b1".to_vec()));
        s.files
            .insert("b2".into(), ("box2.dng".into(), b"b2".to_vec()));
    }
    let st_c = Arc::clone(&state);
    let srv = LoopbackServer::start(move |mut req, base_url| {
        assert_eq!(
            req_hdr(&req, "authorization").as_deref(),
            Some("Bearer box-spec-tok")
        );
        let raw_url = req.url().to_owned();
        let method = req.method().clone();
        if method == Method::Get && raw_url.starts_with("/2.0/events") {
            let _ = req.respond(
                Response::from_string(r#"{"next_stream_position":1,"entries":[]}"#)
                    .with_status_code(200)
                    .with_header(hdr("Content-Type", "application/json")),
            );
            return;
        }
        if method == Method::Get && raw_url.starts_with("/2.0/folders/0/items") {
            let marker = qget(&raw_url, "marker");
            let resp = match marker.as_deref() {
                None => json!({
                    "entries": [{"type":"file","id":"b1","name":"box1.dng","size":2,"sha1":"00"}],
                    "next_marker": "mk-2"
                }),
                Some("mk-2") => json!({
                    "entries": [{"type":"file","id":"b2","name":"box2.dng","size":2,"sha1":"00"}]
                }),
                _ => json!({"entries":[]}),
            };
            let _ = req.respond(
                Response::from_string(resp.to_string())
                    .with_status_code(200)
                    .with_header(hdr("Content-Type", "application/json")),
            );
            return;
        }
        if method == Method::Post && raw_url == "/2.0/files/upload_sessions" {
            let body: Value = serde_json::from_slice(&read_body(&mut req)).unwrap();
            let name = body["file_name"].as_str().unwrap().to_owned();
            let mut st = st_c.lock().unwrap();
            if st.files.values().any(|(n, _)| n == &name) {
                let _ = req.respond(
                    Response::from_string(
                        r#"{"type":"error","status":409,"code":"item_name_in_use"}"#,
                    )
                    .with_status_code(409)
                    .with_header(hdr("Content-Type", "application/json")),
                );
                return;
            }
            let total = body["file_size"].as_u64().unwrap() as usize;
            st.sessions.insert("bx-s1".into(), (name, vec![0u8; total]));
            let _ = req.respond(
                Response::from_string(
                    json!({
                        "id": "bx-s1",
                        "part_size": 65536,
                        "session_endpoints": {
                            "upload_part": format!("{base_url}/2.0/files/upload_sessions/bx-s1"),
                            "commit": format!("{base_url}/2.0/files/upload_sessions/bx-s1/commit"),
                            "abort": format!("{base_url}/2.0/files/upload_sessions/bx-s1")
                        }
                    })
                    .to_string(),
                )
                .with_status_code(201)
                .with_header(hdr("Content-Type", "application/json")),
            );
            return;
        }
        if method == Method::Put && raw_url == "/2.0/files/upload_sessions/bx-s1" {
            let cr = req_hdr(&req, "content-range").unwrap();
            let body = read_body(&mut req);
            let mut st = st_c.lock().unwrap();
            if st.fail_429_once {
                st.fail_429_once = false;
                let _ = req.respond(Response::empty(429).with_header(hdr("Retry-After", "0.08")));
                return;
            }
            let rp = cr
                .strip_prefix("bytes ")
                .unwrap()
                .split_once('/')
                .unwrap()
                .0;
            let (s_s, _) = rp.split_once('-').unwrap();
            let start: usize = s_s.parse().unwrap();
            let (_, buf) = st.sessions.get_mut("bx-s1").unwrap();
            buf[start..start + body.len()].copy_from_slice(&body);
            let mut hasher = Sha1::new();
            hasher.update(&body);
            let sha1_hex: String = hasher
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let _ = req.respond(
                Response::from_string(
                    json!({"part":{"part_id":format!("p-{start}"),"offset":start,"size":body.len(),"sha1":sha1_hex}})
                        .to_string(),
                )
                .with_status_code(200)
                .with_header(hdr("Content-Type", "application/json")),
            );
            return;
        }
        if method == Method::Post && raw_url == "/2.0/files/upload_sessions/bx-s1/commit" {
            let _body = read_body(&mut req);
            let mut st = st_c.lock().unwrap();
            let (name, buf) = st.sessions.remove("bx-s1").unwrap();
            let total = buf.len();
            let mut hasher = Sha1::new();
            hasher.update(&buf);
            let sha1_hex: String = hasher
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            st.files.insert("b-new".into(), (name.clone(), buf));
            let _ = req.respond(
                Response::from_string(
                    json!({"entries":[{"type":"file","id":"b-new","name":name,"size":total,"sha1":sha1_hex}]})
                        .to_string(),
                )
                .with_status_code(201)
                .with_header(hdr("Content-Type", "application/json")),
            );
            return;
        }
        let _ = req.respond(Response::empty(404));
    });

    let cfg = BoxConfig {
        endpoint: Some(srv.url.clone()),
        upload_endpoint: Some(srv.url.clone()),
        chunk_threshold_bytes: 1024,
        ..Default::default()
    };
    let ep = BoxEndpoint::with_token(
        EndpointUri::parse("box://0").unwrap(),
        &cfg,
        fast_opts(64 * 1024),
        TokenProvider::bearer("box-spec-tok").unwrap(),
    )
    .unwrap();

    // 1. Marker pagination returns both entries.
    let ListingResult::Entries { entries, .. } = ep.list(None).unwrap() else {
        panic!("expected entries");
    };
    assert_eq!(entries.len(), 2);

    // 2. Chunked upload honors 429 Retry-After and commits.
    let big = payload(130 * 1024, 0xB0B0_4242);
    let h = hash_bytes(&big);
    let k = RelPath::parse("box_new.dng").unwrap();
    let t0 = Instant::now();
    let mut sink = ep.open_staged(&k).unwrap();
    sink.write_chunk(&big).unwrap();
    sink.finish().unwrap();
    sink.commit(&k, big.len() as u64, h, CollisionPolicy::Fail)
        .unwrap();
    assert!(t0.elapsed() >= Duration::from_millis(70));
    assert_eq!(hash_bytes(&state.lock().unwrap().files["b-new"].1), h);

    // 3. 409 conflict fails under CollisionPolicy::Fail.
    let dup = RelPath::parse("box1.dng").unwrap();
    let dup_bytes = payload(2048, 7);
    let mut dsink = ep.open_staged(&dup).unwrap();
    dsink.write_chunk(&dup_bytes).unwrap();
    dsink.finish().unwrap();
    let cerr = dsink
        .commit(
            &dup,
            dup_bytes.len() as u64,
            hash_bytes(&dup_bytes),
            CollisionPolicy::Fail,
        )
        .unwrap_err();
    assert!(
        matches!(
            cerr,
            TransferError::Collision(_) | TransferError::Http(409, _)
        ),
        "{cerr:?}"
    );
}

#[test]
fn gdrive_wire_final_chunk_308_full_range_fails_closed_and_partial_range_resumes() {
    #[derive(Default)]
    struct GdFinalMock {
        files: HashMap<String, Vec<u8>>,
        sessions: HashMap<String, Vec<u8>>,
        mode_full_308_once: bool,
        mode_partial_final_308_once: bool,
        next_id: usize,
    }
    let state = Arc::new(Mutex::new(GdFinalMock {
        mode_full_308_once: true,
        mode_partial_final_308_once: false,
        ..Default::default()
    }));
    let st_c = Arc::clone(&state);
    let srv = LoopbackServer::start(move |mut req, base_url| {
        let raw_url = req.url().to_owned();
        let (path, _) = raw_url.split_once('?').unwrap_or((&raw_url, ""));
        let method = req.method().clone();
        if method == Method::Get && path == "/drive/v3/files/root" {
            let _ = req.respond(
                Response::from_string(r#"{"id":"root","name":"My Drive","mimeType":"application/vnd.google-apps.folder"}"#)
                    .with_status_code(200)
                    .with_header(hdr("Content-Type", "application/json")),
            );
            return;
        }
        if method == Method::Get && path == "/drive/v3/files" {
            let _ = req.respond(
                Response::from_string(r#"{"files":[]}"#)
                    .with_status_code(200)
                    .with_header(hdr("Content-Type", "application/json")),
            );
            return;
        }
        if method == Method::Post && path == "/upload/drive/v3/files" {
            let _ = read_body(&mut req);
            let mut st = st_c.lock().unwrap();
            st.next_id += 1;
            let sid = format!("gs-{}", st.next_id);
            st.sessions.insert(sid.clone(), Vec::new());
            let _ = req.respond(
                Response::empty(200)
                    .with_header(hdr("Location", &format!("{base_url}/upload/session/{sid}"))),
            );
            return;
        }
        if method == Method::Delete && path.starts_with("/upload/session/") {
            let sid = path.strip_prefix("/upload/session/").unwrap();
            st_c.lock().unwrap().sessions.remove(sid);
            let _ = req.respond(Response::empty(204));
            return;
        }
        if method == Method::Put && path.starts_with("/upload/session/") {
            let sid = path.strip_prefix("/upload/session/").unwrap().to_owned();
            let cr = req_hdr(&req, "content-range").unwrap();
            let body = read_body(&mut req);
            let (rp, tot_s) = cr.strip_prefix("bytes ").unwrap().split_once('/').unwrap();
            let (s_s, e_s) = rp.split_once('-').unwrap();
            let start: usize = s_s.parse().unwrap();
            let end: usize = e_s.parse().unwrap();
            let total: usize = tot_s.parse().unwrap();

            let mut st = st_c.lock().unwrap();
            if end + 1 == total && st.mode_full_308_once {
                st.mode_full_308_once = false;
                let _ = req.respond(
                    Response::empty(308)
                        .with_header(hdr("Range", &format!("bytes=0-{}", total - 1))),
                );
                return;
            }
            if end + 1 == total && st.mode_partial_final_308_once {
                st.mode_partial_final_308_once = false;
                let half = body.len() / 2;
                let buf = st.sessions.get_mut(&sid).unwrap();
                buf.truncate(start);
                buf.extend_from_slice(&body[..half]);
                let _ = req.respond(
                    Response::empty(308)
                        .with_header(hdr("Range", &format!("bytes=0-{}", start + half - 1))),
                );
                return;
            }

            let buf = st.sessions.get_mut(&sid).unwrap();
            assert_eq!(buf.len(), start);
            buf.extend_from_slice(&body);
            if buf.len() < total {
                let _ = req.respond(
                    Response::empty(308).with_header(hdr("Range", &format!("bytes=0-{end}"))),
                );
            } else {
                let full = st.sessions.remove(&sid).unwrap();
                let md5 = hash_bytes(&full).short_hex_8();
                st.files.insert(sid.clone(), full);
                let _ = req.respond(
                    Response::from_string(
                        json!({"id":sid,"name":"x.dng","size":total.to_string(),"md5Checksum":md5})
                            .to_string(),
                    )
                    .with_status_code(200)
                    .with_header(hdr("Content-Type", "application/json")),
                );
            }
            return;
        }
        let _ = req.respond(Response::empty(404));
    });

    let cfg = GDriveConfig {
        endpoint: Some(srv.url.clone()),
        ..Default::default()
    };
    let ep = GDriveEndpoint::with_token(
        EndpointUri::parse("gdrive://my-drive").unwrap(),
        &cfg,
        fast_opts(256 * 1024),
        TokenProvider::bearer("gd-tok").unwrap(),
    )
    .unwrap();

    // 1. Final chunk returning 308 with full Range=0..(len-1) MUST fail closed (never commit without 200/201).
    let data = payload(384 * 1024, 0x308F_FFFF);
    let h = hash_bytes(&data);
    let k1 = RelPath::parse("bogus_308.dng").unwrap();
    let mut s1 = ep.open_staged(&k1).unwrap();
    s1.write_chunk(&data).unwrap();
    s1.finish().unwrap();
    let err = s1
        .commit(&k1, data.len() as u64, h, CollisionPolicy::Fail)
        .unwrap_err();
    assert!(
        matches!(err, TransferError::Http(308, _)),
        "expected Http(308) on uncommitted final chunk, got {err:?}"
    );
    assert!(state.lock().unwrap().files.is_empty());

    // 2. Final chunk returning 308 with partial Range rewinds, uploads remainder, and commits on 200.
    state.lock().unwrap().mode_partial_final_308_once = true;
    let k2 = RelPath::parse("partial_final_308.dng").unwrap();
    let mut s2 = ep.open_staged(&k2).unwrap();
    s2.write_chunk(&data).unwrap();
    s2.finish().unwrap();
    s2.commit(&k2, data.len() as u64, h, CollisionPolicy::Fail)
        .unwrap();
    let st = state.lock().unwrap();
    assert_eq!(st.files.len(), 1);
    assert_eq!(hash_bytes(st.files.values().next().unwrap()), h);
}
