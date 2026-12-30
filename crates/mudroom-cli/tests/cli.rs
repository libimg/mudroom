use std::fs;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use serde_json::Value;
use tempfile::TempDir;
use tiny_http::{Header, Method, Response, Server, StatusCode};

fn mudroom_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_mudroom"))
}

#[test]
fn cli_plan_copy_status_move_and_watch_json() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let dst1 = dir.path().join("dst1");
    let dst2 = dir.path().join("dst2");
    let db = dir.path().join("mudroom.db");
    fs::create_dir_all(&src).unwrap();

    let data = b"hello mudroom raw bytes";
    fs::write(src.join("SHOT_01.DNG"), data).unwrap();
    fs::write(src.join("skip.tmp"), b"ignore me").unwrap();

    // 1. plan --json
    let out = mudroom_bin()
        .args([
            "plan",
            src.to_str().unwrap(),
            dst1.to_str().unwrap(),
            dst2.to_str().unwrap(),
            "--template",
            "ingest/{stem}.{ext_lower}",
            "--ignore",
            "*.tmp",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let plan: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(plan["items"].as_array().unwrap().len(), 1);
    assert_eq!(plan["skipped"].as_array().unwrap().len(), 1);
    assert!(!dst1.exists(), "plan must not create destinations");

    // 2. copy --json (1 -> 2)
    let out = mudroom_bin()
        .args([
            "copy",
            src.to_str().unwrap(),
            dst1.to_str().unwrap(),
            dst2.to_str().unwrap(),
            "--template",
            "ingest/{stem}.{ext_lower}",
            "--ignore",
            "*.tmp",
            "--db",
            db.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rep["files_succeeded"], 1);
    assert_eq!(rep["files_ignored"], 1);
    assert_eq!(fs::read(dst1.join("ingest/SHOT_01.dng")).unwrap(), data);
    assert_eq!(fs::read(dst2.join("ingest/SHOT_01.dng")).unwrap(), data);

    // 3. status --json with status filter
    let out = mudroom_bin()
        .args([
            "status",
            "--db",
            db.to_str().unwrap(),
            "--status",
            "committed",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let status: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(status["journal_mode"], "wal");
    assert_eq!(status["summary"]["committed"], 2);
    assert_eq!(status["transfers"].as_array().unwrap().len(), 2);

    // 4. move --json (copies to dst3 and removes source)
    let dst3 = dir.path().join("dst3");
    let out = mudroom_bin()
        .args([
            "move",
            src.to_str().unwrap(),
            dst3.to_str().unwrap(),
            "--ignore",
            "*.tmp",
            "--db",
            db.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!src.join("SHOT_01.DNG").exists());
    assert_eq!(fs::read(dst3.join("SHOT_01.DNG")).unwrap(), data);

    // 5. watch --max-events 1 --json
    let drop_dir = dir.path().join("drop");
    let watch_dst = dir.path().join("watch_dst");
    fs::create_dir_all(&drop_dir).unwrap();
    fs::write(drop_dir.join("new.jpg"), b"fresh-frame").unwrap();
    let out = mudroom_bin()
        .args([
            "watch",
            drop_dir.to_str().unwrap(),
            watch_dst.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
            "--quiescence-ms",
            "60",
            "--max-events",
            "1",
            "--timeout-ms",
            "5000",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read(watch_dst.join("new.jpg")).unwrap(), b"fresh-frame");
}

#[test]
fn cli_preview_remote_reads_only_probe_range() {
    let payload: Vec<u8> = (0..100_000usize).map(|i| (i % 251) as u8).collect();
    let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let addr = server.server_addr().to_ip().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let srv_w = Arc::clone(&server);
    let stop_w = Arc::clone(&stop);
    let data = payload.clone();

    let handle = thread::spawn(move || {
        while !stop_w.load(Ordering::Acquire) {
            let req = match srv_w.recv_timeout(Duration::from_millis(25)) {
                Ok(Some(r)) => r,
                Ok(None) => continue,
                Err(_) => break,
            };
            match req.method() {
                Method::Head => {
                    let resp = Response::empty(StatusCode(200))
                        .with_header(Header::from_bytes("Accept-Ranges", "bytes").unwrap())
                        .with_header(Header::from_bytes("ETag", "\"v1\"").unwrap())
                        .with_header(
                            Header::from_bytes("Content-Length", data.len().to_string()).unwrap(),
                        )
                        .with_chunked_threshold(usize::MAX);
                    let _ = req.respond(resp);
                }
                Method::Get => {
                    let rh = req
                        .headers()
                        .iter()
                        .find(|h| h.field.equiv("Range"))
                        .map(|h| h.value.as_str().to_owned())
                        .unwrap();
                    let (s, e) = rh.strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                    let start: usize = s.parse().unwrap();
                    let end: usize = e.parse().unwrap();
                    let cr = format!("bytes {start}-{end}/{}", data.len());
                    let resp = Response::from_data(data[start..=end].to_vec())
                        .with_status_code(StatusCode(206))
                        .with_header(Header::from_bytes("Content-Range", cr).unwrap())
                        .with_header(Header::from_bytes("ETag", "\"v1\"").unwrap());
                    let _ = req.respond(resp);
                }
                _ => {
                    let _ = req.respond(Response::empty(StatusCode(405)));
                }
            }
        }
    });

    let url = format!("http://{addr}/photos/frame.bin");
    let out = mudroom_bin()
        .args(["preview-remote", &url, "--probe-bytes", "4096", "--json"])
        .output()
        .unwrap();

    stop.store(true, Ordering::Release);
    server.unblock();
    handle.join().unwrap();

    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["size_bytes"], 100_000);
    assert_eq!(v["probe_bytes_read"], 4096);
    assert_eq!(v["range_requests"], 1);
    assert_eq!(v["seekable"], true);
    let expected_prefix = blake3::hash(&payload[..4096]).to_hex();
    assert_eq!(v["header_blake3_8"], &expected_prefix[..8]);
}

#[test]
fn cli_bearer_token_origin_isolation_sequential_and_readonly_db() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let dst = dir.path().join("dst");
    let missing_db = dir.path().join("does_not_exist.db");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.bin"), b"abc").unwrap();

    // 1. status --db and plan --db must not create a missing SQLite file.
    let st = mudroom_bin()
        .args(["status", "--db"])
        .arg(&missing_db)
        .output()
        .unwrap();
    assert!(!st.status.success());
    assert!(!missing_db.exists());

    let pl = mudroom_bin()
        .args(["plan", "--json"])
        .arg(&src)
        .arg(&dst)
        .arg("--db")
        .arg(&missing_db)
        .output()
        .unwrap();
    assert!(
        pl.status.success(),
        "{}",
        String::from_utf8_lossy(&pl.stderr)
    );
    assert!(!missing_db.exists());

    // 2. `--sequential` before positional args must not swallow `<src>`.
    let cp = mudroom_bin()
        .args(["copy", "--sequential"])
        .arg(&src)
        .arg(&dst)
        .output()
        .unwrap();
    assert!(
        cp.status.success(),
        "{}",
        String::from_utf8_lossy(&cp.stderr)
    );
    assert_eq!(fs::read(dst.join("a.bin")).unwrap(), b"abc");

    // 3. Reject `--bearer-token-env` across distinct HTTP origins (even scheme-only diff).
    let cross = mudroom_bin()
        .env("MUDROOM_TEST_TOK", "secret-token")
        .args([
            "copy",
            "http://example.invalid/a",
            "https://example.invalid/b",
            "--bearer-token-env",
            "MUDROOM_TEST_TOK",
        ])
        .output()
        .unwrap();
    assert!(!cross.status.success());
    assert!(
        String::from_utf8_lossy(&cross.stderr).contains("distinct HTTP origins"),
        "{}",
        String::from_utf8_lossy(&cross.stderr)
    );

    // 4. Reject `--dest-bearer-token-env` across distinct HTTP destination origins.
    let multi_dest = mudroom_bin()
        .env("MUDROOM_TEST_TOK", "secret-token")
        .args([
            "copy",
            src.to_str().unwrap(),
            "https://a.invalid/",
            "https://b.invalid/",
            "--dest-bearer-token-env",
            "MUDROOM_TEST_TOK",
        ])
        .output()
        .unwrap();
    assert!(!multi_dest.status.success());
    assert!(
        String::from_utf8_lossy(&multi_dest.stderr).contains("distinct HTTP destination origins"),
        "{}",
        String::from_utf8_lossy(&multi_dest.stderr)
    );

    // 5. `--dest-bearer-token-env` sends Authorization ONLY to dest, never to source.
    let src_srv = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let dst_srv = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let src_url = format!("http://{}", src_srv.server_addr().to_ip().unwrap());
    let dst_url = format!("http://{}", dst_srv.server_addr().to_ip().unwrap());
    let stop = Arc::new(AtomicBool::new(false));
    let src_saw_auth = Arc::new(AtomicBool::new(false));
    let dst_saw_auth = Arc::new(AtomicBool::new(false));

    let src_h = {
        let srv = Arc::clone(&src_srv);
        let stop = Arc::clone(&stop);
        let saw = Arc::clone(&src_saw_auth);
        thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let Ok(Some(req)) = srv.recv_timeout(Duration::from_millis(25)) else {
                    continue;
                };
                if req.headers().iter().any(|h| h.field.equiv("Authorization")) {
                    saw.store(true, Ordering::Release);
                }
                if req.url() == "/" {
                    let body = r#"{"entries":[{"key":"f.bin","size_bytes":3}]}"#;
                    let _ = req.respond(Response::from_string(body).with_header(
                        Header::from_bytes("Content-Type", "application/json").unwrap(),
                    ));
                } else {
                    let _ = req.respond(Response::from_data(b"xyz".to_vec()));
                }
            }
        })
    };
    let dst_h = {
        let srv = Arc::clone(&dst_srv);
        let stop = Arc::clone(&stop);
        let saw = Arc::clone(&dst_saw_auth);
        thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let Ok(Some(req)) = srv.recv_timeout(Duration::from_millis(25)) else {
                    continue;
                };
                if req.headers().iter().any(|h| {
                    h.field.equiv("Authorization") && h.value.as_str() == "Bearer secret-token"
                }) {
                    saw.store(true, Ordering::Release);
                }
                match *req.method() {
                    Method::Head => {
                        let _ = req.respond(Response::empty(StatusCode(404)));
                    }
                    Method::Put => {
                        let _ = req.respond(Response::empty(StatusCode(201)));
                    }
                    _ => {
                        let _ = req.respond(Response::empty(StatusCode(405)));
                    }
                }
            }
        })
    };

    let out = mudroom_bin()
        .env("MUDROOM_TEST_TOK", "secret-token")
        .args([
            "copy",
            &src_url,
            &dst_url,
            "--dest-bearer-token-env",
            "MUDROOM_TEST_TOK",
        ])
        .output()
        .unwrap();

    stop.store(true, Ordering::Release);
    src_srv.unblock();
    dst_srv.unblock();
    src_h.join().unwrap();
    dst_h.join().unwrap();

    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !src_saw_auth.load(Ordering::Acquire),
        "token leaked to source!"
    );
    assert!(
        dst_saw_auth.load(Ordering::Acquire),
        "token missing on dest!"
    );
}

#[test]
fn cli_bench_quick_json_smoke() {
    let dir = TempDir::new().unwrap();
    let out = mudroom_bin()
        .args([
            "bench",
            "--quick",
            "--iterations",
            "1",
            "--threads",
            "2",
            "--json",
            "--work-dir",
        ])
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["threads"], 2);
    assert_eq!(v["quick"], true);
    let names: Vec<&str> = v["cases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec![
            "small_1to1",
            "large_1to1",
            "large_1to2",
            "preset_quiet",
            "preset_balanced",
            "preset_ludicrous",
            "throttle",
            "http_1to1",
            "http_striped",
        ]
    );
    let cases = v["cases"].as_array().unwrap();
    for c in cases {
        assert!(c["mb_per_s"].as_f64().unwrap() > 0.0);
        assert!(c["files_per_s"].as_f64().unwrap() > 0.0);
        assert!(c["slab_reuses"].is_u64());
        assert!(c["fast_copy_hits"].is_u64());
        assert!(c["peak_in_use_bytes"].is_u64());
        assert!(c["rate_waits"].is_u64());
    }
    let find = |n: &str| cases.iter().find(|c| c["name"] == n).unwrap();
    assert_eq!(find("small_1to1")["fast_copy_hits"], 64);
    assert!(find("small_1to1")["slab_reuses"].as_u64().unwrap() > 0);
    assert_eq!(find("throttle")["target_mbps"], 50);
    assert!(find("throttle")["throttle_err_pct"].is_f64());
    assert_eq!(find("http_striped")["striped_reads"], 1);
    assert_eq!(
        fs::read_dir(dir.path()).unwrap().count(),
        0,
        "bench tempdir must be cleaned up"
    );

    let zero = mudroom_bin()
        .args(["bench", "--quick", "--iterations", "0"])
        .output()
        .unwrap();
    assert!(!zero.status.success());
}

#[test]
fn cli_wave3_tuning_flags_across_subcommands() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let dst1 = dir.path().join("dst1");
    let dst2 = dir.path().join("dst2");
    let dst3 = dir.path().join("dst3");
    let dst4 = dir.path().join("dst4");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.bin"), vec![0x5au8; 8192]).unwrap();

    let cp = mudroom_bin()
        .args(["copy", "--json"])
        .args([&src, &dst1])
        .args([
            "--preset",
            "quiet",
            "--max-ram",
            "256M",
            "--chunk-size",
            "4MiB",
            "--max-mbps",
            "50MB/s",
            "--max-iops",
            "500",
            "--fast-copy",
            "auto",
            "--stripe-threshold",
            "8MiB",
        ])
        .output()
        .unwrap();
    assert!(
        cp.status.success(),
        "{}",
        String::from_utf8_lossy(&cp.stderr)
    );
    let v: Value = serde_json::from_slice(&cp.stdout).unwrap();
    assert_eq!(v["files_succeeded"], 1);
    assert_eq!(v["stats"]["streamed_reads"], 1);
    assert_eq!(v["stats"]["kernel_copies"], 0);

    // --fast-copy always fails explicitly on 1->2 fanout.
    let bad_fc = mudroom_bin()
        .args(["copy", "--fast-copy", "always"])
        .args([&src, &dst2, &dst3])
        .output()
        .unwrap();
    assert!(!bad_fc.status.success());

    // watch accepts all tuning flags.
    let wt = mudroom_bin()
        .args(["watch", "--json"])
        .args([&src, &dst4])
        .args([
            "--preset",
            "balanced",
            "--max-ram",
            "16MiB",
            "--max-mbps",
            "100",
            "--max-iops",
            "1000",
            "--fast-copy",
            "never",
            "--stripe-threshold",
            "4MiB",
            "--quiescence-ms",
            "20",
            "--max-events",
            "1",
            "--timeout-ms",
            "3000",
        ])
        .output()
        .unwrap();
    assert!(
        wt.status.success(),
        "{}",
        String::from_utf8_lossy(&wt.stderr)
    );
    assert!(dst4.join("a.bin").exists());

    // move with --fast-copy always on 1->1 same-FS uses kernel copy.
    let mv = mudroom_bin()
        .args(["move", "--json"])
        .args([&src, &dst2])
        .args([
            "--preset",
            "ludicrous",
            "--max-ram",
            "16M",
            "--fast-copy",
            "always",
            "--stripe-threshold",
            "4MiB",
        ])
        .output()
        .unwrap();
    assert!(
        mv.status.success(),
        "{}",
        String::from_utf8_lossy(&mv.stderr)
    );
    let mv_v: Value = serde_json::from_slice(&mv.stdout).unwrap();
    assert_eq!(mv_v["stats"]["kernel_copies"], 1);
    assert!(!src.join("a.bin").exists());
    assert!(dst2.join("a.bin").exists());

    // bench accepts tuning flags & rejects malformed human values.
    for args in [
        vec!["bench", "--max-ram", "bogus"],
        vec!["bench", "--max-mbps", "500KB/s"],
        vec!["bench", "--fast-copy", "maybe"],
        vec!["bench", "--preset", "warp"],
        vec!["bench", "--stripe-threshold", "0"],
        vec!["bench", "--max-iops", "0"],
    ] {
        let out = mudroom_bin().args(&args).output().unwrap();
        assert!(!out.status.success(), "should fail: {args:?}");
    }
}

#[test]
fn cli_nas_flags_and_credential_guards() {
    let dir = TempDir::new().unwrap();
    let dst = dir.path().join("dst");
    let dst_s = dst.to_str().unwrap();

    // Help exposes SFTP/SMB flags on copy and preview-remote.
    for sub in ["copy", "preview-remote"] {
        let out = mudroom_bin().args([sub, "--help"]).output().unwrap();
        assert!(out.status.success());
        let text = String::from_utf8_lossy(&out.stdout);
        for flag in [
            "--sftp-password-env",
            "--sftp-key",
            "--sftp-known-hosts",
            "--sftp-insecure-skip-host-key",
            "--smb-password-env",
            "--smb-domain",
        ] {
            assert!(text.contains(flag), "{sub} --help missing {flag}");
        }
    }

    // Embedded passwords rejected without echoing secret.
    for uri in [
        "sftp://alice:topsecret@nas.invalid/photos",
        "smb://DOM;alice:topsecret@nas.invalid/share/photos",
    ] {
        let out = mudroom_bin().args(["plan", uri, dst_s]).output().unwrap();
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("password") && !err.contains("topsecret"),
            "{err}"
        );
    }

    // Raw-secret-like env var names rejected without echoing value.
    for (flag, uri) in [
        ("--sftp-password-env", "sftp://alice@nas.invalid/photos"),
        ("--smb-password-env", "smb://alice@nas.invalid/share"),
    ] {
        let out = mudroom_bin()
            .args(["plan", uri, dst_s, flag, "p@ss!word"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!err.contains("p@ss!word"), "{err}");
    }

    // Cross-origin shared and dest password-env guards.
    for args in [
        vec![
            "copy",
            "sftp://a.invalid/x",
            "sftp://b.invalid/y",
            "--sftp-password-env",
            "MUDROOM_TEST_PW",
        ],
        vec![
            "copy",
            dst_s,
            "sftp://a.invalid/x",
            "sftp://a.invalid:2222/y",
            "--dest-sftp-password-env",
            "MUDROOM_TEST_PW",
        ],
        vec![
            "copy",
            "smb://a.invalid/s1",
            "smb://b.invalid/s2",
            "--smb-password-env",
            "MUDROOM_TEST_PW",
        ],
        vec![
            "copy",
            dst_s,
            "smb://a.invalid/s1",
            "smb://b.invalid/s2",
            "--dest-smb-password-env",
            "MUDROOM_TEST_PW",
        ],
    ] {
        let out = mudroom_bin()
            .env("MUDROOM_TEST_PW", "pw")
            .args(&args)
            .output()
            .unwrap();
        assert!(!out.status.success(), "should reject {args:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("distinct"),
            "unexpected error for {args:?}: {err}"
        );
    }

    // Missing/unset password env fails closed before connecting.
    let out = mudroom_bin()
        .args(["plan", "smb://alice@nas.invalid/share", dst_s])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--smb-password-env"));

    let out = mudroom_bin()
        .env_remove("MUDROOM_UNSET_NAS_PW")
        .args([
            "plan",
            "sftp://alice@nas.invalid/photos",
            dst_s,
            "--sftp-password-env",
            "MUDROOM_UNSET_NAS_PW",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("is not set"));
}
