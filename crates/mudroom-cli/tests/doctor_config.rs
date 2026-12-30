use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;
use tiny_http::{Header, Method, Response, Server, StatusCode};

fn mudroom_clean(cwd: &Path, home: &Path, xdg: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mudroom"));
    cmd.current_dir(cwd);
    for k in [
        "MUDROOM_CONFIG",
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN",
        "MUDROOM_GCS_TOKEN",
        "MUDROOM_GCS_CLIENT_ID",
        "MUDROOM_GCS_CLIENT_SECRET",
        "MUDROOM_GCS_REFRESH_TOKEN",
        "AZURE_STORAGE_ACCOUNT",
        "MUDROOM_AZURE_TOKEN",
        "AZURE_STORAGE_SAS",
        "AZURE_STORAGE_KEY",
        "MUDROOM_AZURE_CLIENT_ID",
        "MUDROOM_AZURE_CLIENT_SECRET",
        "MUDROOM_AZURE_REFRESH_TOKEN",
        "MUDROOM_GDRIVE_TOKEN",
        "MUDROOM_GDRIVE_CLIENT_ID",
        "MUDROOM_GDRIVE_CLIENT_SECRET",
        "MUDROOM_GDRIVE_REFRESH_TOKEN",
        "MUDROOM_GDRIVE_ENDPOINT",
        "MUDROOM_GDRIVE_TOKEN_URL",
        "MUDROOM_DROPBOX_TOKEN",
        "MUDROOM_DROPBOX_CLIENT_ID",
        "MUDROOM_DROPBOX_CLIENT_SECRET",
        "MUDROOM_DROPBOX_REFRESH_TOKEN",
        "MUDROOM_DROPBOX_ENDPOINT",
        "MUDROOM_DROPBOX_CONTENT_ENDPOINT",
        "MUDROOM_DROPBOX_NOTIFY_ENDPOINT",
        "MUDROOM_DROPBOX_TOKEN_URL",
        "MUDROOM_BOX_TOKEN",
        "MUDROOM_BOX_CLIENT_ID",
        "MUDROOM_BOX_CLIENT_SECRET",
        "MUDROOM_BOX_REFRESH_TOKEN",
        "MUDROOM_BOX_ENDPOINT",
        "MUDROOM_BOX_UPLOAD_ENDPOINT",
        "MUDROOM_BOX_TOKEN_URL",
        "MUDROOM_ONEDRIVE_TOKEN",
        "MUDROOM_ONEDRIVE_CLIENT_ID",
        "MUDROOM_ONEDRIVE_CLIENT_SECRET",
        "MUDROOM_ONEDRIVE_REFRESH_TOKEN",
        "MUDROOM_ONEDRIVE_ENDPOINT",
        "MUDROOM_ONEDRIVE_TOKEN_URL",
        "MUDROOM_ONEDRIVE_SCOPE",
        "SSH_AUTH_SOCK",
    ] {
        cmd.env_remove(k);
    }
    cmd.env("HOME", home).env("XDG_CONFIG_HOME", xdg);
    cmd
}

#[test]
fn cli_config_autodiscovery_precedence_no_config_bench_and_fail_closed() {
    let dir = TempDir::new().unwrap();
    let cwd = dir.path().join("cwd");
    let home = dir.path().join("home");
    let xdg = dir.path().join("xdg");
    let src = dir.path().join("src");
    let dst = dir.path().join("dst");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(xdg.join("mudroom")).unwrap();
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("shot.dng"), b"bytes").unwrap();

    // 1. Auto-discover XDG config in plan + doctor --json.
    let xdg_cfg = xdg.join("mudroom/config.toml");
    fs::write(
        &xdg_cfg,
        "[transform]\ntemplate = \"xdg/{stem}.{ext_lower}\"\n",
    )
    .unwrap();

    let out = mudroom_clean(&cwd, &home, &xdg)
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["ok"], true);
    assert_eq!(doc["config_source"], "xdg");
    assert_eq!(doc["config_path"], xdg_cfg.to_str().unwrap());

    // 2. ./.mudroom.toml overrides XDG and ./mudroom.toml, and applies to plan + bench.
    let dot_cfg = cwd.join(".mudroom.toml");
    let plain_cfg = cwd.join("mudroom.toml");
    fs::write(
        &plain_cfg,
        "[transform]\ntemplate = \"plain/{stem}.{ext_lower}\"\n",
    )
    .unwrap();
    fs::write(
        &dot_cfg,
        "[transform]\ntemplate = \"dot/{stem}.{ext_lower}\"\n[transport]\npreset = \"quiet\"\n",
    )
    .unwrap();

    let plan_out = mudroom_clean(&cwd, &home, &xdg)
        .args([
            "io",
            "plan",
            src.to_str().unwrap(),
            dst.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(plan_out.status.success());
    let plan: Value = serde_json::from_slice(&plan_out.stdout).unwrap();
    assert_eq!(
        plan["items"][0]["destinations"][0]["dest_key"],
        "dot/shot.dng"
    );

    let doc_dot = mudroom_clean(&cwd, &home, &xdg)
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    assert!(doc_dot.status.success());
    let doc_dot_v: Value = serde_json::from_slice(&doc_dot.stdout).unwrap();
    assert_eq!(doc_dot_v["config_source"], "cwd_dot");
    assert_eq!(doc_dot_v["config_path"], dot_cfg.to_str().unwrap());
    assert!(
        !doc_dot_v["warnings"].as_array().unwrap().is_empty(),
        "expected ambiguity warning when both .mudroom.toml and mudroom.toml exist"
    );

    // io bench respects .mudroom.toml [transport] preset = "quiet" and --no-config skips it.
    let bench_quiet = mudroom_clean(&cwd, &home, &xdg)
        .args(["io", "bench", "--quick", "--iterations", "1", "--json"])
        .output()
        .unwrap();
    assert!(
        bench_quiet.status.success(),
        "{}",
        String::from_utf8_lossy(&bench_quiet.stderr)
    );
    let bq: Value = serde_json::from_slice(&bench_quiet.stdout).unwrap();
    assert_eq!(bq["preset"], "quiet");

    let bench_nocfg = mudroom_clean(&cwd, &home, &xdg)
        .args([
            "io",
            "bench",
            "--no-config",
            "--quick",
            "--iterations",
            "1",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(bench_nocfg.status.success());
    let bnc: Value = serde_json::from_slice(&bench_nocfg.stdout).unwrap();
    assert_eq!(bnc["preset"], "balanced");

    // 3. --no-config bypasses even an invalid .mudroom.toml or missing $MUDROOM_CONFIG.
    let missing_env = dir.path().join("missing_env.toml");
    let bad_dot = mudroom_clean(&cwd, &home, &xdg)
        .env("MUDROOM_CONFIG", &missing_env)
        .args(["doctor", "--no-config", "--json"])
        .output()
        .unwrap();
    assert!(bad_dot.status.success());
    let bad_dot_v: Value = serde_json::from_slice(&bad_dot.stdout).unwrap();
    assert_eq!(bad_dot_v["config_source"], "disabled");
    assert!(bad_dot_v["config_path"].is_null());

    // 4. Missing $MUDROOM_CONFIG must fail closed with explicit path in error.
    let fail_env = mudroom_clean(&cwd, &home, &xdg)
        .env("MUDROOM_CONFIG", &missing_env)
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    assert!(!fail_env.status.success());
    assert!(
        String::from_utf8_lossy(&fail_env.stderr).contains("missing_env.toml"),
        "{}",
        String::from_utf8_lossy(&fail_env.stderr)
    );

    // 5. Invalid TOML in auto-discovered ./.mudroom.toml must fail closed with path.
    fs::write(&dot_cfg, "not_a_valid_key = 42\n").unwrap();
    let fail_toml = mudroom_clean(&cwd, &home, &xdg)
        .args(["doctor"])
        .output()
        .unwrap();
    assert!(!fail_toml.status.success());
    assert!(
        String::from_utf8_lossy(&fail_toml.stderr).contains(".mudroom.toml"),
        "{}",
        String::from_utf8_lossy(&fail_toml.stderr)
    );
}

#[test]
fn cli_doctor_redacts_secrets_and_probes_readonly_across_transports() {
    let dir = TempDir::new().unwrap();
    let cwd = dir.path().join("cwd");
    let home = dir.path().join("home");
    let xdg = dir.path().join("xdg");
    let local_dir = dir.path().join("local_in");
    let local_file = dir.path().join("single.dng");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&xdg).unwrap();
    fs::create_dir_all(&local_dir).unwrap();
    fs::write(local_dir.join("a.dng"), b"local-raw").unwrap();
    fs::write(&local_file, b"single-raw").unwrap();

    // Mock HTTP, S3, GCS(+OAuth), Azure, GDrive, Dropbox, Box, OneDrive servers.
    let stop = Arc::new(AtomicBool::new(false));
    let mutations = Arc::new(Mutex::new(Vec::<String>::new()));

    let http_srv = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let s3_srv = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let gcs_srv = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let az_srv = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let gd_srv = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let db_srv = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let box_srv = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let od_srv = Arc::new(Server::http("127.0.0.1:0").unwrap());

    let http_url = format!("http://{}", http_srv.server_addr().to_ip().unwrap());
    let s3_url = format!("http://{}", s3_srv.server_addr().to_ip().unwrap());
    let gcs_url = format!("http://{}", gcs_srv.server_addr().to_ip().unwrap());
    let az_url = format!("http://{}", az_srv.server_addr().to_ip().unwrap());
    let gd_url = format!("http://{}", gd_srv.server_addr().to_ip().unwrap());
    let db_url = format!("http://{}", db_srv.server_addr().to_ip().unwrap());
    let box_url = format!("http://{}", box_srv.server_addr().to_ip().unwrap());
    let od_url = format!("http://{}", od_srv.server_addr().to_ip().unwrap());

    let json_hdr = || Header::from_bytes("Content-Type", "application/json").unwrap();
    let rec_mut = |m: &Arc<Mutex<Vec<String>>>, tag: &str, req: &tiny_http::Request| {
        if matches!(
            req.method(),
            Method::Put | Method::Post | Method::Delete | Method::Patch
        ) {
            m.lock()
                .unwrap()
                .push(format!("{tag}: {} {}", req.method(), req.url()));
        }
    };

    let h_http = {
        let (srv, st, m) = (
            Arc::clone(&http_srv),
            Arc::clone(&stop),
            Arc::clone(&mutations),
        );
        thread::spawn(move || {
            while !st.load(Ordering::Acquire) {
                let Ok(Some(req)) = srv.recv_timeout(Duration::from_millis(20)) else {
                    continue;
                };
                rec_mut(&m, "http", &req);
                if req.url().starts_with("/fail") {
                    let _ = req.respond(
                        Response::from_string("unauthorized HTTP_BEARER_SENTINEL_456")
                            .with_status_code(StatusCode(401)),
                    );
                } else if req.url().starts_with("/no-head") && *req.method() == Method::Head {
                    let _ = req.respond(Response::empty(StatusCode(405)));
                } else if *req.method() == Method::Head {
                    let _ = req.respond(Response::empty(StatusCode(200)));
                } else {
                    let _ = req.respond(
                        Response::from_string(r#"{"entries":[]}"#).with_header(json_hdr()),
                    );
                }
            }
        })
    };

    let h_s3 = {
        let (srv, st, m) = (
            Arc::clone(&s3_srv),
            Arc::clone(&stop),
            Arc::clone(&mutations),
        );
        thread::spawn(move || {
            while !st.load(Ordering::Acquire) {
                let Ok(Some(req)) = srv.recv_timeout(Duration::from_millis(20)) else {
                    continue;
                };
                rec_mut(&m, "s3", &req);
                let xml = "<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>";
                let _ = req.respond(Response::from_string(xml));
            }
        })
    };

    let h_gcs = {
        let (srv, st, m) = (
            Arc::clone(&gcs_srv),
            Arc::clone(&stop),
            Arc::clone(&mutations),
        );
        thread::spawn(move || {
            while !st.load(Ordering::Acquire) {
                let Ok(Some(req)) = srv.recv_timeout(Duration::from_millis(20)) else {
                    continue;
                };
                let u = req.url().to_owned();
                if *req.method() == Method::Post && u == "/token" {
                    let body = json!({
                        "access_token": "GCS_REFRESHED_ACCESS_SENTINEL",
                        "token_type": "Bearer",
                        "expires_in": 3600
                    })
                    .to_string();
                    let _ = req.respond(Response::from_string(body).with_header(json_hdr()));
                } else {
                    rec_mut(&m, "gcs", &req);
                    let _ = req
                        .respond(Response::from_string(r#"{"items":[]}"#).with_header(json_hdr()));
                }
            }
        })
    };

    let h_az = {
        let (srv, st, m) = (
            Arc::clone(&az_srv),
            Arc::clone(&stop),
            Arc::clone(&mutations),
        );
        thread::spawn(move || {
            while !st.load(Ordering::Acquire) {
                let Ok(Some(req)) = srv.recv_timeout(Duration::from_millis(20)) else {
                    continue;
                };
                rec_mut(&m, "az", &req);
                let xml = "<EnumerationResults><Blobs/></EnumerationResults>";
                let _ = req.respond(Response::from_string(xml));
            }
        })
    };

    let h_gd = {
        let (srv, st, m) = (
            Arc::clone(&gd_srv),
            Arc::clone(&stop),
            Arc::clone(&mutations),
        );
        thread::spawn(move || {
            while !st.load(Ordering::Acquire) {
                let Ok(Some(req)) = srv.recv_timeout(Duration::from_millis(20)) else {
                    continue;
                };
                rec_mut(&m, "gdrive", &req);
                let u = req.url().to_owned();
                if u.starts_with("/drive/v3/files/root") {
                    let _ = req
                        .respond(Response::from_string(r#"{"id":"root"}"#).with_header(json_hdr()));
                } else if u.starts_with("/drive/v3/files") {
                    assert!(
                        !u.contains("pageToken="),
                        "gdrive probe must not paginate: {u}"
                    );
                    assert!(
                        u.contains("files%28id%2Cname%29"),
                        "gdrive probe must request id,name fields: {u}"
                    );
                    let _ = req.respond(
                        Response::from_string(
                            r#"{"files":[{"id":"f1","name":"a.dng"}],"nextPageToken":"p2"}"#,
                        )
                        .with_header(json_hdr()),
                    );
                } else {
                    panic!("unexpected gdrive probe request: {u}");
                }
            }
        })
    };

    let h_db = {
        let (srv, st) = (Arc::clone(&db_srv), Arc::clone(&stop));
        thread::spawn(move || {
            while !st.load(Ordering::Acquire) {
                let Ok(Some(mut req)) = srv.recv_timeout(Duration::from_millis(20)) else {
                    continue;
                };
                // Dropbox list_folder is a read-only POST RPC; probe must not call continue.
                assert_eq!(req.url(), "/2/files/list_folder");
                let mut body = String::new();
                req.as_reader().read_to_string(&mut body).unwrap();
                let parsed: Value = serde_json::from_str(&body).unwrap();
                assert_eq!(parsed["recursive"], false);
                assert_eq!(parsed["limit"], 1);
                let _ = req.respond(
                    Response::from_string(r#"{"entries":[],"cursor":"c1","has_more":true}"#)
                        .with_header(json_hdr()),
                );
            }
        })
    };

    let h_box = {
        let (srv, st, m) = (
            Arc::clone(&box_srv),
            Arc::clone(&stop),
            Arc::clone(&mutations),
        );
        thread::spawn(move || {
            while !st.load(Ordering::Acquire) {
                let Ok(Some(req)) = srv.recv_timeout(Duration::from_millis(20)) else {
                    continue;
                };
                rec_mut(&m, "box", &req);
                let u = req.url().to_owned();
                assert!(
                    u.starts_with("/2.0/folders/0/items")
                        && u.contains("fields=id,type,name")
                        && u.contains("limit=1")
                        && !u.contains("marker="),
                    "box probe must be single-page on target folder: {u}"
                );
                let _ = req.respond(
                    Response::from_string(
                        r#"{"entries":[{"id":"sub1","type":"folder","name":"sub"}],"next_marker":"m2"}"#,
                    )
                    .with_header(json_hdr()),
                );
            }
        })
    };

    let h_od = {
        let (srv, st, m, base) = (
            Arc::clone(&od_srv),
            Arc::clone(&stop),
            Arc::clone(&mutations),
            od_url.clone(),
        );
        thread::spawn(move || {
            while !st.load(Ordering::Acquire) {
                let Ok(Some(req)) = srv.recv_timeout(Duration::from_millis(20)) else {
                    continue;
                };
                rec_mut(&m, "onedrive", &req);
                let u = req.url().to_owned();
                assert!(
                    u.starts_with("/me/drive/root/children") && !u.contains("skiptoken="),
                    "onedrive probe must hit children?$top=1 without delta/tree/pagination: {u}"
                );
                let body = json!({
                    "value": [{"id": "d1", "name": "sub", "folder": {}}],
                    "@odata.nextLink": format!("{base}/me/drive/root/children?skiptoken=2")
                })
                .to_string();
                let _ = req.respond(Response::from_string(body).with_header(json_hdr()));
            }
        })
    };

    let secret_s3 = "SUPER_SECRET_SENTINEL_123";
    let secret_http = "HTTP_BEARER_SENTINEL_456";
    let secret_gcs_rt = "GCS_REFRESH_SENTINEL_789";
    let secret_az_sas = "sv=2023-11-03&sig=AZURE_SAS_SENTINEL_ABC";
    let secret_gd = "GDRIVE_BEARER_SENTINEL_DEF";
    let secret_db = "DROPBOX_BEARER_SENTINEL_GHI";
    let secret_box = "BOX_BEARER_SENTINEL_JKL";
    let secret_od = "ONEDRIVE_BEARER_SENTINEL_MNO";

    let file_dir_uri = format!("file://{}", local_dir.display());
    let file_one_uri = format!("file://{}", local_file.display());

    // 1. All 9 local/HTTP/cloud transports pass read-only probes (both --json and text).
    for json_flag in [true, false] {
        let mut cmd = mudroom_clean(&cwd, &home, &xdg);
        cmd.arg("doctor");
        if json_flag {
            cmd.arg("--json");
        }
        let out = cmd
            .args([
                &file_dir_uri,
                &file_one_uri,
                &http_url,
                "s3://bucket",
                "gs://bucket",
                "az://acct/cont",
                "gdrive://my-drive",
                "dropbox:///",
                "box://0",
                "onedrive://me",
                "--bearer-token-env",
                "TEST_HTTP_TOK",
                "--s3-endpoint",
                &s3_url,
                "--gcs-endpoint",
                &gcs_url,
                "--gcs-oauth-token-url",
                &format!("{gcs_url}/token"),
                "--az-endpoint",
                &az_url,
                "--gdrive-endpoint",
                &gd_url,
                "--dropbox-endpoint",
                &db_url,
                "--box-endpoint",
                &box_url,
                "--onedrive-endpoint",
                &od_url,
            ])
            .env("TEST_HTTP_TOK", secret_http)
            .env("AWS_ACCESS_KEY_ID", "AKIA_TEST_ID")
            .env("AWS_SECRET_ACCESS_KEY", secret_s3)
            .env("MUDROOM_GCS_CLIENT_ID", "gcs-cid")
            .env("MUDROOM_GCS_CLIENT_SECRET", "GCS_CLIENT_SECRET_SENTINEL")
            .env("MUDROOM_GCS_REFRESH_TOKEN", secret_gcs_rt)
            .env("AZURE_STORAGE_SAS", secret_az_sas)
            .env("MUDROOM_GDRIVE_TOKEN", secret_gd)
            .env("MUDROOM_DROPBOX_TOKEN", secret_db)
            .env("MUDROOM_BOX_TOKEN", secret_box)
            .env("MUDROOM_ONEDRIVE_TOKEN", secret_od)
            .output()
            .unwrap();

        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");

        for sec in [
            secret_s3,
            secret_http,
            secret_gcs_rt,
            "GCS_CLIENT_SECRET_SENTINEL",
            "AZURE_SAS_SENTINEL_ABC",
            secret_gd,
            secret_db,
            secret_box,
            secret_od,
        ] {
            assert!(
                !stdout.contains(sec),
                "leaked secret {sec} in stdout:\n{stdout}"
            );
            assert!(
                !stderr.contains(sec),
                "leaked secret {sec} in stderr:\n{stderr}"
            );
        }

        if json_flag {
            let v: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(v["ok"], true);
            assert_eq!(v["endpoints"].as_array().unwrap().len(), 10);
            assert!(
                v["endpoints"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|e| e["ok"] == true)
            );
        }
    }

    // 2. Failing HTTP (401 with echoed secret in URL query), missing file://, and unauth sftp:// fail non-zero AND redact secrets.
    let fail_http_url = format!("{http_url}/fail?token={secret_http}");
    let missing_file_uri = format!("file://{}/missing_dir", dir.path().display());
    let fail_out = mudroom_clean(&cwd, &home, &xdg)
        .args([
            "doctor",
            "--json",
            &fail_http_url,
            &missing_file_uri,
            "sftp://alice@127.0.0.1:1/photos",
            "--bearer-token-env",
            "TEST_HTTP_TOK",
            "--sftp-password-env",
            "TEST_SFTP_PW",
        ])
        .env("TEST_HTTP_TOK", secret_http)
        .env("TEST_SFTP_PW", secret_s3)
        .output()
        .unwrap();

    assert!(!fail_out.status.success());
    let fail_stdout = String::from_utf8_lossy(&fail_out.stdout);
    let fail_stderr = String::from_utf8_lossy(&fail_out.stderr);
    for sec in [secret_http, secret_s3] {
        assert!(
            !fail_stdout.contains(sec),
            "leaked secret {sec} in fail stdout:\n{fail_stdout}"
        );
        assert!(
            !fail_stderr.contains(sec),
            "leaked secret {sec} in fail stderr:\n{fail_stderr}"
        );
    }
    let fv: Value = serde_json::from_slice(&fail_out.stdout).unwrap();
    assert_eq!(fv["ok"], false);
    assert_eq!(fv["endpoints"][0]["scheme"], "http");
    assert_eq!(fv["endpoints"].as_array().unwrap().len(), 3);
    assert!(
        fv["endpoints"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["ok"] == false)
    );

    // 3. HTTP HEAD 405 falls back to read-only GET listing, and partial S3 env fails bare doctor.
    let no_head_out = mudroom_clean(&cwd, &home, &xdg)
        .args(["doctor", "--json", &format!("{http_url}/no-head")])
        .output()
        .unwrap();
    assert!(
        no_head_out.status.success(),
        "{}",
        String::from_utf8_lossy(&no_head_out.stderr)
    );

    let partial_out = mudroom_clean(&cwd, &home, &xdg)
        .env("AWS_ACCESS_KEY_ID", "AKIA_PARTIAL_SENTINEL")
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    assert!(!partial_out.status.success());
    let partial_stdout = String::from_utf8_lossy(&partial_out.stdout);
    assert!(!partial_stdout.contains("AKIA_PARTIAL_SENTINEL"));
    let pv: Value = serde_json::from_slice(&partial_out.stdout).unwrap();
    assert_eq!(pv["ok"], false);

    // 4. Empty default env var on unrelated optional provider must not fail explicit URI check,
    //    and empty MUDROOM_AZURE_TOKEN falls through cleanly to AZURE_STORAGE_SAS.
    let empty_unrelated = mudroom_clean(&cwd, &home, &xdg)
        .env("AWS_ACCESS_KEY_ID", "")
        .env("MUDROOM_AZURE_TOKEN", "")
        .env("AZURE_STORAGE_SAS", secret_az_sas)
        .args(["doctor", "--json", &file_dir_uri])
        .output()
        .unwrap();
    assert!(
        empty_unrelated.status.success(),
        "{}",
        String::from_utf8_lossy(&empty_unrelated.stderr)
    );
    let euv: Value = serde_json::from_slice(&empty_unrelated.stdout).unwrap();
    assert_eq!(euv["ok"], true);
    let az_env = euv["env"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["provider"] == "azure")
        .unwrap();
    assert_eq!(az_env["status"], "configured");
    assert_eq!(az_env["auth_mode"], "sas");

    // 5. Cross-origin SFTP/SMB password isolation rejects distinct NAS origins.
    let sftp_cross = mudroom_clean(&cwd, &home, &xdg)
        .env("TEST_SFTP_PW", "pw-secret")
        .args([
            "doctor",
            "--json",
            "sftp://alice@nas1.invalid/a",
            "sftp://alice@nas2.invalid/b",
            "--sftp-password-env",
            "TEST_SFTP_PW",
        ])
        .output()
        .unwrap();
    assert!(!sftp_cross.status.success());
    let scv: Value = serde_json::from_slice(&sftp_cross.stdout).unwrap();
    assert_eq!(scv["ok"], false);
    assert!(
        scv["endpoints"][0]["error"]
            .as_str()
            .unwrap()
            .contains("distinct SFTP origins")
    );

    let smb_cross = mudroom_clean(&cwd, &home, &xdg)
        .env("TEST_SMB_PW", "pw-secret")
        .args([
            "doctor",
            "--json",
            "smb://alice@nas1.invalid/share/a",
            "smb://alice@nas2.invalid/share/b",
            "--smb-password-env",
            "TEST_SMB_PW",
        ])
        .output()
        .unwrap();
    assert!(!smb_cross.status.success());
    let smv: Value = serde_json::from_slice(&smb_cross.stdout).unwrap();
    assert_eq!(smv["ok"], false);
    assert!(
        smv["endpoints"][0]["error"]
            .as_str()
            .unwrap()
            .contains("distinct SMB origins")
    );

    stop.store(true, Ordering::Release);
    for h in [h_http, h_s3, h_gcs, h_az, h_gd, h_db, h_box, h_od] {
        h.join().unwrap();
    }
    assert!(
        mutations.lock().unwrap().is_empty(),
        "doctor performed mutations: {:?}",
        *mutations.lock().unwrap()
    );
}
