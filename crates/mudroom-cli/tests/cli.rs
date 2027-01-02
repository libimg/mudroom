use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use serde_json::Value;
use tempfile::TempDir;
use tiny_http::{Header, Method, Response, Server, StatusCode};

fn mudroom_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_mud"))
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

    // 1. io plan --json
    let out = mudroom_bin()
        .args([
            "io",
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

    // 2. io copy --json (1 -> 2)
    let out = mudroom_bin()
        .args([
            "io",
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

    // 3. io status --json with status filter
    let out = mudroom_bin()
        .args([
            "io",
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

    // 4. io move --json (copies to dst3 and removes source)
    let dst3 = dir.path().join("dst3");
    let out = mudroom_bin()
        .args([
            "io",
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

    // 5. io watch --max-events 1 --json
    let drop_dir = dir.path().join("drop");
    let watch_dst = dir.path().join("watch_dst");
    fs::create_dir_all(&drop_dir).unwrap();
    fs::write(drop_dir.join("new.jpg"), b"fresh-frame").unwrap();
    let out = mudroom_bin()
        .args([
            "io",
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
        .args([
            "io",
            "preview-remote",
            &url,
            "--probe-bytes",
            "4096",
            "--json",
        ])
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

    // 1. io status --db and io plan --db must not create a missing SQLite file.
    let st = mudroom_bin()
        .args(["io", "status", "--db"])
        .arg(&missing_db)
        .output()
        .unwrap();
    assert!(!st.status.success());
    assert!(!missing_db.exists());

    let pl = mudroom_bin()
        .args(["io", "plan", "--json"])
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
        .args(["io", "copy", "--sequential"])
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
            "io",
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
            "io",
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
            "io",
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
            "io",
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
        .args(["io", "bench", "--quick", "--iterations", "0"])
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
        .args(["io", "copy", "--json"])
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
        .args(["io", "copy", "--fast-copy", "always"])
        .args([&src, &dst2, &dst3])
        .output()
        .unwrap();
    assert!(!bad_fc.status.success());

    // watch accepts all tuning flags.
    let wt = mudroom_bin()
        .args(["io", "watch", "--json"])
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
        .args(["io", "move", "--json"])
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
        vec!["io", "bench", "--max-ram", "bogus"],
        vec!["io", "bench", "--max-mbps", "500KB/s"],
        vec!["io", "bench", "--fast-copy", "maybe"],
        vec!["io", "bench", "--preset", "warp"],
        vec!["io", "bench", "--stripe-threshold", "0"],
        vec!["io", "bench", "--max-iops", "0"],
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

    // Help exposes SFTP/SMB flags on io copy and io preview-remote.
    for sub in ["copy", "preview-remote"] {
        let out = mudroom_bin().args(["io", sub, "--help"]).output().unwrap();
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
            assert!(text.contains(flag), "io {sub} --help missing {flag}");
        }
    }

    // Embedded passwords rejected without echoing secret.
    for uri in [
        "sftp://alice:topsecret@nas.invalid/photos",
        "smb://DOM;alice:topsecret@nas.invalid/share/photos",
    ] {
        let out = mudroom_bin()
            .args(["io", "plan", uri, dst_s])
            .output()
            .unwrap();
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
            .args(["io", "plan", uri, dst_s, flag, "p@ss!word"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!err.contains("p@ss!word"), "{err}");
    }

    // Cross-origin shared and dest password-env guards.
    for args in [
        vec![
            "io",
            "copy",
            "sftp://a.invalid/x",
            "sftp://b.invalid/y",
            "--sftp-password-env",
            "MUDROOM_TEST_PW",
        ],
        vec![
            "io",
            "copy",
            dst_s,
            "sftp://a.invalid/x",
            "sftp://a.invalid:2222/y",
            "--dest-sftp-password-env",
            "MUDROOM_TEST_PW",
        ],
        vec![
            "io",
            "copy",
            "smb://a.invalid/s1",
            "smb://b.invalid/s2",
            "--smb-password-env",
            "MUDROOM_TEST_PW",
        ],
        vec![
            "io",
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
        .args(["io", "plan", "smb://alice@nas.invalid/share", dst_s])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--smb-password-env"));

    let out = mudroom_bin()
        .env_remove("MUDROOM_UNSET_NAS_PW")
        .args([
            "io",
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

#[test]
fn cli_preset_preserves_toml_limits_and_cloud_flags_e2e() {
    let dir = TempDir::new().unwrap();
    let (src, dst1, dst2) = (
        dir.path().join("src"),
        dir.path().join("d1"),
        dir.path().join("d2"),
    );
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.bin"), b"hello-cloud-world").unwrap();

    // P2.3: TOML max_mbps / max_iops stay active when CLI --preset is passed.
    let cfg = dir.path().join("mudroom.toml");
    fs::write(
        &cfg,
        "[transport]\nheader_probe_bytes = \"64KiB\"\nmax_mbps = 20\nmax_iops = 500\n",
    )
    .unwrap();
    let cp = mudroom_bin()
        .args(["io", "copy", "--json", "--config"])
        .arg(&cfg)
        .args(["--preset", "quiet"])
        .args([&src, &dst1])
        .output()
        .unwrap();
    assert!(
        cp.status.success(),
        "{}",
        String::from_utf8_lossy(&cp.stderr)
    );
    let v: Value = serde_json::from_slice(&cp.stdout).unwrap();
    assert_eq!(
        v["stats"]["streamed_reads"], 1,
        "preserved throttle disables fast-copy"
    );
    assert_eq!(v["stats"]["kernel_copies"], 0);

    let bad_fc = mudroom_bin()
        .args(["io", "copy", "--config"])
        .arg(&cfg)
        .args(["--preset", "quiet", "--fast-copy", "always"])
        .args([&src, &dst2])
        .output()
        .unwrap();
    assert!(
        !bad_fc.status.success(),
        "throttled config must reject --fast-copy always"
    );

    // E2E CLI cloud copy (s3:// -> az://) + preview-remote using real process env vars.
    let s3_srv = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let s3_url = format!("http://{}", s3_srv.server_addr().to_ip().unwrap());
    let s3_stop = Arc::new(AtomicBool::new(false));
    let (s3c, s3s) = (Arc::clone(&s3_srv), Arc::clone(&s3_stop));
    let s3_t = thread::spawn(move || {
        let data = b"hello-from-s3-cli".to_vec();
        while !s3s.load(Ordering::Acquire) {
            let Ok(req) = s3c.recv() else { break };
            let auth = req
                .headers()
                .iter()
                .find(|h| {
                    h.field
                        .as_str()
                        .as_str()
                        .eq_ignore_ascii_case("authorization")
                })
                .map(|h| h.value.as_str().to_owned())
                .unwrap_or_default();
            assert!(
                auth.starts_with("AWS4-HMAC-SHA256 Credential=CLIAK/"),
                "got {auth}"
            );
            assert!(!req.url().contains("CLI_SAS_SIG"));
            let h = |k: &str, v: &str| Header::from_bytes(k, v).unwrap();
            if req.url().contains("list-type=2") {
                let xml = format!(
                    "<ListBucketResult><Contents><Key>a.bin</Key><Size>{}</Size>\
                     <ETag>&quot;v1&quot;</ETag></Contents><IsTruncated>false</IsTruncated></ListBucketResult>",
                    data.len()
                );
                let _ = req.respond(Response::from_string(xml));
            } else if *req.method() == Method::Head {
                let r = Response::new(
                    StatusCode(200),
                    vec![h("ETag", "\"v1\""), h("Accept-Ranges", "bytes")],
                    std::io::empty(),
                    Some(data.len()),
                    None,
                );
                let _ = req.respond(r);
            } else if req
                .headers()
                .iter()
                .any(|x| x.field.as_str().as_str().eq_ignore_ascii_case("range"))
            {
                let r = Response::from_data(data[..5].to_vec())
                    .with_status_code(206)
                    .with_header(h("ETag", "\"v1\""))
                    .with_header(h("Content-Range", &format!("bytes 0-4/{}", data.len())));
                let _ = req.respond(r);
            } else {
                let _ =
                    req.respond(Response::from_data(data.clone()).with_header(h("ETag", "\"v1\"")));
            }
        }
    });

    let az_srv = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let az_url = format!("http://{}", az_srv.server_addr().to_ip().unwrap());
    let az_stop = Arc::new(AtomicBool::new(false));
    let uploaded = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (azc, azs, up) = (
        Arc::clone(&az_srv),
        Arc::clone(&az_stop),
        Arc::clone(&uploaded),
    );
    let az_t = thread::spawn(move || {
        while !azs.load(Ordering::Acquire) {
            let Ok(mut req) = azc.recv() else { break };
            assert!(req.url().contains("sig=CLI_SAS_SIG"));
            assert!(!req.headers().iter().any(|h| {
                h.field
                    .as_str()
                    .as_str()
                    .to_ascii_lowercase()
                    .starts_with("x-amz-")
            }));
            if *req.method() == Method::Head {
                let _ = req.respond(Response::empty(404));
            } else {
                let mut b = Vec::new();
                req.as_reader().read_to_end(&mut b).unwrap();
                *up.lock().unwrap() = b;
                let _ = req.respond(Response::empty(201));
            }
        }
    });

    let out = mudroom_bin()
        .args([
            "io",
            "copy",
            "--json",
            "s3://src",
            "az://acct1/dst",
            "--s3-endpoint",
            &s3_url,
            "--s3-region",
            "auto",
            "--az-endpoint",
            &az_url,
            "--cloud-part-size",
            "1MiB",
        ])
        .env("AWS_ACCESS_KEY_ID", "CLIAK")
        .env("AWS_SECRET_ACCESS_KEY", "CLISK")
        .env_remove("MUDROOM_AZURE_TOKEN")
        .env_remove("MUDROOM_AZURE_REFRESH_TOKEN")
        .env_remove("AZURE_STORAGE_ACCOUNT")
        .env("AZURE_STORAGE_SAS", "sv=2023-11-03&sig=CLI_SAS_SIG")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(&*uploaded.lock().unwrap(), b"hello-from-s3-cli");

    let prev = mudroom_bin()
        .args([
            "io",
            "preview-remote",
            "--json",
            "s3://src/a.bin",
            "--probe-bytes",
            "5",
            "--s3-endpoint",
            &s3_url,
        ])
        .env("AWS_ACCESS_KEY_ID", "CLIAK")
        .env("AWS_SECRET_ACCESS_KEY", "CLISK")
        .output()
        .unwrap();
    assert!(
        prev.status.success(),
        "{}",
        String::from_utf8_lossy(&prev.stderr)
    );
    let pv: Value = serde_json::from_slice(&prev.stdout).unwrap();
    assert_eq!(pv["probe_bytes_read"], 5);

    // Refuse sharing Azure SAS across distinct Azure accounts.
    let cross = mudroom_bin()
        .args([
            "io",
            "copy",
            "az://acct1/src",
            "az://acct2/dst",
            "--az-endpoint",
            &az_url,
        ])
        .env_remove("MUDROOM_AZURE_TOKEN")
        .env_remove("MUDROOM_AZURE_REFRESH_TOKEN")
        .env("AZURE_STORAGE_SAS", "sv=2023-11-03&sig=CLI_SAS_SIG")
        .output()
        .unwrap();
    assert!(!cross.status.success());
    assert!(
        String::from_utf8_lossy(&cross.stderr).contains("distinct Azure accounts"),
        "{}",
        String::from_utf8_lossy(&cross.stderr)
    );

    // Reject secret query strings in cloud URIs.
    let bad_uri = mudroom_bin()
        .args(["io", "copy", "s3://src?sig=secret", "file:///tmp/nope"])
        .output()
        .unwrap();
    assert!(!bad_uri.status.success());

    s3_stop.store(true, Ordering::Release);
    s3_srv.unblock();
    az_stop.store(true, Ordering::Release);
    az_srv.unblock();
    s3_t.join().unwrap();
    az_t.join().unwrap();
}

#[test]
fn cli_copy_gdrive_to_dropbox_isolates_credentials() {
    use std::sync::Mutex;

    let gd_srv = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let db_srv = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let gd_url = format!("http://{}", gd_srv.server_addr());
    let db_url = format!("http://{}", db_srv.server_addr());
    let stop = Arc::new(AtomicBool::new(false));
    let gd_auths = Arc::new(Mutex::new(Vec::<String>::new()));
    let db_auths = Arc::new(Mutex::new(Vec::<String>::new()));
    let uploaded = Arc::new(Mutex::new(Vec::<u8>::new()));
    let data = b"cli-gdrive-to-dropbox-bytes";

    let auth_of = |req: &tiny_http::Request| {
        req.headers()
            .iter()
            .find(|h| h.field.equiv("Authorization"))
            .map(|h| h.value.as_str().to_owned())
            .unwrap_or_default()
    };
    let json_hdr = || Header::from_bytes("Content-Type", "application/json").unwrap();

    let (gs, gst, ga) = (
        Arc::clone(&gd_srv),
        Arc::clone(&stop),
        Arc::clone(&gd_auths),
    );
    let gt = thread::spawn(move || {
        while !gst.load(Ordering::Relaxed) {
            let Ok(Some(req)) = gs.recv_timeout(Duration::from_millis(20)) else {
                continue;
            };
            ga.lock().unwrap().push(auth_of(&req));
            let u = req.url().to_owned();
            if u.starts_with("/drive/v3/changes/startPageToken") {
                let _ = req.respond(
                    Response::from_string(r#"{"startPageToken":"1"}"#).with_header(json_hdr()),
                );
            } else if u.starts_with("/drive/v3/files/f1") {
                let _ = req.respond(Response::from_data(data.to_vec()));
            } else if u.starts_with("/drive/v3/files") && u.contains("root") {
                let _ = req.respond(
                    Response::from_string(
                        r#"{"files":[{"id":"dir1","name":"in","mimeType":"application/vnd.google-apps.folder"}]}"#,
                    )
                    .with_header(json_hdr()),
                );
            } else if u.starts_with("/drive/v3/files") {
                let body = format!(
                    r#"{{"files":[{{"id":"f1","name":"frame.dng","mimeType":"application/octet-stream","size":"{}","md5Checksum":"abc","version":"1","parents":["dir1"]}}]}}"#,
                    data.len()
                );
                let _ = req.respond(Response::from_string(body).with_header(json_hdr()));
            } else {
                let _ = req.respond(Response::empty(StatusCode(404)));
            }
        }
    });

    let (ds, dst, da, up) = (
        Arc::clone(&db_srv),
        Arc::clone(&stop),
        Arc::clone(&db_auths),
        Arc::clone(&uploaded),
    );
    let dt = thread::spawn(move || {
        while !dst.load(Ordering::Relaxed) {
            let Ok(Some(mut req)) = ds.recv_timeout(Duration::from_millis(20)) else {
                continue;
            };
            da.lock().unwrap().push(auth_of(&req));
            let u = req.url().to_owned();
            if u == "/2/files/get_metadata" {
                let _ = req.respond(
                    Response::from_string(
                        r#"{"error_summary":"path/not_found/.","error":{".tag":"path","path":{".tag":"not_found"}}}"#,
                    )
                    .with_status_code(409)
                    .with_header(json_hdr()),
                );
            } else if u == "/2/files/upload" {
                let mut buf = Vec::new();
                req.as_reader().read_to_end(&mut buf).unwrap();
                *up.lock().unwrap() = buf;
                let _ = req.respond(
                    Response::from_string(r#"{"name":"frame.dng","rev":"01rev1","size":27}"#)
                        .with_header(json_hdr()),
                );
            } else {
                let _ = req.respond(Response::empty(StatusCode(404)));
            }
        }
    });

    // Exercises both CLI flag (--gdrive-endpoint, --gdrive-token-env) and default env vars
    // (MUDROOM_DROPBOX_ENDPOINT, MUDROOM_DROPBOX_TOKEN), plus ignores --bearer-token-env.
    let out = mudroom_bin()
        .args([
            "io",
            "copy",
            "gdrive://my-drive/in",
            "dropbox:///out",
            "--gdrive-endpoint",
            &gd_url,
            "--gdrive-token-env",
            "TEST_GD_TOK",
            "--bearer-token-env",
            "TEST_HTTP_TOK",
            "--json",
        ])
        .env("TEST_GD_TOK", "gd-secret-111")
        .env("MUDROOM_DROPBOX_ENDPOINT", &db_url)
        .env("MUDROOM_DROPBOX_TOKEN", "db-secret-222")
        .env("TEST_HTTP_TOK", "http-secret-333")
        .env_remove("MUDROOM_DROPBOX_CONTENT_ENDPOINT")
        .env_remove("MUDROOM_DROPBOX_NOTIFY_ENDPOINT")
        .output()
        .unwrap();

    stop.store(true, Ordering::Relaxed);
    gt.join().unwrap();
    dt.join().unwrap();

    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rep["files_succeeded"], 1);
    assert_eq!(uploaded.lock().unwrap().as_slice(), data);

    let ga = gd_auths.lock().unwrap();
    let da = db_auths.lock().unwrap();
    assert!(
        !ga.is_empty() && ga.iter().all(|a| a == "Bearer gd-secret-111"),
        "{ga:?}"
    );
    assert!(
        !da.is_empty() && da.iter().all(|a| a == "Bearer db-secret-222"),
        "{da:?}"
    );
}

#[test]
fn cli_io_grammar_aliases_global_json_and_flat_removal() {
    // 1. Top-level `--help` lists grouped `Workflow` (`io`, `catalog`, `ui`) and
    //    `Maintenance & Diagnostics` (`doctor`, `upgrade`) with no flat transfer verbs.
    let top_help = mudroom_bin().arg("--help").output().unwrap();
    assert!(top_help.status.success());
    let top_text = String::from_utf8_lossy(&top_help.stdout);
    assert!(
        top_text.contains("Workflow:"),
        "missing `Workflow:` heading in:\n{top_text}"
    );
    assert!(
        top_text.contains("Maintenance & Diagnostics:"),
        "missing `Maintenance & Diagnostics:` heading in:\n{top_text}"
    );
    let commands_section = top_text
        .split("Workflow:")
        .nth(1)
        .expect("Workflow section in --help");
    let first_tokens: Vec<&str> = commands_section
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    for cmd in ["io", "lib", "edit", "doctor", "upgrade"] {
        assert!(
            first_tokens.contains(&cmd),
            "top-level --help missing `{cmd}` in:\n{commands_section}"
        );
    }
    for removed in [
        "ui",
        "catalog",
        "plan",
        "copy",
        "move",
        "watch",
        "preview-remote",
        "status",
        "bench",
    ] {
        assert!(
            !first_tokens.contains(&removed),
            "removed flat command `{removed}` still in top-level --help:\n{commands_section}"
        );
    }
    assert_eq!(
        mudroom_bin()
            .args(["catalog", "--help"])
            .output()
            .unwrap()
            .status
            .code(),
        Some(2),
        "retired `mud catalog` must fail with exit code 2"
    );
    assert_eq!(
        mudroom_bin()
            .args(["edit", "export", "--help"])
            .output()
            .unwrap()
            .status
            .code(),
        Some(2),
        "retired `mud edit export` must fail with exit code 2"
    );

    let lib_help = mudroom_bin().args(["lib", "--help"]).output().unwrap();
    assert!(lib_help.status.success());
    let lib_text = String::from_utf8_lossy(&lib_help.stdout);
    let lib_commands = lib_text
        .split("Commands:")
        .nth(1)
        .expect("Commands section in lib --help")
        .split("Options:")
        .next()
        .unwrap();
    let lib_tokens: Vec<&str> = lib_commands
        .lines()
        .filter_map(|l| {
            let trimmed = l.trim_start();
            if l.starts_with("  ") && !l.starts_with("   ") {
                trimmed.split_whitespace().next()
            } else {
                None
            }
        })
        .filter(|t| *t != "help")
        .collect();
    assert_eq!(
        lib_tokens,
        vec![
            "init", "status", "remote", "sync", "import", "export", "convert", "query"
        ],
        "mud lib must expose strictly the 8 minimal subcommands"
    );
    for retired in [
        "clone", "push", "pull", "merge", "gc", "publish", "open", "migrate", "split",
    ] {
        assert_eq!(
            mudroom_bin()
                .args(["lib", retired, "--help"])
                .output()
                .unwrap()
                .status
                .code(),
            Some(2),
            "retired `mud lib {retired}` must fail with exit code 2"
        );
    }

    // 2. `mud io --help` exposes all 7 transfer/IO subcommands plus `cp` and `mv` aliases.
    let io_help = mudroom_bin().args(["io", "--help"]).output().unwrap();
    assert!(io_help.status.success());
    let io_text = String::from_utf8_lossy(&io_help.stdout);
    let io_commands = io_text
        .split("Commands:")
        .nth(1)
        .expect("Commands section in io --help");
    let io_tokens: Vec<&str> = io_commands
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    for sub in [
        "plan",
        "copy",
        "move",
        "watch",
        "preview-remote",
        "status",
        "bench",
    ] {
        assert!(
            io_tokens.contains(&sub),
            "mud io --help missing `{sub}` in:\n{io_commands}"
        );
    }
    assert!(io_text.contains("[alias: cp]"), "{io_text}");
    assert!(io_text.contains("[alias: mv]"), "{io_text}");

    // 3. Flat top-level transfer invocations fail cleanly with clap exit code 2.
    for flat in [
        "plan",
        "copy",
        "cp",
        "move",
        "mv",
        "watch",
        "preview-remote",
        "status",
        "bench",
    ] {
        let out = mudroom_bin().args([flat, "--help"]).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "flat command `mudroom {flat}` should be rejected with exit code 2"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("unrecognized subcommand"), "{err}");
    }

    // 4. Global `--json` works before `io` as well as after subcommands, and `cp`/`mv` aliases work.
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    let dst_cp = dir.path().join("dst_cp");
    let dst_mv = dir.path().join("dst_mv");
    let bench_dir = dir.path().join("bench");
    let db = dir.path().join("io.db");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&bench_dir).unwrap();
    fs::write(src.join("frame.dng"), b"alias-raw").unwrap();

    let plan = mudroom_bin()
        .args([
            "--json",
            "io",
            "plan",
            "--no-config",
            src.to_str().unwrap(),
            dst_cp.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        plan.status.success(),
        "{}",
        String::from_utf8_lossy(&plan.stderr)
    );
    let plan_v: Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert_eq!(plan_v["items"].as_array().unwrap().len(), 1);

    let cp = mudroom_bin()
        .args([
            "--json",
            "io",
            "cp",
            "--no-config",
            src.to_str().unwrap(),
            dst_cp.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        cp.status.success(),
        "{}",
        String::from_utf8_lossy(&cp.stderr)
    );
    let cp_v: Value = serde_json::from_slice(&cp.stdout).unwrap();
    assert_eq!(cp_v["files_succeeded"], 1);
    assert_eq!(fs::read(dst_cp.join("frame.dng")).unwrap(), b"alias-raw");

    let status = mudroom_bin()
        .args(["--json", "io", "status", "--db", db.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let st_v: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(st_v["summary"]["committed"], 1);

    let mv = mudroom_bin()
        .args([
            "--json",
            "io",
            "mv",
            "--no-config",
            src.to_str().unwrap(),
            dst_mv.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        mv.status.success(),
        "{}",
        String::from_utf8_lossy(&mv.stderr)
    );
    let mv_v: Value = serde_json::from_slice(&mv.stdout).unwrap();
    assert_eq!(mv_v["files_succeeded"], 1);
    assert!(!src.join("frame.dng").exists());
    assert_eq!(fs::read(dst_mv.join("frame.dng")).unwrap(), b"alias-raw");

    let bench = mudroom_bin()
        .args([
            "--json",
            "io",
            "bench",
            "--no-config",
            "--quick",
            "--iterations",
            "1",
            "--work-dir",
        ])
        .arg(&bench_dir)
        .output()
        .unwrap();
    assert!(
        bench.status.success(),
        "{}",
        String::from_utf8_lossy(&bench.stderr)
    );
    let bench_v: Value = serde_json::from_slice(&bench.stdout).unwrap();
    assert_eq!(bench_v["quick"], true);
}

#[test]
fn cli_io_status_text_prints_filtered_and_limited_rows() {
    let tmp = TempDir::new().unwrap();
    let src_dir = tmp.path().join("src");
    let dst_dir = tmp.path().join("dst");
    let db = tmp.path().join("status.db");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&dst_dir).unwrap();

    let src_uri =
        mudroom_core::EndpointUri::parse(&format!("file://{}", src_dir.display())).unwrap();
    let dst_uri =
        mudroom_core::EndpointUri::parse(&format!("file://{}", dst_dir.display())).unwrap();
    let store = mudroom_io::SeenStore::open(&db).unwrap();
    let recs = vec![
        mudroom_core::TransferRecord {
            source_uri: src_uri.clone(),
            source: mudroom_core::EntryMeta::new("ok.dng"),
            outcome: mudroom_core::DestTransferOutcome {
                dest_uri: dst_uri.clone(),
                dest_key: Some(mudroom_core::RelPath::parse("ok.dng").unwrap()),
                status: mudroom_core::TransferStatus::Committed,
                bytes_written: 4,
                retryable: false,
                error: None,
            },
            blake3: None,
            attempts: 1,
            updated_at_ns: 100,
        },
        mudroom_core::TransferRecord {
            source_uri: src_uri.clone(),
            source: mudroom_core::EntryMeta::new("retry.dng"),
            outcome: mudroom_core::DestTransferOutcome {
                dest_uri: dst_uri.clone(),
                dest_key: Some(mudroom_core::RelPath::parse("retry.dng").unwrap()),
                status: mudroom_core::TransferStatus::Failed,
                bytes_written: 0,
                retryable: true,
                error: Some("503 temporary".into()),
            },
            blake3: None,
            attempts: 2,
            updated_at_ns: 200,
        },
        mudroom_core::TransferRecord {
            source_uri: src_uri,
            source: mudroom_core::EntryMeta::new("perm.dng"),
            outcome: mudroom_core::DestTransferOutcome {
                dest_uri: dst_uri,
                dest_key: Some(mudroom_core::RelPath::parse("perm.dng").unwrap()),
                status: mudroom_core::TransferStatus::Failed,
                bytes_written: 0,
                retryable: false,
                error: Some("404 missing".into()),
            },
            blake3: None,
            attempts: 1,
            updated_at_ns: 300,
        },
    ];
    store.upsert_transfers(&recs).unwrap();
    drop(store);

    // 1. Plain `mud io status` prints summary + all 3 transfer rows.
    let all_out = mudroom_bin()
        .args(["io", "status", "--db", db.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(all_out.status.success());
    let all_txt = String::from_utf8_lossy(&all_out.stdout);
    assert!(all_txt.contains("committed=1"), "{all_txt}");
    assert!(all_txt.contains("failed=2 (retry=1)"), "{all_txt}");
    assert!(all_txt.contains("ok.dng"), "{all_txt}");
    assert!(all_txt.contains("retry.dng"), "{all_txt}");
    assert!(all_txt.contains("perm.dng"), "{all_txt}");

    // 2. `--status failed` prints only the 2 failed rows in text mode.
    let failed_out = mudroom_bin()
        .args([
            "io",
            "status",
            "--db",
            db.to_str().unwrap(),
            "--status",
            "failed",
        ])
        .output()
        .unwrap();
    assert!(failed_out.status.success());
    let failed_txt = String::from_utf8_lossy(&failed_out.stdout);
    assert!(failed_txt.contains("retry.dng"), "{failed_txt}");
    assert!(failed_txt.contains("perm.dng"), "{failed_txt}");
    assert!(!failed_txt.contains("ok.dng"), "{failed_txt}");

    // 3. `--status failed --retryable-only` prints only retry.dng.
    let retry_out = mudroom_bin()
        .args([
            "io",
            "status",
            "--db",
            db.to_str().unwrap(),
            "--status",
            "failed",
            "--retryable-only",
        ])
        .output()
        .unwrap();
    assert!(retry_out.status.success());
    let retry_txt = String::from_utf8_lossy(&retry_out.stdout);
    assert!(retry_txt.contains("retry.dng"), "{retry_txt}");
    assert!(retry_txt.contains("retryable"), "{retry_txt}");
    assert!(!retry_txt.contains("perm.dng"), "{retry_txt}");
    assert!(!retry_txt.contains("ok.dng"), "{retry_txt}");

    // 4. `--limit 1` prints only 1 transfer row line in text output.
    let lim_out = mudroom_bin()
        .args(["io", "status", "--db", db.to_str().unwrap(), "--limit", "1"])
        .output()
        .unwrap();
    assert!(lim_out.status.success());
    let lim_txt = String::from_utf8_lossy(&lim_out.stdout);
    let row_lines: Vec<&str> = lim_txt
        .lines()
        .filter(|l| l.trim_start().starts_with('['))
        .collect();
    assert_eq!(row_lines.len(), 1, "expected 1 row line in:\n{lim_txt}");
}

#[test]
fn map_extract_coverage_affected_and_ratchet_e2e() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();

    // 1. `mud map --help` exits 0 and advertises extract + coverage.
    let help = mudroom_bin().args(["map", "--help"]).output().unwrap();
    assert!(help.status.success());
    let help_txt = String::from_utf8_lossy(&help.stdout);
    assert!(help_txt.contains("extract"), "{help_txt}");
    assert!(help_txt.contains("coverage"), "{help_txt}");

    // 2. `mud map extract --json` produces valid JSON with views/modals/endpoints/actions.
    let ext = mudroom_bin()
        .args([
            "map",
            "extract",
            "--root",
            repo_root.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        ext.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ext.stderr)
    );
    let ext_json: serde_json::Value = serde_json::from_slice(&ext.stdout).unwrap();
    assert!(ext_json["counts"]["views"].as_u64().unwrap() > 10);
    assert!(ext_json["counts"]["modals"].as_u64().unwrap() > 5);
    assert!(ext_json["counts"]["endpoints"].as_u64().unwrap() > 50);
    assert!(ext_json["counts"]["actions"].as_u64().unwrap() > 100);

    // 3. `mud map coverage --checklist --format json --out <tmp>` writes artifacts cleanly.
    let tmp_dir = TempDir::new().unwrap();
    let tmp = tmp_dir.path();
    let cov = mudroom_bin()
        .args([
            "map",
            "coverage",
            "--root",
            repo_root.to_str().unwrap(),
            "--checklist",
            "--format",
            "json",
            "--out",
            tmp.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        cov.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&cov.stderr)
    );
    let cov_json: serde_json::Value = serde_json::from_slice(&cov.stdout).unwrap();
    assert!(cov_json["total"].as_u64().unwrap() > 0);
    assert!(tmp.join("map.json").is_file());
    assert!(tmp.join("coverage.json").is_file());
    assert!(tmp.join("coverage_holes.md").is_file());
    assert!(tmp.join("checklist.json").is_file());
    assert!(tmp.join("checklist.md").is_file());

    // 4. `--affected --files web/src/views/catalog.js` narrows checklist and reports tests.
    let aff = mudroom_bin()
        .args([
            "map",
            "coverage",
            "--root",
            repo_root.to_str().unwrap(),
            "--affected",
            "--files",
            "web/src/views/catalog.js",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        aff.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&aff.stderr)
    );
    let aff_json: serde_json::Value = serde_json::from_slice(&aff.stdout).unwrap();
    let affected_tests = aff_json["affected_tests"].as_array().unwrap();
    assert!(
        affected_tests
            .iter()
            .any(|v| v.as_str() == Some("verifiers/test_ui_e2e.sh")),
        "{aff_json:?}"
    );

    // 5. `--check-ratchet` passes against repo ratchet and fails if floor exceeds current.
    let chk_ok = mudroom_bin()
        .args([
            "map",
            "coverage",
            "--root",
            repo_root.to_str().unwrap(),
            "--check-ratchet",
        ])
        .output()
        .unwrap();
    assert!(
        chk_ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&chk_ok.stderr)
    );

    let fake_dir = TempDir::new().unwrap();
    let fake_root = fake_dir.path();
    fs::create_dir_all(fake_root.join("verifiers")).unwrap();
    fs::create_dir_all(fake_root.join("web/src")).unwrap();
    fs::create_dir_all(fake_root.join("crates/mudroom-server/src")).unwrap();
    fs::write(
        fake_root.join("web/src/app.js"),
        "el('button', { 'data-testid': 'uncovered-btn' }, 'Click');\n",
    )
    .unwrap();
    fs::write(
        fake_root.join("verifiers/ui_coverage_ratchet.toml"),
        "schema_version = 1\nmin_overall_pct = 99.0\nmin_views_pct = 0.0\nmin_modals_pct = 0.0\nmin_endpoints_pct = 0.0\nmin_actions_pct = 0.0\nmax_p0_holes = 99\n",
    )
    .unwrap();
    let chk_fail = mudroom_bin()
        .args([
            "map",
            "coverage",
            "--root",
            fake_root.to_str().unwrap(),
            "--check-ratchet",
        ])
        .output()
        .unwrap();
    assert!(!chk_fail.status.success());
    let fail_err = String::from_utf8_lossy(&chk_fail.stderr);
    assert!(fail_err.contains("ratchet failed"), "{fail_err}");

    // 6. `--update` preserves monotonic floor (99.0) unless `--reset-ratchet` is passed.
    let upd_keep = mudroom_bin()
        .args([
            "map",
            "coverage",
            "--root",
            fake_root.to_str().unwrap(),
            "--update",
        ])
        .output()
        .unwrap();
    assert!(upd_keep.status.success());
    let kept = fs::read_to_string(fake_root.join("verifiers/ui_coverage_ratchet.toml")).unwrap();
    assert!(kept.contains("min_overall_pct = 99.0"), "{kept}");

    let upd_reset = mudroom_bin()
        .args([
            "map",
            "coverage",
            "--root",
            fake_root.to_str().unwrap(),
            "--update",
            "--reset-ratchet",
        ])
        .output()
        .unwrap();
    assert!(upd_reset.status.success());
    let reset = fs::read_to_string(fake_root.join("verifiers/ui_coverage_ratchet.toml")).unwrap();
    assert!(reset.contains("min_overall_pct = 0.0"), "{reset}");

    // 7. Mode `0644` persisted on Unix for updated files.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(fake_root.join("verifiers/ui_coverage_ratchet.toml"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o644, "unexpected mode {mode:o}");
    }

    // 8. Guards: --update rejected with --affected/--scope/--live; --check-ratchet fails when missing;
    //    --viewports validates WxH; extract rejects --check-ratchet.
    for bad_args in [
        vec![
            "map",
            "coverage",
            "--root",
            fake_root.to_str().unwrap(),
            "--affected",
            "--files",
            "web/src/app.js",
            "--update",
        ],
        vec![
            "map",
            "coverage",
            "--root",
            fake_root.to_str().unwrap(),
            "--scope",
            "web",
            "--update",
        ],
        vec![
            "map",
            "coverage",
            "--root",
            fake_root.to_str().unwrap(),
            "--live",
            "--update",
        ],
        vec![
            "map",
            "extract",
            "--root",
            fake_root.to_str().unwrap(),
            "--check-ratchet",
        ],
        vec![
            "map",
            "extract",
            "--root",
            fake_root.to_str().unwrap(),
            "--viewports",
            ",",
        ],
        vec![
            "map",
            "extract",
            "--root",
            fake_root.to_str().unwrap(),
            "--viewports",
            "0x800",
        ],
    ] {
        let out = mudroom_bin().args(&bad_args).output().unwrap();
        assert!(!out.status.success(), "expected failure for {bad_args:?}");
    }
    fs::remove_file(fake_root.join("verifiers/ui_coverage_ratchet.toml")).unwrap();
    let missing_ratchet = mudroom_bin()
        .args([
            "map",
            "coverage",
            "--root",
            fake_root.to_str().unwrap(),
            "--check-ratchet",
        ])
        .output()
        .unwrap();
    assert!(!missing_ratchet.status.success());

    // 9. --affected blocks git option injection and nonexistent git refs instead of failing open.
    let git_dir = TempDir::new().unwrap();
    let gp = git_dir.path();
    fs::create_dir_all(gp.join("web/src")).unwrap();
    fs::create_dir_all(gp.join("crates/mudroom-server/src")).unwrap();
    fs::write(
        gp.join("web/src/app.js"),
        "el('button', { 'data-testid': 'ok' }, 'Ok');\n",
    )
    .unwrap();
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(gp)
            .arg("init")
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(gp)
            .args(["config", "user.email", "test@example.com"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(gp)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(gp)
            .args(["add", "."])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(gp)
            .args(["commit", "--no-gpg-sign", "-m", "init"])
            .output()
            .unwrap()
            .status
            .success()
    );

    let inj_target = gp.join("injected.txt");
    let inj = mudroom_bin()
        .args([
            "map",
            "coverage",
            "--root",
            gp.to_str().unwrap(),
            &format!("--affected=--output={}", inj_target.display()),
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(!inj.status.success());
    assert!(!inj_target.exists());

    let bad_ref = mudroom_bin()
        .args([
            "map",
            "coverage",
            "--root",
            gp.to_str().unwrap(),
            "--affected",
            "nonexistent-ref-xyz",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(!bad_ref.status.success());

    // 10. Accuracy regressions: 2-segment dynamic routes, identifier boundary testid,
    //     non-substring single-char shortcut, and tauri_ipc != mud://.
    let acc_dir = TempDir::new().unwrap();
    let ap = acc_dir.path();
    fs::create_dir_all(ap.join("web/src")).unwrap();
    fs::create_dir_all(ap.join("crates/mudroom-server/src")).unwrap();
    fs::create_dir_all(ap.join("crates/mudroom-desktop/src")).unwrap();
    fs::create_dir_all(ap.join("crates/mudroom-cli/tests")).unwrap();
    fs::create_dir_all(ap.join("verifiers")).unwrap();
    fs::write(
        ap.join("web/src/app.js"),
        r#"
el('button', { 'data-testid': 'a' }, 'Alpha');
el('button', { 'data-testid': 'compare-view' }, 'Cmp');
"#,
    )
    .unwrap();
    fs::create_dir_all(ap.join("web/src/views")).unwrap();
    fs::write(
        ap.join("web/src/views/settings.js"),
        "const SETTINGS_SHORTCUTS = [['I', 'Toggle Library Info inspector']];\n",
    )
    .unwrap();
    fs::write(
        ap.join("crates/mudroom-desktop/src/app.rs"),
        r#"
#[tauri::command]
fn pick_dummy_folder() {}
fn proto() { let _ = "mud://localhost/api/media/"; }
"#,
    )
    .unwrap();
    fs::write(
        ap.join("crates/mudroom-server/src/ui_api.rs"),
        r#"
match (method, path) {
    (ApiMethod::Delete, p) if p.starts_with("/api/catalog/variants/") => Some(handle_catalog_variant_delete()),
    _ => None,
}
"#,
    )
    .unwrap();
    fs::write(
        ap.join("verifiers/test_ui_e2e.sh"),
        "echo 'data-testid=\"prefix-a\" conflict-compare-view I am prose'\n",
    )
    .unwrap();
    fs::write(
        ap.join("crates/mudroom-desktop/src/desktop.rs"),
        "#[cfg(test)]\nmod tests { #[test] fn t() { let _ = \"mud://localhost/api/media/1\"; } }\n",
    )
    .unwrap();
    fs::write(
        ap.join("crates/mudroom-server/src/tests.rs"),
        "#[cfg(test)]\nmod tests { #[test] fn t() { let _ = (ApiMethod::Delete, \"/api/catalog/variants/a1/v1\"); } }\n",
    )
    .unwrap();
    let acc_out = mudroom_bin()
        .args([
            "map",
            "coverage",
            "--root",
            ap.to_str().unwrap(),
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        acc_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&acc_out.stderr)
    );
    let acc_json: Value = serde_json::from_slice(&acc_out.stdout).unwrap();
    let items = acc_json["items"].as_array().unwrap();
    let find_status = |needle: &str| -> String {
        items
            .iter()
            .find(|it| it["id"].as_str().unwrap().contains(needle))
            .unwrap_or_else(|| panic!("missing {needle} in {items:?}"))["status"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(find_status("action:control:web:a"), "uncovered");
    assert_eq!(find_status("view:surface:web:compare-view"), "uncovered");
    assert_eq!(find_status("action:shortcut:web:i"), "uncovered");
    assert_eq!(find_status("pick_dummy_folder"), "uncovered");
    assert_eq!(
        find_status("/api/catalog/variants/{asset_id}/{variant_id}"),
        "covered"
    );
}
