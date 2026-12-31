use std::collections::BTreeMap;
use std::fs;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use mudroom_core::{CollisionPolicy, RelPath};
use mudroom_io::{EnqueueWalUpload, hash_bytes, hash_file};
use serde_json::Value;
use tempfile::TempDir;
use tiny_http::{Header, Method, Request, Response, Server};

fn mud_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_mud"))
}

fn run_mud(args: &[&str], envs: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = mud_bin();
    cmd.args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("spawn mud binary")
}

fn hdr(k: &str, v: &str) -> Header {
    Header::from_bytes(k.as_bytes(), v.as_bytes()).unwrap()
}

struct LoopbackS3 {
    url: String,
    stop: Arc<AtomicBool>,
    srv: Arc<Server>,
    join: Option<JoinHandle<()>>,
    objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
}

impl LoopbackS3 {
    fn start() -> Self {
        let srv = Arc::new(Server::http("127.0.0.1:0").expect("bind 127.0.0.1:0"));
        let port = srv.server_addr().to_ip().unwrap().port();
        let url = format!("http://127.0.0.1:{port}");
        let stop = Arc::new(AtomicBool::new(false));
        let objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>> = Arc::new(Mutex::new(BTreeMap::new()));
        let fail_503_once = Arc::new(AtomicBool::new(true));

        let srv_c = Arc::clone(&srv);
        let stop_c = Arc::clone(&stop);
        let obj_c = Arc::clone(&objects);
        let f503 = Arc::clone(&fail_503_once);
        let join = thread::spawn(move || {
            while !stop_c.load(Ordering::Acquire) {
                let req: Request = match srv_c.recv_timeout(Duration::from_millis(25)) {
                    Ok(Some(r)) => r,
                    Ok(None) => continue,
                    Err(_) => break,
                };
                let raw_url = req.url().to_owned();
                let (path, qs) = raw_url.split_once('?').unwrap_or((&raw_url, ""));
                let method = req.method().clone();
                if method == Method::Get && path == "/bkt" && qs.contains("list-type=2") {
                    let st = obj_c.lock().unwrap();
                    let mut xml = String::from(
                        r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult><Name>bkt</Name><IsTruncated>false</IsTruncated>"#,
                    );
                    for (k, v) in st.iter() {
                        xml.push_str(&format!(
                            "<Contents><Key>{k}</Key><Size>{}</Size><ETag>\"e-{k}\"</ETag></Contents>",
                            v.len()
                        ));
                    }
                    xml.push_str("</ListBucketResult>");
                    let _ = req.respond(Response::from_string(xml).with_status_code(200));
                    continue;
                }
                let key = path.strip_prefix("/bkt/").unwrap_or("").to_owned();
                if method == Method::Head {
                    let st = obj_c.lock().unwrap();
                    if let Some(v) = st.get(&key) {
                        let _ = req.respond(
                            Response::empty(200)
                                .with_header(hdr("Content-Length", &v.len().to_string()))
                                .with_header(hdr("ETag", &format!("\"e-{key}\""))),
                        );
                    } else {
                        let _ = req.respond(Response::empty(404));
                    }
                    continue;
                }
                if method == Method::Get {
                    let st = obj_c.lock().unwrap();
                    if let Some(v) = st.get(&key) {
                        let _ = req.respond(
                            Response::from_data(v.clone())
                                .with_status_code(200)
                                .with_header(hdr("ETag", &format!("\"e-{key}\""))),
                        );
                    } else {
                        let _ = req.respond(Response::empty(404));
                    }
                    continue;
                }
                if method == Method::Put {
                    let mut r = req;
                    let mut body = Vec::new();
                    std::io::Read::read_to_end(&mut r.as_reader(), &mut body).unwrap();
                    if f503.swap(false, Ordering::AcqRel) {
                        let _ =
                            r.respond(Response::empty(503).with_header(hdr("Retry-After", "0.05")));
                        continue;
                    }
                    obj_c.lock().unwrap().insert(key.clone(), body);
                    let _ = r.respond(
                        Response::empty(200).with_header(hdr("ETag", &format!("\"e-{key}\""))),
                    );
                    continue;
                }
                let _ = req.respond(Response::empty(400));
            }
        });
        Self {
            url,
            stop,
            srv,
            join: Some(join),
            objects,
        }
    }
}

impl Drop for LoopbackS3 {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.srv.unblock();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

#[test]
fn mud_binary_e2e_dest_availability_library_sync_and_wal_flush() {
    let dir = TempDir::new().unwrap();
    let lib_path = dir.path().join("lib.sqlite");
    let cache_dir = dir.path().join("cache");
    let src = dir.path().join("card");
    let d1 = dir.path().join("nvme");
    let d2 = dir.path().join("nas_unmounted");
    let wal_dest = dir.path().join("wal_unmounted");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&d1).unwrap();

    let raw = b"MUD-CLI-BIN-E2E-PAYLOAD-001";
    let raw_h = hash_bytes(raw);
    fs::write(src.join("FRAME_01.DNG"), raw).unwrap();

    let wal_src = dir.path().join("edit.xmp");
    let wal_bytes = b"<xmp>cli-e2e</xmp>";
    let wal_h = hash_bytes(wal_bytes);
    fs::write(&wal_src, wal_bytes).unwrap();

    let lib_s = lib_path.to_str().unwrap();
    let cache_s = cache_dir.to_str().unwrap();

    for args in [
        vec![
            "io",
            "locations",
            "add",
            "Card",
            src.to_str().unwrap(),
            "--id",
            "loc-card",
            "--library",
            lib_s,
        ],
        vec![
            "io",
            "locations",
            "add",
            "NVMe",
            d1.to_str().unwrap(),
            "--id",
            "loc-nvme",
            "--library",
            lib_s,
        ],
        vec![
            "io",
            "locations",
            "add",
            "NAS",
            d2.to_str().unwrap(),
            "--id",
            "loc-nas",
            "--library",
            lib_s,
        ],
        vec![
            "io",
            "watcher",
            "add",
            "AutoSync",
            "--id",
            "w-e2e",
            "--from",
            "loc-card",
            "--to",
            "loc-nvme",
            "--to",
            "loc-nas",
            "--filter",
            "immediate",
            "--mode",
            "move",
            "--library",
            lib_s,
        ],
    ] {
        let out = run_mud(&args, &[]);
        assert!(
            out.status.success(),
            "args={args:?} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Enqueue offline WAL upload into the Library WAL queue.
    {
        let lib = mudroom_catalog::LibraryStore::open(&lib_path).unwrap();
        let wal = lib.wal_upload_queue().unwrap();
        wal.enqueue(EnqueueWalUpload {
            id: Some("wal-bin-1".into()),
            source_path: wal_src,
            asset_id: Some(wal_h),
            dest_uri: mudroom_core::EndpointUri::parse(&format!("file://{}", wal_dest.display()))
                .unwrap(),
            dest_key: RelPath::parse("sidecar/edit.xmp").unwrap(),
            collision: CollisionPolicy::Overwrite,
            expected_bytes: Some(wal_bytes.len() as u64),
            expected_blake3: Some(wal_h),
        })
        .unwrap();
    }

    // 1. Run watcher while d2 is offline: d1 syncs, d2 is NOT created as stub, Move keeps source.
    let out1 = run_mud(
        &[
            "io",
            "watcher",
            "run-once",
            "w-e2e",
            "--library",
            lib_s,
            "--json",
        ],
        &[],
    );
    assert!(
        out1.status.success(),
        "{}",
        String::from_utf8_lossy(&out1.stderr)
    );
    assert_eq!(hash_file(&d1.join("FRAME_01.DNG")).unwrap().0, raw_h);
    assert!(!d2.exists());
    assert!(src.join("FRAME_01.DNG").exists());

    // 2. WAL flush fails cleanly while wal_dest is unmounted without creating stub dir.
    let out_wal_fail = run_mud(
        &[
            "io",
            "cache",
            "flush",
            "--library",
            lib_s,
            "--cache-dir",
            cache_s,
        ],
        &[],
    );
    assert!(!out_wal_fail.status.success());
    assert!(!wal_dest.exists());

    // 3. Mount d2 and wal_dest -> catch-up sync replicates d2, completes Move, flushes WAL, and reconciles Library.
    fs::create_dir_all(&d2).unwrap();
    fs::create_dir_all(&wal_dest).unwrap();

    let out2 = run_mud(
        &[
            "io",
            "watcher",
            "run-once",
            "w-e2e",
            "--library",
            lib_s,
            "--json",
        ],
        &[],
    );
    assert!(
        out2.status.success(),
        "{}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert_eq!(hash_file(&d2.join("FRAME_01.DNG")).unwrap().0, raw_h);
    assert!(!src.join("FRAME_01.DNG").exists());

    let out_wal_ok = run_mud(
        &[
            "io",
            "cache",
            "flush",
            "--library",
            lib_s,
            "--cache-dir",
            cache_s,
            "--json",
        ],
        &[],
    );
    assert!(
        out_wal_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&out_wal_ok.stderr)
    );
    assert_eq!(
        hash_file(&wal_dest.join("sidecar/edit.xmp")).unwrap().0,
        wal_h
    );

    let out_lib = run_mud(&["library", "status", "--library", lib_s, "--json"], &[]);
    assert!(
        out_lib.status.success(),
        "{}",
        String::from_utf8_lossy(&out_lib.stderr)
    );
    let v: Value = serde_json::from_slice(&out_lib.stdout).unwrap();
    let assets_count = v["assets"]
        .as_u64()
        .or_else(|| v["catalog"]["assets"].as_u64())
        .or_else(|| v["asset_count"].as_u64())
        .unwrap_or_else(|| panic!("unexpected library status JSON: {v}"));
    assert_eq!(assets_count, 1);
}

#[test]
fn mud_binary_e2e_mock_s3_503_retry_and_roundtrip_verify() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let dst = dir.path().join("verify_dst");
    let cfg = dir.path().join("mudroom.toml");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&dst).unwrap();

    let data = b"MOCK-S3-CLI-ROUNDTRIP-BYTES";
    let h = hash_bytes(data);
    fs::write(src.join("SHOT.DNG"), data).unwrap();

    let s3 = LoopbackS3::start();
    fs::write(
        &cfg,
        format!(
            "[cloud.s3]\nendpoint = \"{}\"\nregion = \"us-west-2\"\n",
            s3.url
        ),
    )
    .unwrap();

    let cfg_s = cfg.to_str().unwrap();
    let envs = [
        ("AWS_ACCESS_KEY_ID", "AKIA_CLI"),
        ("AWS_SECRET_ACCESS_KEY", "SECRET_CLI"),
    ];

    // Copy local -> mock S3 (hits 503 Retry-After and retries cleanly).
    let up = run_mud(
        &[
            "io",
            "copy",
            src.to_str().unwrap(),
            "s3://bkt",
            "--config",
            cfg_s,
            "--json",
        ],
        &envs,
    );
    assert!(
        up.status.success(),
        "upload stderr={}",
        String::from_utf8_lossy(&up.stderr)
    );
    assert_eq!(hash_bytes(&s3.objects.lock().unwrap()["SHOT.DNG"]), h);

    // Copy mock S3 -> local verify_dst and assert exact blake3 match.
    let dn = run_mud(
        &[
            "io",
            "copy",
            "s3://bkt",
            dst.to_str().unwrap(),
            "--config",
            cfg_s,
            "--json",
        ],
        &envs,
    );
    assert!(
        dn.status.success(),
        "download stderr={}",
        String::from_utf8_lossy(&dn.stderr)
    );
    assert_eq!(hash_file(&dst.join("SHOT.DNG")).unwrap().0, h);
}
