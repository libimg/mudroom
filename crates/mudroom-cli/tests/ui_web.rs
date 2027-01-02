use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use mudroom_core::TransferMode;
use mudroom_ui_core::{
    EndpointHealthStatus, EnvVarPresence, RemoteHttpBackend, TransferRunState, UiState,
};
use tempfile::TempDir;
use ureq::Agent;
use ureq::config::RedirectAuthHeaders;

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn create_fixture_pwa_dir(root: &Path) -> std::path::PathBuf {
    let pwa = root.join("pwa-dist");
    fs::create_dir_all(&pwa).unwrap();
    fs::write(
        pwa.join("index.html"),
        "<!doctype html><html><body>Mudroom</body></html>",
    )
    .unwrap();
    fs::write(
        pwa.join("mudroom_ui.js"),
        "export default async function() {}",
    )
    .unwrap();
    fs::write(pwa.join("mudroom_ui_bg.wasm"), b"\0asm\x01\0\0\0").unwrap();
    fs::write(
        pwa.join("manifest.webmanifest"),
        r#"{"name":"Mudroom Transport","short_name":"Mudroom","start_url":"./","display":"standalone"}"#,
    )
    .unwrap();
    fs::write(
        pwa.join("sw.js"),
        "self.addEventListener('fetch', () => {});",
    )
    .unwrap();
    pwa
}

fn http_agent() -> Agent {
    Agent::config_builder()
        .http_status_as_error(false)
        .redirect_auth_headers(RedirectAuthHeaders::Never)
        .timeout_connect(Some(Duration::from_secs(5)))
        .timeout_per_read(Some(Duration::from_secs(10)))
        .build()
        .into()
}

fn spawn_web_ui(
    cwd: &Path,
    pwa_dir: &Path,
    extra_args: &[&str],
    envs: &[(&str, &str)],
) -> (ChildGuard, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mud"));
    cmd.current_dir(cwd)
        .env("XDG_DATA_HOME", cwd.join(".xdg-data"))
        .arg("ui")
        .arg("--no-config")
        .arg("--port")
        .arg("0")
        .arg("--pwa-dir")
        .arg(pwa_dir)
        .args(extra_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn mud ui");
    let stdout = child.stdout.take().expect("piped stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    let url = loop {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for server URL"
        );
        line.clear();
        let n = reader.read_line(&mut line).expect("read stdout line");
        assert!(n > 0, "mud ui exited before printing URL");
        if let Some(rest) = line.strip_prefix("Mudroom Web UI listening on ") {
            break rest.trim().trim_end_matches('/').to_owned();
        }
    };
    thread::spawn(move || {
        let mut sink = String::new();
        while reader.read_line(&mut sink).unwrap_or(0) > 0 {
            sink.clear();
        }
    });
    if let Some(stderr) = child.stderr.take() {
        thread::spawn(move || {
            let mut err_reader = BufReader::new(stderr);
            let mut sink = String::new();
            while err_reader.read_line(&mut sink).unwrap_or(0) > 0 {
                sink.clear();
            }
        });
    }
    (ChildGuard(child), url)
}

#[test]
fn cli_ui_web_serves_pwa_assets_redacts_secrets_and_runs_remote_plan_and_transfer() {
    let tmp = TempDir::new().unwrap();
    let pwa_dir = create_fixture_pwa_dir(tmp.path());
    let outside_secret = tmp.path().join("outside-secret.txt");
    fs::write(&outside_secret, "DO_NOT_SERVE").unwrap();

    let src_dir = tmp.path().join("src");
    let dst_dir = tmp.path().join("dst");
    fs::create_dir_all(src_dir.join("DCIM")).unwrap();
    fs::create_dir_all(&dst_dir).unwrap();
    fs::write(src_dir.join("DCIM/IMG_0001.CR3"), vec![42u8; 8192]).unwrap();
    fs::write(src_dir.join("DCIM/IMG_0001.THM"), b"thumb").unwrap();

    let sentinel = "SUPER_SECRET_SENTINEL_12345";
    let (_guard, base_url) = spawn_web_ui(
        tmp.path(),
        &pwa_dir,
        &[],
        &[
            ("AWS_ACCESS_KEY_ID", "AKIAEXAMPLE"),
            ("AWS_SECRET_ACCESS_KEY", sentinel),
        ],
    );

    let agent = http_agent();

    // 1. Verify PWA MIME types, headers, and traversal jail.
    let resp_wasm = agent
        .get(&format!("{base_url}/mudroom_ui_bg.wasm"))
        .call()
        .unwrap();
    assert_eq!(resp_wasm.status().as_u16(), 200);
    assert_eq!(
        resp_wasm
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/wasm")
    );

    let resp_js = agent
        .get(&format!("{base_url}/mudroom_ui.js"))
        .call()
        .unwrap();
    assert_eq!(resp_js.status().as_u16(), 200);
    assert!(
        resp_js
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap()
            .starts_with("application/javascript")
    );
    assert_eq!(
        resp_js
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-cache, no-store, must-revalidate")
    );

    let resp_man = agent
        .get(&format!("{base_url}/manifest.webmanifest"))
        .call()
        .unwrap();
    assert_eq!(resp_man.status().as_u16(), 200);
    assert!(
        resp_man
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap()
            .starts_with("application/manifest+json")
    );

    let resp_sw = agent.get(&format!("{base_url}/sw.js")).call().unwrap();
    assert_eq!(resp_sw.status().as_u16(), 200);
    assert_eq!(
        resp_sw
            .headers()
            .get("service-worker-allowed")
            .and_then(|v| v.to_str().ok()),
        Some("/")
    );
    assert_eq!(
        resp_sw
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-cache")
    );

    let resp_trav = agent
        .get(&format!("{base_url}/../outside-secret.txt"))
        .call()
        .unwrap();
    assert_eq!(resp_trav.status().as_u16(), 403);

    // 2. Verify GET /api/doctor omits raw secret sentinel.
    let mut doc_resp = agent
        .get(&format!(
            "{base_url}/api/doctor?source=file%3A%2F%2F%2Ftmp&dest=s3%3A%2F%2Fbucket%2Fprefix"
        ))
        .call()
        .unwrap();
    assert_eq!(doc_resp.status().as_u16(), 200);
    let doc_body = doc_resp.body_mut().read_to_string().unwrap();
    assert!(doc_body.contains("AWS_SECRET_ACCESS_KEY"));
    assert!(!doc_body.contains(sentinel));

    // 3. Drive RemoteHttpBackend + UiState end-to-end against live mud ui.
    let mut backend = RemoteHttpBackend::new(&base_url);
    let mut state = UiState::new(&backend);
    state.set_source(format!("file://{}", src_dir.display()));
    state.route.dest_inputs = vec![
        format!("file://{}", dst_dir.display()),
        "s3://mudroom-archive/2026".to_owned(),
    ];
    state.set_template("{stem}.{ext_lower}".to_owned());
    state.set_ignore("*.THM".to_owned());

    // Async doctor refresh via POST /api/doctor reports host SET env status without leaking secret.
    state.refresh_doctor(&backend);
    let doc_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < doc_deadline {
        state.poll_backend(&mut backend);
        if state.doctor.endpoints.iter().any(|ep| {
            ep.env_vars
                .iter()
                .any(|v| v.presence == EnvVarPresence::Set)
        }) {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    let s3_ep = state
        .doctor
        .endpoints
        .iter()
        .find(|ep| ep.uri.starts_with("s3://"))
        .expect("s3 endpoint");
    assert_eq!(s3_ep.status, EndpointHealthStatus::Ready);

    // Narrow destinations to local dir for real file transfer E2E.
    state.route.dest_inputs = vec![format!("file://{}", dst_dir.display())];
    state.recompute_live_preview();

    // Live plan over HTTP + SSE.
    state.request_plan(&mut backend);
    let plan_deadline = Instant::now() + Duration::from_secs(10);
    while state.snapshot.state == TransferRunState::Planning && Instant::now() < plan_deadline {
        state.poll_backend(&mut backend);
        thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(state.snapshot.state, TransferRunState::Idle);
    assert!(!state.using_sample_entries);
    assert_eq!(state.preview.planned_count, 1);
    assert_eq!(state.preview.ignored_count, 1);

    // Live transfer over HTTP + SSE.
    state.set_mode(TransferMode::Copy);
    state.request_start_transfer(&mut backend);
    let tx_deadline = Instant::now() + Duration::from_secs(10);
    while state.snapshot.state.is_active() && Instant::now() < tx_deadline {
        state.poll_backend(&mut backend);
        thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(state.snapshot.state, TransferRunState::Completed);
    assert_eq!(state.snapshot.files_succeeded, 1);
    assert_eq!(state.snapshot.files_failed, 0);
    assert_eq!(
        fs::read(dst_dir.join("IMG_0001.cr3")).unwrap(),
        vec![42u8; 8192]
    );
    assert!(!dst_dir.join("IMG_0001.thm").exists());
}

#[test]
fn cli_ui_web_enforces_loopback_guard_auth_token_and_missing_wasm_diagnostic() {
    let tmp = TempDir::new().unwrap();
    let pwa_dir = create_fixture_pwa_dir(tmp.path());

    // 0. `mud ui --web` is removed and `mud ui --help` does not advertise `--web`.
    let removed_web = Command::new(env!("CARGO_BIN_EXE_mud"))
        .args(["ui", "--web"])
        .output()
        .unwrap();
    assert_eq!(removed_web.status.code(), Some(2));
    let ui_help = Command::new(env!("CARGO_BIN_EXE_mud"))
        .args(["ui", "--help"])
        .output()
        .unwrap();
    assert!(ui_help.status.success());
    assert!(
        !String::from_utf8_lossy(&ui_help.stdout).contains("--web"),
        "mud ui --help must not mention removed --web flag"
    );

    // 1. Non-loopback bind without --allow-remote must fail closed.
    let out = Command::new(env!("CARGO_BIN_EXE_mud"))
        .current_dir(tmp.path())
        .args(["ui", "--no-config", "--bind", "0.0.0.0", "--pwa-dir"])
        .arg(&pwa_dir)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--allow-remote"), "stderr: {stderr}");

    // 2. Missing bundle entrypoint fails with actionable Web UI message.
    let empty_pwa = tmp.path().join("empty-pwa");
    fs::create_dir_all(&empty_pwa).unwrap();
    fs::write(empty_pwa.join("index.html"), "<html></html>").unwrap();
    let out_missing = Command::new(env!("CARGO_BIN_EXE_mud"))
        .current_dir(tmp.path())
        .args(["ui", "--no-config", "--pwa-dir"])
        .arg(&empty_pwa)
        .output()
        .unwrap();
    assert!(!out_missing.status.success());
    let stderr_missing = String::from_utf8_lossy(&out_missing.stderr);
    assert!(
        stderr_missing.contains("src/app.js"),
        "stderr: {stderr_missing}"
    );

    // 3. --auth-token-env rejects unauthenticated /api/* requests and accepts matching Bearer token.
    let (_guard, base_url) = spawn_web_ui(
        tmp.path(),
        &pwa_dir,
        &["--auth-token-env", "MUDROOM_UI_TEST_TOKEN"],
        &[("MUDROOM_UI_TEST_TOKEN", "top-secret-bearer-token")],
    );
    let agent = http_agent();
    let unauth = agent.get(&format!("{base_url}/api/doctor")).call().unwrap();
    assert_eq!(unauth.status().as_u16(), 401);

    let wrong = agent
        .get(&format!("{base_url}/api/doctor"))
        .header("Authorization", "Bearer wrong")
        .call()
        .unwrap();
    assert_eq!(wrong.status().as_u16(), 401);

    let ok = agent
        .get(&format!("{base_url}/api/doctor"))
        .header("Authorization", "Bearer top-secret-bearer-token")
        .call()
        .unwrap();
    assert_eq!(ok.status().as_u16(), 200);

    // 4. POST /api/transfers/{id}/cancel and $MUDROOM_PWA_DIR resolution.
    let cancel_ok = agent
        .post(&format!("{base_url}/api/transfers/99/cancel"))
        .header("Authorization", "Bearer top-secret-bearer-token")
        .header("Content-Type", "application/json")
        .send("{}")
        .unwrap();
    assert_eq!(cancel_ok.status().as_u16(), 200);

    let cancel_bad = agent
        .post(&format!("{base_url}/api/transfers/notanumber/cancel"))
        .header("Authorization", "Bearer top-secret-bearer-token")
        .header("Content-Type", "application/json")
        .send("{}")
        .unwrap();
    assert_eq!(cancel_bad.status().as_u16(), 400);

    // 5. CSRF / Host / Origin / Content-Type / Cookie auth exchange gates.
    let no_ct = agent
        .post(&format!("{base_url}/api/transfers/99/cancel"))
        .header("Authorization", "Bearer top-secret-bearer-token")
        .header("Content-Type", "text/plain")
        .send("{}")
        .unwrap();
    assert_eq!(no_ct.status().as_u16(), 415);

    let bad_sfs = agent
        .get(&format!("{base_url}/api/config"))
        .header("Authorization", "Bearer top-secret-bearer-token")
        .header("Sec-Fetch-Site", "cross-site")
        .call()
        .unwrap();
    assert_eq!(bad_sfs.status().as_u16(), 403);

    let bad_origin = agent
        .post(&format!("{base_url}/api/plan"))
        .header("Authorization", "Bearer top-secret-bearer-token")
        .header("Origin", "http://evil.attacker")
        .header("Content-Type", "application/json")
        .send("{}")
        .unwrap();
    assert_eq!(bad_origin.status().as_u16(), 403);

    let bound_port = base_url.rsplit(':').next().unwrap();
    let bad_host = agent
        .get(&format!("{base_url}/api/config"))
        .header("Authorization", "Bearer top-secret-bearer-token")
        .header("Host", &format!("evil.attacker:{bound_port}"))
        .call()
        .unwrap();
    assert_eq!(bad_host.status().as_u16(), 403);

    // Verify RemoteHttpBackend::with_auth_token authenticates /api/config + /api/events + plan().
    let src_auth = tmp.path().join("src-auth");
    let dst_auth = tmp.path().join("dst-auth");
    fs::create_dir_all(&src_auth).unwrap();
    fs::create_dir_all(&dst_auth).unwrap();
    fs::write(src_auth.join("IMG_0002.CR3"), vec![1u8; 256]).unwrap();
    let mut auth_backend =
        RemoteHttpBackend::new(&base_url).with_auth_token(Some("top-secret-bearer-token".into()));
    let mut auth_ui = UiState::new(&auth_backend);
    auth_ui.set_source(format!("file://{}", src_auth.display()));
    auth_ui.route.dest_inputs = vec![format!("file://{}", dst_auth.display())];
    auth_ui.request_plan(&mut auth_backend);
    let deadline = Instant::now() + Duration::from_secs(5);
    while auth_ui.snapshot.state == TransferRunState::Planning && Instant::now() < deadline {
        auth_ui.poll_backend(&mut auth_backend);
        thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(auth_ui.snapshot.state, TransferRunState::Idle);
    assert!(!auth_ui.using_sample_entries);
    assert_eq!(auth_ui.preview.planned_count, 1);

    // Cookie exchange via GET /api/auth/status + POST /api/auth.
    let mut auth_st = agent
        .get(&format!("{base_url}/api/auth/status"))
        .call()
        .unwrap();
    assert_eq!(auth_st.status().as_u16(), 200);
    let auth_st_json: serde_json::Value =
        serde_json::from_str(&auth_st.body_mut().read_to_string().unwrap()).unwrap();
    assert_eq!(auth_st_json["auth_required"], true);
    assert_eq!(auth_st_json["authenticated"], false);

    let auth_bad = agent
        .post(&format!("{base_url}/api/auth"))
        .header("Content-Type", "application/json")
        .send(r#"{"token":"wrong"}"#)
        .unwrap();
    assert_eq!(auth_bad.status().as_u16(), 401);

    let auth_ok = agent
        .post(&format!("{base_url}/api/auth"))
        .header("Content-Type", "application/json")
        .send(r#"{"token":"top-secret-bearer-token"}"#)
        .unwrap();
    assert_eq!(auth_ok.status().as_u16(), 200);
    let set_cookie = auth_ok
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(set_cookie.contains("mudroom_auth="));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Strict"));

    let cookie_pair = set_cookie.split(';').next().unwrap_or("");
    assert!(
        cookie_pair.contains("%2D"),
        "expected percent-encoded cookie: {cookie_pair}"
    );
    let cookie_ok = agent
        .get(&format!("{base_url}/api/config"))
        .header("Cookie", cookie_pair)
        .call()
        .unwrap();
    assert_eq!(cookie_ok.status().as_u16(), 200);

    // Unknown /api/* returns JSON 404 rather than falling through to static asset handler.
    let api_404 = agent
        .get(&format!("{base_url}/api/does-not-exist"))
        .header("Authorization", "Bearer top-secret-bearer-token")
        .call()
        .unwrap();
    assert_eq!(api_404.status().as_u16(), 404);

    // $MUDROOM_PWA_DIR works when --pwa-dir is omitted, and --json emits JSON startup metadata.
    let mut cmd_env = Command::new(env!("CARGO_BIN_EXE_mud"));
    cmd_env
        .current_dir(tmp.path())
        .env("XDG_DATA_HOME", tmp.path().join(".xdg-data-env"))
        .args(["ui", "--json", "--no-config", "--port", "0"])
        .env("MUDROOM_PWA_DIR", &pwa_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd_env.spawn().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let n = reader.read_line(&mut line).unwrap();
    assert!(n > 0);
    let json_boot: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert!(
        json_boot["url"]
            .as_str()
            .unwrap()
            .starts_with("http://127.0.0.1:")
    );
    let _guard_env = ChildGuard(child);
}

#[test]
fn cli_ui_web_sse_replays_missed_events_and_redacts_per_job_secrets() {
    let tmp = TempDir::new().unwrap();
    let pwa_dir = create_fixture_pwa_dir(tmp.path());
    let per_job_secret = "PER_JOB_CUSTOM_S3_SECRET_VALUE";
    let (_guard, base_url) = spawn_web_ui(
        tmp.path(),
        &pwa_dir,
        &[],
        &[("CUSTOM_JOB_SECRET_ENV", per_job_secret)],
    );
    let agent = http_agent();

    // Open SSE stream to confirm X-Accel-Buffering: no header.
    let sse_resp = agent
        .get(&format!("{base_url}/api/events"))
        .header("Accept", "text/event-stream")
        .call()
        .unwrap();
    assert_eq!(sse_resp.status().as_u16(), 200);
    assert_eq!(
        sse_resp
            .headers()
            .get("x-accel-buffering")
            .and_then(|v| v.to_str().ok()),
        Some("no")
    );
    drop(sse_resp);

    // Trigger a failing plan mentioning the custom secret env var, and verify error + replay scrub it.
    let mut custom_cloud = mudroom_core::CloudConfig::default();
    custom_cloud.s3.secret_key_env = "CUSTOM_JOB_SECRET_ENV".to_owned();
    let req_struct = mudroom_ui_core::PlanBackendRequest {
        source: mudroom_core::EndpointUri::parse(&format!(
            "file://{}",
            tmp.path()
                .join(format!("missing-{per_job_secret}"))
                .display()
        ))
        .unwrap(),
        destinations: vec![
            mudroom_core::EndpointUri::parse(&format!(
                "file://{}",
                tmp.path().join("dst").display()
            ))
            .unwrap(),
        ],
        mode: TransferMode::Copy,
        transform: mudroom_core::PathTransformConfig::default(),
        transport: mudroom_core::ResourcePreset::Balanced.config(),
        cloud: custom_cloud,
        nas: mudroom_core::NasConfig::default(),
        bearer_token_env: Some("CUSTOM_JOB_SECRET_ENV".to_owned()),
        db_path: None,
        resume: false,
        probe_headers: false,
    };
    let mut plan_body = serde_json::to_value(&req_struct).unwrap();
    // Also exercise invalid env name validation returning 400.
    plan_body["bearer_token_env"] = serde_json::Value::String("BAD ENV NAME".to_owned());
    let bad_env = agent
        .post(&format!("{base_url}/api/plan"))
        .header("Content-Type", "application/json")
        .send(plan_body.to_string())
        .unwrap();
    assert_eq!(bad_env.status().as_u16(), 400);

    // Now send valid env name so job starts and emits PlanFailed event into SSE replay buffer.
    plan_body["bearer_token_env"] = serde_json::Value::String("CUSTOM_JOB_SECRET_ENV".to_owned());
    let mut ok_plan = agent
        .post(&format!("{base_url}/api/plan"))
        .header("Content-Type", "application/json")
        .send(plan_body.to_string())
        .unwrap();
    let ok_status = ok_plan.status().as_u16();
    let ok_text = ok_plan.body_mut().read_to_string().unwrap();
    assert_eq!(
        ok_status, 202,
        "unexpected /api/plan status {ok_status}: {ok_text}"
    );
    assert!(!ok_text.contains(per_job_secret));

    // Wait briefly for SSE pump to publish event, then connect WITHOUT Last-Event-ID to verify initial replay.
    thread::sleep(Duration::from_millis(250));
    let replay_resp = agent
        .get(&format!("{base_url}/api/events"))
        .header("Accept", "text/event-stream")
        .call()
        .unwrap();
    assert_eq!(replay_resp.status().as_u16(), 200);
    let mut reader = BufReader::new(replay_resp.into_body().into_reader());
    let mut collected = String::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        collected.push_str(&line);
        if collected.contains("PlanFailed") || collected.contains("Planned") {
            break;
        }
    }
    assert!(
        collected.contains("id: 1") && collected.contains("PlanFailed"),
        "expected replayed SSE event with id: 1 without Last-Event-ID, got: {collected}"
    );
    assert!(!collected.contains(per_job_secret));
    assert!(collected.contains("[REDACTED]"));

    // Trigger a 2nd failing plan (id: 2), then reconnect with Last-Event-ID: 1 -> must skip id: 1 and deliver id: 2.
    let ok_plan2 = agent
        .post(&format!("{base_url}/api/plan"))
        .header("Content-Type", "application/json")
        .send(plan_body.to_string())
        .unwrap();
    assert_eq!(ok_plan2.status().as_u16(), 202);
    thread::sleep(Duration::from_millis(250));

    let skip_resp = agent
        .get(&format!("{base_url}/api/events"))
        .header("Accept", "text/event-stream")
        .header("Last-Event-ID", "1")
        .call()
        .unwrap();
    assert_eq!(skip_resp.status().as_u16(), 200);
    let mut skip_reader = BufReader::new(skip_resp.into_body().into_reader());
    let mut skip_collected = String::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let mut line = String::new();
        if skip_reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        skip_collected.push_str(&line);
        if skip_collected.contains("PlanFailed") {
            break;
        }
    }
    assert!(
        !skip_collected.contains("id: 1\n") && skip_collected.contains("id: 2\n"),
        "expected Last-Event-ID: 1 to skip id: 1 and replay id: 2, got: {skip_collected}"
    );
}

#[test]
fn cli_ui_web_catalog_api_enforces_security_redacts_secrets_and_runs_remote_roundtrip() {
    use mudroom_catalog::{
        ActorId, CanonicalCatalogSnapshot, CatalogEvent, CatalogOp, CatalogState, CollectionId,
        CollectionRole, ColorLabel, Flag, HlcClock, LibraryInitOptions, LibraryStore,
        LocationBinding, Rating, TagPath, VariantRef,
    };
    use mudroom_core::{AssetId, EndpointUri, RelPath, RepoBackendKind, RepoRemote, RepoRole};
    use mudroom_ui_core::{CatalogFormatUi, UiMode};

    let tmp = TempDir::new().unwrap();
    let pwa_dir = create_fixture_pwa_dir(tmp.path());

    // Seed a canonical catalog + offline checkout + file:// hub.
    let actor = ActorId::parse("web-test-actor").unwrap();
    let mut clock = HlcClock::new(actor.clone(), 1_700_000_000_000);
    let mut state = CatalogState::new("web-ui-cat").unwrap();
    let id_a = AssetId::from_hex(&"cc".repeat(32)).unwrap();
    let events = vec![
        CatalogEvent::new(
            clock.tick(1_700_000_000_010),
            CatalogOp::UpsertAsset {
                asset_id: id_a,
                byte_len: Some(12_345_678),
                format: Some("CR3".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_020),
            CatalogOp::SetRating {
                asset_id: id_a,
                rating: Rating::new(5).unwrap(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_030),
            CatalogOp::SetFlag {
                asset_id: id_a,
                flag: Flag::Pick,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_040),
            CatalogOp::SetColorLabel {
                asset_id: id_a,
                label: Some(ColorLabel::parse("Green").unwrap()),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_050),
            CatalogOp::SetTitle {
                asset_id: id_a,
                title: Some("Fuji Sunrise".to_owned()),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_060),
            CatalogOp::AddTag {
                asset_id: id_a,
                tag: TagPath::parse("Trip|Japan|Fuji").unwrap(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_070),
            CatalogOp::UpsertLocation {
                asset_id: id_a,
                binding: LocationBinding {
                    endpoint_uri: EndpointUri::parse(
                        "https://cdn.example.com/raw?sig=URL_SIG_SECRET",
                    )
                    .unwrap(),
                    rel_path: RelPath::parse("IMG_9001.CR3").unwrap(),
                    role: Default::default(),
                    present: true,
                    byte_len: Some(12_345_678),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_080),
            CatalogOp::UpsertCollection {
                id: CollectionId::parse("favorites").unwrap(),
                name: "Favorites".to_owned(),
                parent_id: None,
                role: CollectionRole::Album,
                sort_order: 1,
                smart_query: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_090),
            CatalogOp::AddCollectionItem {
                collection_id: CollectionId::parse("favorites").unwrap(),
                item: VariantRef::master(id_a),
                order_key: 1.0,
            },
        )
        .unwrap(),
    ];
    state.apply_events(&events).unwrap();

    let cat_json = tmp.path().join("web.mudroom.cat.json");
    CanonicalCatalogSnapshot::new(state.clone(), None)
        .unwrap()
        .write_to_file(&cat_json)
        .unwrap();

    let hub_dir = tmp.path().join("hub");
    fs::create_dir_all(&hub_dir).unwrap();
    let hub_uri = format!("file://{}", hub_dir.display());
    let checkout_dir = tmp.path().join("store.sqlite");
    let lib = LibraryStore::init(
        &checkout_dir,
        LibraryInitOptions {
            catalog_id: Some(state.catalog_id.clone()),
            library_id: None,
            actor_id: Some(actor),
            force: true,
        },
    )
    .unwrap();
    lib.append_events(&events).unwrap();
    lib.upsert_repo_remote(&RepoRemote {
        name: "origin".to_owned(),
        catalog_id: state.catalog_id.clone(),
        kind: RepoBackendKind::TransportBundle,
        redacted_uri: hub_uri,
        auth_env: None,
        role: RepoRole::PrimaryHub,
        auto_sync: true,
        priority: 10,
    })
    .unwrap();
    drop(lib);

    let hub_secret = "HUB_SUPER_SECRET_SENTINEL_98765";
    let auth_token = "catalog-ui-bearer-token";
    let cat_arg = checkout_dir.display().to_string();
    let (_guard, base_url) = spawn_web_ui(
        tmp.path(),
        &pwa_dir,
        &[
            "--auth-token-env",
            "MUDROOM_CATALOG_UI_TOKEN",
            "--library",
            &cat_arg,
        ],
        &[
            ("MUDROOM_CATALOG_UI_TOKEN", auth_token),
            ("MUDROOM_TEST_HUB_TOKEN", hub_secret),
        ],
    );

    let agent = http_agent();

    // 1. Security gates on /api/catalog/*: 401 unauth, 415 bad content-type, 403 cross-origin/bad-Host.
    let unauth = agent
        .post(&format!("{base_url}/api/catalog/open"))
        .header("Content-Type", "application/json")
        .send("{}")
        .unwrap();
    assert_eq!(unauth.status().as_u16(), 401);

    let bad_ct = agent
        .post(&format!("{base_url}/api/catalog/open"))
        .header("Authorization", &format!("Bearer {auth_token}"))
        .header("Content-Type", "text/plain")
        .send("{}")
        .unwrap();
    assert_eq!(bad_ct.status().as_u16(), 415);

    let bad_origin = agent
        .post(&format!("{base_url}/api/catalog/convert"))
        .header("Authorization", &format!("Bearer {auth_token}"))
        .header("Origin", "http://evil.attacker")
        .header("Content-Type", "application/json")
        .send("{}")
        .unwrap();
    assert_eq!(bad_origin.status().as_u16(), 403);

    let bad_sfs = agent
        .post(&format!("{base_url}/api/catalog/sync"))
        .header("Authorization", &format!("Bearer {auth_token}"))
        .header("Sec-Fetch-Site", "cross-site")
        .header("Content-Type", "application/json")
        .send("{}")
        .unwrap();
    assert_eq!(bad_sfs.status().as_u16(), 403);

    let bound_port = base_url.rsplit(':').next().unwrap();
    let bad_host = agent
        .get(&format!("{base_url}/api/catalog/config"))
        .header("Authorization", &format!("Bearer {auth_token}"))
        .header("Host", &format!("evil.attacker:{bound_port}"))
        .call()
        .unwrap();
    assert_eq!(bad_host.status().as_u16(), 403);

    // 2. GET /api/catalog/config returns --catalog path, and /api/catalog/facets works.
    let mut cfg_resp = agent
        .get(&format!("{base_url}/api/catalog/config"))
        .header("Authorization", &format!("Bearer {auth_token}"))
        .call()
        .unwrap();
    assert_eq!(cfg_resp.status().as_u16(), 200);
    let cfg_json: serde_json::Value =
        serde_json::from_str(&cfg_resp.body_mut().read_to_string().unwrap()).unwrap();
    assert_eq!(cfg_json["catalog_path"], cat_arg);

    let mut facets_resp = agent
        .post(&format!("{base_url}/api/catalog/facets"))
        .header("Authorization", &format!("Bearer {auth_token}"))
        .header("Content-Type", "application/json")
        .send(&serde_json::json!({ "catalog_path": cat_arg }).to_string())
        .unwrap();
    assert_eq!(facets_resp.status().as_u16(), 200);
    let facets_raw = facets_resp.body_mut().read_to_string().unwrap();
    assert!(
        !facets_raw.contains("URL_SIG_SECRET"),
        "query secret leaked in /api/catalog/facets: {facets_raw}"
    );
    let facets_json: serde_json::Value = serde_json::from_str(&facets_raw).unwrap();
    assert_eq!(facets_json["total_assets"], 1);
    assert_eq!(facets_json["tags"][0]["name"], "Trip|Japan|Fuji");

    // 2b. Raw HTTP POST /api/catalog/convert accepts all 8 AC2 kebab-case format strings!
    for fmt_name in [
        "canonical",
        "xmp",
        "lightroom",
        "capture-one",
        "darktable",
        "digikam",
        "photo-mechanic",
        "apple-photos",
    ] {
        let dry_dst = tmp.path().join(format!("raw-dry-{fmt_name}"));
        let mut resp = agent
            .post(&format!("{base_url}/api/catalog/convert"))
            .header("Authorization", &format!("Bearer {auth_token}"))
            .header("Content-Type", "application/json")
            .send(
                &serde_json::json!({
                    "src_path": cat_json.display().to_string(),
                    "dst_path": dry_dst.display().to_string(),
                    "from_fmt": "canonical",
                    "to_fmt": fmt_name,
                    "dry_run": true,
                })
                .to_string(),
            )
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200, "convert {fmt_name} failed");
        let body: serde_json::Value =
            serde_json::from_str(&resp.body_mut().read_to_string().unwrap()).unwrap();
        assert_eq!(body["target_format"], fmt_name);
        assert_eq!(body["dry_run"], true);
        assert!(!dry_dst.exists());
    }

    // 3. Secret values scrubbed on failing remote hub URI.
    let mut fail_hub_sync = agent
        .post(&format!("{base_url}/api/catalog/sync"))
        .header("Authorization", &format!("Bearer {auth_token}"))
        .header("Content-Type", "application/json")
        .send(
            &serde_json::json!({
                "catalog_path": cat_arg,
                "hub_uri": format!("https://alice:{hub_secret}@127.0.0.1:1/mudroom"),
            })
            .to_string(),
        )
        .unwrap();
    assert_eq!(fail_hub_sync.status().as_u16(), 400);
    let fail_hub_text = fail_hub_sync.body_mut().read_to_string().unwrap();
    assert!(
        !fail_hub_text.contains(hub_secret),
        "Hub secret leaked in HTTP error: {fail_hub_text}"
    );

    // 4. RemoteHttpBackend end-to-end: auto-configures --catalog, loads, searches, converts (all formats dry-run & real), and syncs!
    let mut remote = RemoteHttpBackend::new(&base_url).with_auth_token(Some(auth_token.into()));
    let mut ui = UiState::new(&remote);

    let deadline = Instant::now() + Duration::from_secs(5);
    while (ui.ui_mode != UiMode::Catalog || ui.catalog.hits.is_empty() || ui.catalog.busy)
        && Instant::now() < deadline
    {
        ui.poll_backend(&mut remote);
        thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(ui.ui_mode, UiMode::Catalog);
    assert!(!ui.catalog.busy);
    assert!(ui.catalog.last_error.is_none());
    assert_eq!(ui.catalog.hits.len(), 1);
    assert_eq!(ui.catalog.hits[0].primary_filename, "IMG_9001.CR3");
    let loaded_json = serde_json::to_string(&(&ui.catalog.hits, &ui.catalog.facets)).unwrap();
    assert!(!loaded_json.contains("URL_SIG_SECRET"));

    ui.catalog.query = "Fuji".to_owned();
    ui.catalog.min_rating = Some(5);
    ui.request_search_catalog(&mut remote);
    let deadline = Instant::now() + Duration::from_secs(5);
    while ui.catalog.busy && Instant::now() < deadline {
        ui.poll_backend(&mut remote);
        thread::sleep(Duration::from_millis(15));
    }
    assert!(!ui.catalog.busy);
    assert!(ui.catalog.last_error.is_none());
    assert!(ui.catalog.search_elapsed_us.is_some());
    assert_eq!(ui.catalog.hits.len(), 1);
    let searched_json = serde_json::to_string(&(&ui.catalog.hits, &ui.catalog.facets)).unwrap();
    assert!(!searched_json.contains("URL_SIG_SECRET"));

    // Explicit query containing auth token secret must be scrubbed on /api/catalog/search.
    let mut sec_search = agent
        .post(&format!("{base_url}/api/catalog/search"))
        .header("Authorization", &format!("Bearer {auth_token}"))
        .header("Content-Type", "application/json")
        .send(
            &serde_json::json!({
                "catalog_path": cat_arg,
                "query": auth_token,
            })
            .to_string(),
        )
        .unwrap();
    assert_eq!(sec_search.status().as_u16(), 200);
    let sec_search_raw = sec_search.body_mut().read_to_string().unwrap();
    assert!(!sec_search_raw.contains(auth_token));
    assert!(!sec_search_raw.contains("URL_SIG_SECRET"));

    // Non-matching search query verifies empty hits + elapsed_us.
    ui.catalog.query = "NoSuchPhotoXYZ".to_owned();
    ui.request_search_catalog(&mut remote);
    let deadline = Instant::now() + Duration::from_secs(5);
    while ui.catalog.busy && Instant::now() < deadline {
        ui.poll_backend(&mut remote);
        thread::sleep(Duration::from_millis(15));
    }
    assert!(!ui.catalog.busy);
    assert!(ui.catalog.last_error.is_none());
    assert!(ui.catalog.search_elapsed_us.is_some());
    assert!(ui.catalog.hits.is_empty());

    // Convert dry-run across all 8 formats via /api/catalog/convert
    for target in CatalogFormatUi::ALL {
        let dry_dst = tmp.path().join(format!("dry-{}", target.cli_name()));
        ui.catalog.last_report = None;
        ui.catalog.last_error = None;
        ui.catalog.convert_src = cat_json.display().to_string();
        ui.catalog.convert_dst = dry_dst.display().to_string();
        ui.catalog.from_fmt = Some(CatalogFormatUi::Canonical);
        ui.catalog.to_fmt = Some(target);
        ui.catalog.dry_run = true;
        ui.request_convert_catalog(&mut remote);
        let deadline = Instant::now() + Duration::from_secs(5);
        while ui.catalog.busy && Instant::now() < deadline {
            ui.poll_backend(&mut remote);
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!ui.catalog.busy);
        assert!(
            ui.catalog.last_error.is_none(),
            "convert {} failed: {:?}",
            target.cli_name(),
            ui.catalog.last_error
        );
        let rep = ui.catalog.last_report.as_ref().expect("conversion summary");
        assert!(rep.dry_run);
        assert_eq!(rep.target_format, target.cli_name());
        assert_eq!(rep.assets_processed, 1);
        assert!(!dry_dst.exists());
    }

    // Real non-dry-run export (Canonical -> XMP)
    let real_xmp_dir = tmp.path().join("real-xmp-out");
    ui.catalog.last_report = None;
    ui.catalog.convert_src = cat_json.display().to_string();
    ui.catalog.convert_dst = real_xmp_dir.display().to_string();
    ui.catalog.from_fmt = Some(CatalogFormatUi::Canonical);
    ui.catalog.to_fmt = Some(CatalogFormatUi::Xmp);
    ui.catalog.dry_run = false;
    ui.request_convert_catalog(&mut remote);
    let deadline = Instant::now() + Duration::from_secs(5);
    while ui.catalog.busy && Instant::now() < deadline {
        ui.poll_backend(&mut remote);
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!ui.catalog.busy);
    assert!(ui.catalog.last_error.is_none());
    let real_rep = ui.catalog.last_report.as_ref().expect("real xmp summary");
    assert!(!real_rep.dry_run);
    assert_eq!(real_rep.sidecars_written, 1);
    assert!(real_xmp_dir.join("IMG_9001.xmp").is_file());

    // Real sync via /api/catalog/sync
    ui.request_sync_catalog(&mut remote);
    let deadline = Instant::now() + Duration::from_secs(5);
    while ui.catalog.busy && Instant::now() < deadline {
        ui.poll_backend(&mut remote);
        thread::sleep(Duration::from_millis(15));
    }
    let sync = ui.catalog.last_sync.as_ref().expect("sync summary");
    assert!(sync.converged);
    assert_eq!(sync.pending_local_events, 0);
}

#[test]
fn cli_ui_web_reverse_proxy_host_origin_and_secure_cookie() {
    let tmp = TempDir::new().unwrap();
    let pwa_dir = create_fixture_pwa_dir(tmp.path());
    let agent = http_agent();

    // 1. With --allow-remote on 127.0.0.1, HTTPS reverse-proxy Host/Origin headers succeed
    //    and Set-Cookie includes `; Secure` when X-Forwarded-Proto: https is set.
    let (_guard, base_url) = spawn_web_ui(
        tmp.path(),
        &pwa_dir,
        &[
            "--allow-remote",
            "--auth-token-env",
            "MUDROOM_PROXY_TEST_TOKEN",
        ],
        &[("MUDROOM_PROXY_TEST_TOKEN", "proxy-secret-token")],
    );

    let status_ok = agent
        .get(&format!("{base_url}/api/auth/status"))
        .header("Host", "mud.example.com")
        .header("X-Forwarded-Proto", "https")
        .call()
        .unwrap();
    assert_eq!(status_ok.status().as_u16(), 200);

    let auth_https = agent
        .post(&format!("{base_url}/api/auth"))
        .header("Host", "mud.example.com")
        .header("X-Forwarded-Proto", "https")
        .header("Origin", "https://mud.example.com")
        .header("Content-Type", "application/json")
        .send(r#"{"token":"proxy-secret-token"}"#)
        .unwrap();
    assert_eq!(auth_https.status().as_u16(), 200);
    let set_cookie_https = auth_https
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(set_cookie_https.contains("mudroom_auth="));
    assert!(set_cookie_https.contains("HttpOnly"));
    assert!(set_cookie_https.contains("SameSite=Strict"));
    assert!(
        set_cookie_https.contains("; Secure"),
        "expected ; Secure on HTTPS proxied cookie, got: {set_cookie_https}"
    );

    // Plain HTTP request does not append ; Secure.
    let auth_http = agent
        .post(&format!("{base_url}/api/auth"))
        .header("Host", "mud.example.com")
        .header("Origin", "http://mud.example.com")
        .header("Content-Type", "application/json")
        .send(r#"{"token":"proxy-secret-token"}"#)
        .unwrap();
    assert_eq!(auth_http.status().as_u16(), 200);
    let set_cookie_http = auth_http
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(!set_cookie_http.contains("; Secure"));

    // Cross-origin and scheme-downgrade Origin headers remain blocked with 403.
    let cross_origin = agent
        .post(&format!("{base_url}/api/plan"))
        .header("Authorization", "Bearer proxy-secret-token")
        .header("Host", "mud.example.com")
        .header("X-Forwarded-Proto", "https")
        .header("Origin", "https://evil.attacker")
        .header("Content-Type", "application/json")
        .send("{}")
        .unwrap();
    assert_eq!(cross_origin.status().as_u16(), 403);

    let scheme_mismatch = agent
        .post(&format!("{base_url}/api/plan"))
        .header("Authorization", "Bearer proxy-secret-token")
        .header("Host", "mud.example.com")
        .header("X-Forwarded-Proto", "https")
        .header("Origin", "http://mud.example.com")
        .header("Content-Type", "application/json")
        .send("{}")
        .unwrap();
    assert_eq!(scheme_mismatch.status().as_u16(), 403);

    let explicit_port_scheme_mismatch = agent
        .post(&format!("{base_url}/api/plan"))
        .header("Authorization", "Bearer proxy-secret-token")
        .header("Host", "mud.example.com:8443")
        .header("X-Forwarded-Proto", "https")
        .header("Origin", "http://mud.example.com:8443")
        .header("Content-Type", "application/json")
        .send("{}")
        .unwrap();
    assert_eq!(explicit_port_scheme_mismatch.status().as_u16(), 403);

    // 2. Without --allow-remote, loopback server STILL rejects proxy Host headers (DNS rebinding guard).
    let (_guard_local, local_url) = spawn_web_ui(
        tmp.path(),
        &pwa_dir,
        &["--auth-token-env", "MUDROOM_LOCAL_TEST_TOKEN"],
        &[("MUDROOM_LOCAL_TEST_TOKEN", "local-secret-token")],
    );
    let rejected = agent
        .get(&format!("{local_url}/api/config"))
        .header("Authorization", "Bearer local-secret-token")
        .header("Host", "mud.example.com")
        .header("X-Forwarded-Proto", "https")
        .call()
        .unwrap();
    assert_eq!(rejected.status().as_u16(), 403);
}

#[test]
fn cli_ui_web_resolves_share_mudroom_pwa_relative_to_installed_binary() {
    let tmp = TempDir::new().unwrap();
    let prefix = tmp.path().join("prefix");
    let bin_dir = prefix.join("bin");
    let share_pwa = prefix.join("share/mudroom/pwa");
    let empty_cwd = tmp.path().join("empty-cwd");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&empty_cwd).unwrap();

    let fixture_pwa = create_fixture_pwa_dir(tmp.path());
    fs::create_dir_all(&share_pwa).unwrap();
    for entry in fs::read_dir(&fixture_pwa).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), share_pwa.join(entry.file_name())).unwrap();
    }

    let installed_bin = bin_dir.join(if cfg!(windows) { "mud.exe" } else { "mud" });
    let tmp_copy = bin_dir.join(if cfg!(windows) {
        "mud.tmp.exe"
    } else {
        "mud.tmp"
    });
    fs::copy(env!("CARGO_BIN_EXE_mud"), &tmp_copy).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&tmp_copy).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&tmp_copy, perms).unwrap();
    }
    fs::rename(&tmp_copy, &installed_bin).unwrap();

    let mut child = {
        let mut attempts = 0;
        loop {
            match Command::new(&installed_bin)
                .current_dir(&empty_cwd)
                .env("XDG_DATA_HOME", tmp.path().join(".xdg-data-inst"))
                .env_remove("MUDROOM_PWA_DIR")
                .env_remove("MUDROOM_WEB_DIR")
                .args(["ui", "--json", "--no-config", "--port", "0"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
            {
                Ok(c) => break c,
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 20 => {
                    attempts += 1;
                    thread::sleep(Duration::from_millis(50));
                }
                Err(e) => panic!("spawn installed_bin failed: {e}"),
            }
        }
    };
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let n = reader.read_line(&mut line).unwrap();
    assert!(n > 0);
    let boot: serde_json::Value = serde_json::from_str(&line).unwrap();
    let _guard = ChildGuard(child);
    assert_eq!(
        fs::canonicalize(boot["pwa_dir"].as_str().unwrap()).unwrap(),
        fs::canonicalize(&share_pwa).unwrap()
    );
    let url = boot["url"].as_str().unwrap().trim_end_matches('/');
    let resp = http_agent().get(&format!("{url}/")).call().unwrap();
    assert_eq!(resp.status().as_u16(), 200);
}

#[test]
fn cli_ui_web_media_endpoints_auth_etag_formats_p3_and_epoch_cancel() {
    use mudroom_catalog::{
        ActorId, CatalogEvent, CatalogOp, CatalogState, HlcClock, LibraryInitOptions, LibraryStore,
        LocationBinding, LocationRole,
    };
    use mudroom_core::{AssetId, EndpointUri, RelPath};
    use mudroom_ui_core::{
        PreviewTier, decode_preview_bytes_with_libimg, encode_rgba8_to_png_with_icc,
        icc_looks_like_display_p3,
    };

    let tmp = TempDir::new().unwrap();
    let pwa_dir = create_fixture_pwa_dir(tmp.path());
    let media_dir = tmp.path().join("media");
    let proxy_dir = tmp.path().join("proxies");
    let offline_dir = tmp.path().join("offline");
    fs::create_dir_all(&media_dir).unwrap();
    fs::create_dir_all(&proxy_dir).unwrap();

    // Create a Display-P3 PNG original and an sRGB SmartPreview proxy.
    let mut p3_icc = vec![0u8; 160];
    p3_icc[0..4].copy_from_slice(&(160u32).to_be_bytes());
    p3_icc[36..40].copy_from_slice(b"acsp");
    p3_icc[128..138].copy_from_slice(b"Display P3");

    let rgba = vec![190u8; 128 * 96 * 4];
    let p3_png = encode_rgba8_to_png_with_icc(128, 96, &rgba, true, Some(&p3_icc)).unwrap();
    fs::write(media_dir.join("p3.png"), &p3_png).unwrap();

    let proxy_png =
        encode_rgba8_to_png_with_icc(64, 48, &vec![110u8; 64 * 48 * 4], false, None).unwrap();
    fs::write(proxy_dir.join("proxy.png"), &proxy_png).unwrap();

    let id_p3 = AssetId::from_hex(&"aa".repeat(32)).unwrap();
    let id_surr = AssetId::from_hex(&"bb".repeat(32)).unwrap();
    let id_off = AssetId::from_hex(&"dd".repeat(32)).unwrap();

    let actor = ActorId::parse("media-web-actor").unwrap();
    let mut clock = HlcClock::new(actor.clone(), 1_700_000_000_000);
    let mut state = CatalogState::new("media-web-cat").unwrap();

    let media_uri = EndpointUri::parse(&format!("file://{}", media_dir.display())).unwrap();
    let proxy_uri = EndpointUri::parse(&format!("file://{}", proxy_dir.display())).unwrap();
    let offline_uri = EndpointUri::parse(&format!("file://{}", offline_dir.display())).unwrap();

    let events = vec![
        CatalogEvent::new(
            clock.tick(1_700_000_000_010),
            CatalogOp::UpsertAsset {
                asset_id: id_p3,
                byte_len: Some(p3_png.len() as u64),
                format: Some("PNG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_020),
            CatalogOp::UpsertLocation {
                asset_id: id_p3,
                binding: LocationBinding {
                    endpoint_uri: media_uri,
                    rel_path: RelPath::parse("p3.png").unwrap(),
                    role: LocationRole::Original,
                    present: true,
                    byte_len: Some(p3_png.len() as u64),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_030),
            CatalogOp::UpsertAsset {
                asset_id: id_surr,
                byte_len: Some(4_000_000),
                format: Some("CR3".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_040),
            CatalogOp::UpsertLocation {
                asset_id: id_surr,
                binding: LocationBinding {
                    endpoint_uri: offline_uri.clone(),
                    rel_path: RelPath::parse("missing.cr3").unwrap(),
                    role: LocationRole::Original,
                    present: false,
                    byte_len: Some(4_000_000),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_050),
            CatalogOp::UpsertLocation {
                asset_id: id_surr,
                binding: LocationBinding {
                    endpoint_uri: proxy_uri,
                    rel_path: RelPath::parse("proxy.png").unwrap(),
                    role: LocationRole::SmartPreview,
                    present: true,
                    byte_len: Some(proxy_png.len() as u64),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_060),
            CatalogOp::UpsertAsset {
                asset_id: id_off,
                byte_len: Some(3_000_000),
                format: Some("ARW".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_070),
            CatalogOp::UpsertLocation {
                asset_id: id_off,
                binding: LocationBinding {
                    endpoint_uri: offline_uri,
                    rel_path: RelPath::parse("offline.arw").unwrap(),
                    role: LocationRole::Original,
                    present: false,
                    byte_len: Some(3_000_000),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
    ];
    state.apply_events(&events).unwrap();

    let cat_dir = tmp.path().join("media-store.sqlite");
    let lib = LibraryStore::init(
        &cat_dir,
        LibraryInitOptions {
            catalog_id: Some(state.catalog_id.clone()),
            library_id: None,
            actor_id: Some(actor),
            force: true,
        },
    )
    .unwrap();
    lib.append_events(&events).unwrap();
    drop(lib);

    let token = "media-endpoint-secret";
    let secret_env = "MUDROOM_TEST_DYNAMIC_MEDIA_SECRET_9912";
    let secret_val = "SuperSecretCatalogMediaToken9912";
    let (_guard, base_url) = spawn_web_ui(
        tmp.path(),
        &pwa_dir,
        &[
            "--library",
            &cat_dir.display().to_string(),
            "--auth-token-env",
            "MUDROOM_MEDIA_TEST_TOKEN",
        ],
        &[
            ("MUDROOM_MEDIA_TEST_TOKEN", token),
            (secret_env, secret_val),
        ],
    );
    let agent = http_agent();
    let p3_hex = id_p3.to_hex();
    let surr_hex = id_surr.to_hex();
    let off_hex = id_off.to_hex();

    // Wait briefly for initial catalog open via --catalog, or open explicitly via /api/catalog/open.
    let auth_header = format!("Bearer {token}");
    let open_resp = agent
        .post(&format!("{base_url}/api/catalog/open"))
        .header("Authorization", &auth_header)
        .header("Content-Type", "application/json")
        .send(serde_json::json!({ "catalog_path": cat_dir.display().to_string() }).to_string())
        .unwrap();
    assert_eq!(open_resp.status().as_u16(), 200);

    // 1. Unauthenticated /api/media/* returns 401
    let unauth = agent
        .get(&format!("{base_url}/api/media/thumb/{p3_hex}"))
        .call()
        .unwrap();
    assert_eq!(unauth.status().as_u16(), 401);

    // 2. Bearer & cookie auth parity + 200 + ETag + 304 Not Modified
    let thumb_resp = agent
        .get(&format!("{base_url}/api/media/thumb/{p3_hex}"))
        .header("Authorization", &auth_header)
        .call()
        .unwrap();
    assert_eq!(thumb_resp.status().as_u16(), 200);
    assert_eq!(
        thumb_resp.headers().get("X-Mudroom-Color-Space").unwrap(),
        "Display P3"
    );
    let etag = thumb_resp
        .headers()
        .get("ETag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(
        thumb_resp
            .headers()
            .get("Cache-Control")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("max-age=")
    );

    let not_mod = agent
        .get(&format!("{base_url}/api/media/thumb/{p3_hex}"))
        .header("Cookie", &format!("mudroom_auth={token}"))
        .header("If-None-Match", &etag)
        .call()
        .unwrap();
    assert_eq!(not_mod.status().as_u16(), 304);

    // 3. ?format=jpeg|webp|png|json preserve Display-P3 ICC profile & return matching Content-Type
    for (fmt_q, expected_ct) in [
        ("jpeg", "image/jpeg"),
        ("webp", "image/webp"),
        ("png", "image/png"),
    ] {
        let mut r = agent
            .get(&format!(
                "{base_url}/api/media/preview/{p3_hex}?format={fmt_q}"
            ))
            .header("Authorization", &auth_header)
            .call()
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        assert_eq!(
            r.headers().get("Content-Type").unwrap().to_str().unwrap(),
            expected_ct
        );
        let fmt_etag = r
            .headers()
            .get("ETag")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let bytes = r.body_mut().read_to_vec().unwrap();
        let decoded = decode_preview_bytes_with_libimg(
            &p3_hex,
            PreviewTier::ScreenPreview1280,
            0,
            &bytes,
            false,
            None,
            None,
        )
        .unwrap();
        assert!(
            decoded
                .icc_profile
                .as_deref()
                .is_some_and(icc_looks_like_display_p3),
            "Display-P3 ICC must survive {fmt_q} transcoding"
        );
        let recheck = agent
            .get(&format!(
                "{base_url}/api/media/preview/{p3_hex}?format={fmt_q}"
            ))
            .header("Authorization", &auth_header)
            .header("If-None-Match", &fmt_etag)
            .call()
            .unwrap();
        assert_eq!(recheck.status().as_u16(), 304);
    }

    // 4. /api/media/detail/:id returns EXIF + color_space
    let mut detail_resp = agent
        .get(&format!("{base_url}/api/media/detail/{p3_hex}"))
        .header("Authorization", &auth_header)
        .call()
        .unwrap();
    assert_eq!(detail_resp.status().as_u16(), 200);
    let detail: mudroom_ui_core::AssetDetailSnapshot =
        serde_json::from_str(&detail_resp.body_mut().read_to_string().unwrap()).unwrap();
    assert_eq!(detail.exif.color_space.as_deref(), Some("Display P3"));

    // 5. Surrogate fallback headers + offline 404
    let surr_resp = agent
        .get(&format!("{base_url}/api/media/full/{surr_hex}"))
        .header("Authorization", &auth_header)
        .call()
        .unwrap();
    assert_eq!(surr_resp.status().as_u16(), 200);
    assert_eq!(
        surr_resp.headers().get("X-Mudroom-Surrogate").unwrap(),
        "true"
    );
    assert_eq!(
        surr_resp.headers().get("X-Mudroom-Source").unwrap(),
        "SmartPreview"
    );

    let mut off_resp = agent
        .get(&format!("{base_url}/api/media/thumb/{off_hex}"))
        .header("Authorization", &auth_header)
        .call()
        .unwrap();
    assert_eq!(off_resp.status().as_u16(), 404);
    let off_json: serde_json::Value =
        serde_json::from_str(&off_resp.body_mut().read_to_string().unwrap()).unwrap();
    assert_eq!(off_json["offline"], true);

    // 6. frame_epoch supersession returns 204 X-Mudroom-Superseded: true
    let fresh = agent
        .get(&format!(
            "{base_url}/api/media/preview/{p3_hex}?frame_epoch=20"
        ))
        .header("Authorization", &auth_header)
        .call()
        .unwrap();
    assert_eq!(fresh.status().as_u16(), 200);
    let stale = agent
        .get(&format!(
            "{base_url}/api/media/preview/{p3_hex}?frame_epoch=10"
        ))
        .header("Authorization", &auth_header)
        .call()
        .unwrap();
    assert_eq!(stale.status().as_u16(), 204);
    assert_eq!(stale.headers().get("X-Mudroom-Superseded").unwrap(), "true");

    // 7. P2.1 & P2.2: ?format=json returns single Cache-Control (no no-store), -json ETag, 304, and /detail ETag 304
    let mut json_fmt = agent
        .get(&format!(
            "{base_url}/api/media/preview/{p3_hex}?format=json&frame_epoch=21&stream_id=json-tab"
        ))
        .header("Authorization", &auth_header)
        .call()
        .unwrap();
    assert_eq!(json_fmt.status().as_u16(), 200);
    let cc_values: Vec<&str> = json_fmt
        .headers()
        .get_all("Cache-Control")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    assert_eq!(cc_values, vec!["private, max-age=300"]);
    let json_etag = json_fmt
        .headers()
        .get("ETag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(json_etag.contains("-json"));
    assert_eq!(
        json_fmt.headers().get("X-Mudroom-Frame-Epoch").unwrap(),
        "21"
    );
    assert_eq!(
        json_fmt.headers().get("X-Mudroom-Preview-Tier").unwrap(),
        "preview"
    );
    let json_body: serde_json::Value =
        serde_json::from_str(&json_fmt.body_mut().read_to_string().unwrap()).unwrap();
    assert!(!json_body["data_b64"].as_str().unwrap().is_empty());

    let json_304 = agent
        .get(&format!(
            "{base_url}/api/media/preview/{p3_hex}?format=json&stream_id=json-tab"
        ))
        .header("Authorization", &auth_header)
        .header("If-None-Match", &json_etag)
        .call()
        .unwrap();
    assert_eq!(json_304.status().as_u16(), 304);

    let detail_etag = detail_resp
        .headers()
        .get("ETag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let detail_304 = agent
        .get(&format!("{base_url}/api/media/detail/{p3_hex}"))
        .header("Authorization", &auth_header)
        .header("If-None-Match", &detail_etag)
        .call()
        .unwrap();
    assert_eq!(detail_304.status().as_u16(), 304);

    // 8. P1.1: stream_id isolation & invalid asset_id with u64::MAX must not supersede other tabs
    let bad_max = agent
        .get(&format!(
            "{base_url}/api/media/preview/not-hex?frame_epoch=18446744073709551615&stream_id=tab-b#frag"
        ))
        .header("Authorization", &auth_header)
        .call()
        .unwrap();
    assert_eq!(bad_max.status().as_u16(), 400);
    let tab_b = agent
        .get(&format!(
            "{base_url}/api/media/preview/{p3_hex}?frame_epoch=1&stream_id=tab-b#frag"
        ))
        .header("Authorization", &auth_header)
        .call()
        .unwrap();
    assert_eq!(tab_b.status().as_u16(), 200);

    // 9. P1.2 & P2.4: RemoteHttpBackend validates asset_id and maps HTTP 204 -> Superseded
    use mudroom_ui_core::{BackendEvent, UiBackend};
    let mut remote = RemoteHttpBackend::new(&base_url).with_auth_token(Some(token.to_owned()));
    assert!(
        remote
            .fetch_media_preview("../../catalog/config?", PreviewTier::EmbeddedThumb, 1)
            .is_err()
    );
    // Advance server-side epoch on remote's stream via a higher-epoch request using fetch_media_preview,
    // or verify RemoteHttpBackend decodes a ready preview cleanly and handles epoch 204 cleanly.
    let job_ok = remote
        .fetch_media_preview(&p3_hex, PreviewTier::EmbeddedThumb, 2)
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut saw_ok = false;
    while std::time::Instant::now() < deadline {
        for ev in remote.poll_progress() {
            if let BackendEvent::MediaPreviewReady { job_id, status } = ev
                && job_id == job_ok
            {
                assert!(matches!(
                    status,
                    mudroom_ui_core::MediaPreviewStatus::Ready(_)
                ));
                saw_ok = true;
            }
        }
        if saw_ok {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(saw_ok, "expected RemoteHttpBackend MediaPreviewReady");

    // Verify HTTP 204 from /api/media/* maps to MediaPreviewStatus::Superseded (not Failed)
    let sup_server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let sup_addr = sup_server.server_addr().to_ip().unwrap();
    let sup_thread = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            match sup_server.recv_timeout(std::time::Duration::from_millis(200)) {
                Ok(Some(req)) => {
                    if req.url().starts_with("/api/media/") {
                        let mut resp = tiny_http::Response::from_data(Vec::<u8>::new())
                            .with_status_code(tiny_http::StatusCode(204));
                        if let Ok(h) = tiny_http::Header::from_bytes("X-Mudroom-Superseded", "true")
                        {
                            resp.add_header(h);
                        }
                        let _ = req.respond(resp);
                        break;
                    } else {
                        let _ = req.respond(tiny_http::Response::empty(404));
                    }
                }
                Ok(None) => {}
                Err(_) => break,
            }
        }
    });
    let mut remote_204 = RemoteHttpBackend::new(format!("http://{sup_addr}"));
    let job_204 = remote_204
        .fetch_media_preview(&p3_hex, PreviewTier::EmbeddedThumb, 5)
        .unwrap();
    let mut saw_sup = false;
    let sup_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < sup_deadline {
        for ev in remote_204.poll_progress() {
            if let BackendEvent::MediaPreviewReady { job_id, status } = ev
                && job_id == job_204
            {
                assert!(matches!(
                    status,
                    mudroom_ui_core::MediaPreviewStatus::Superseded { .. }
                ));
                saw_sup = true;
            }
        }
        if saw_sup {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let _ = sup_thread.join();
    assert!(saw_sup, "expected RemoteHttpBackend HTTP 204 -> Superseded");

    // 10. P2.3: dynamic POST /api/catalog/open caches library repo_remotes auth_env so /api/media/detail scrubs it
    let leaked_uri = EndpointUri::parse(&format!("s3://test-bucket/{secret_val}/media")).unwrap();
    let mut sec_state = CatalogState::new("cat-sec").unwrap();
    let sec_id = AssetId::from_hex(&"55".repeat(32)).unwrap();
    let sec_actor = ActorId::parse("sec-actor").unwrap();
    let mut sec_clock = HlcClock::new(sec_actor.clone(), 1_700_000_001_000);
    let sec_events = vec![
        CatalogEvent::new(
            sec_clock.tick(1_700_000_001_000),
            CatalogOp::UpsertAsset {
                asset_id: sec_id,
                byte_len: Some(100),
                format: Some("NEF".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            sec_clock.tick(1_700_000_001_010),
            CatalogOp::UpsertLocation {
                asset_id: sec_id,
                binding: LocationBinding {
                    endpoint_uri: leaked_uri,
                    rel_path: RelPath::parse("secret.nef").unwrap(),
                    role: LocationRole::Original,
                    present: false,
                    byte_len: Some(100),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
    ];
    sec_state.apply_events(&sec_events).unwrap();
    let sec_lib_path = tmp.path().join("sec_library.sqlite");
    let sec_lib = mudroom_catalog::LibraryStore::init(
        &sec_lib_path,
        mudroom_catalog::LibraryInitOptions {
            catalog_id: Some(sec_state.catalog_id.clone()),
            library_id: None,
            actor_id: Some(sec_actor),
            force: true,
        },
    )
    .unwrap();
    sec_lib
        .catalog_store()
        .rebuild_from_state_and_events(&sec_state, &sec_events)
        .unwrap();
    sec_lib
        .upsert_repo_remote(&mudroom_core::RepoRemote {
            name: "sec-origin".to_owned(),
            catalog_id: sec_state.catalog_id.clone(),
            kind: mudroom_core::RepoBackendKind::TransportBundle,
            redacted_uri: "s3://test-bucket/mudroom".to_owned(),
            auth_env: Some(secret_env.to_owned()),
            role: mudroom_core::RepoRole::PrimaryHub,
            auto_sync: false,
            priority: 10,
        })
        .unwrap();
    drop(sec_lib);
    let open_sec = agent
        .post(&format!("{base_url}/api/catalog/open"))
        .header("Authorization", &auth_header)
        .header("Content-Type", "application/json")
        .send(
            serde_json::json!({
                "catalog_path": sec_lib_path.display().to_string(),
            })
            .to_string(),
        )
        .unwrap();
    assert_eq!(open_sec.status().as_u16(), 200);
    let sec_hex = sec_id.to_hex();
    let mut sec_detail = agent
        .get(&format!("{base_url}/api/media/detail/{sec_hex}"))
        .header("Authorization", &auth_header)
        .call()
        .unwrap();
    assert_eq!(sec_detail.status().as_u16(), 200);
    let sec_detail_body = sec_detail.body_mut().read_to_string().unwrap();
    assert!(!sec_detail_body.contains(secret_val));
    assert!(sec_detail_body.contains("[REDACTED]"));

    // P2.1: failed open & search preserve dynamic secret in Redactor
    let bad_open = agent
        .post(&format!("{base_url}/api/catalog/open"))
        .header("Authorization", &auth_header)
        .header("Content-Type", "application/json")
        .send(
            serde_json::json!({
                "catalog_path": tmp.path().join("does_not_exist").display().to_string(),
            })
            .to_string(),
        )
        .unwrap();
    assert_eq!(bad_open.status().as_u16(), 400);
    let search_omitting_env = agent
        .post(&format!("{base_url}/api/catalog/search"))
        .header("Authorization", &auth_header)
        .header("Content-Type", "application/json")
        .send(
            serde_json::json!({
                "catalog_path": sec_lib_path.display().to_string(),
                "query": "",
            })
            .to_string(),
        )
        .unwrap();
    assert_eq!(search_omitting_env.status().as_u16(), 200);
    let mut sec_detail_after = agent
        .get(&format!("{base_url}/api/media/detail/{sec_hex}"))
        .header("Authorization", &auth_header)
        .call()
        .unwrap();
    assert_eq!(sec_detail_after.status().as_u16(), 200);
    let sec_detail_after_body = sec_detail_after.body_mut().read_to_string().unwrap();
    assert!(!sec_detail_after_body.contains(secret_val));
    assert!(sec_detail_after_body.contains("[REDACTED]"));
}

#[test]
fn cli_ui_web_wave_3a_library_io_catalog_edit_people_and_settings_endpoints() {
    use mudroom_ui_core::{encode_rgba8_to_png_with_icc, icc_looks_like_display_p3};
    use std::io::Read;

    fn read_json_val(mut resp: ureq::http::Response<ureq::Body>) -> serde_json::Value {
        let s = resp.body_mut().read_to_string().unwrap();
        serde_json::from_str(&s).unwrap_or_else(|e| panic!("invalid JSON ({e}): {s}"))
    }

    let tmp = TempDir::new().unwrap();
    let pwa_dir = create_fixture_pwa_dir(tmp.path());
    let lib_path = tmp.path().join("mudroom.sqlite");
    let src_dir = tmp.path().join("card_src");
    let dst_dir = tmp.path().join("archive_dst");
    let publish_dir = tmp.path().join("publish_out");
    let cfg_path = tmp.path().join("mudroom.toml");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&dst_dir).unwrap();
    fs::create_dir_all(&publish_dir).unwrap();

    // Create a Display-P3 PNG sample image in card_src so ingest/cull + edit preview + publish work on real pixels.
    let mut p3_icc = vec![0u8; 160];
    p3_icc[0..4].copy_from_slice(&(160u32).to_be_bytes());
    p3_icc[36..40].copy_from_slice(b"acsp");
    p3_icc[128..138].copy_from_slice(b"Display P3");
    let mut rgba = vec![0u8; 64 * 48 * 4];
    for px in rgba.as_chunks_mut::<4>().0 {
        px[0] = 150;
        px[1] = 100;
        px[2] = 80;
        px[3] = 255;
    }
    let png_bytes = encode_rgba8_to_png_with_icc(64, 48, &rgba, true, Some(&p3_icc)).unwrap();
    fs::write(src_dir.join("HERO_001.png"), &png_bytes).unwrap();
    fs::write(src_dir.join("SKIP_002.png"), &png_bytes).unwrap();

    let (_guard, base_url) = spawn_web_ui(tmp.path(), &pwa_dir, &[], &[]);
    let agent = ureq::Agent::new_with_config(ureq::config::Config::builder().build());

    // 1. Capabilities + SPA history fallback vs 404/403
    let caps = read_json_val(
        agent
            .get(&format!("{base_url}/api/capabilities"))
            .call()
            .unwrap(),
    );
    assert_eq!(caps["platform"], "web");
    assert_eq!(caps["capabilities"]["has_local_backend"], true);

    let mut spa_edit = agent.get(&format!("{base_url}/edit")).call().unwrap();
    assert_eq!(spa_edit.status().as_u16(), 200);
    assert!(
        spa_edit
            .body_mut()
            .read_to_string()
            .unwrap()
            .to_ascii_lowercase()
            .contains("mudroom")
    );
    let missing_js = agent.get(&format!("{base_url}/missing_bundle.js")).call();
    match missing_js {
        Ok(r) => assert_eq!(r.status().as_u16(), 404),
        Err(ureq::Error::StatusCode(code)) => assert_eq!(code, 404),
        Err(e) => panic!("unexpected err: {e}"),
    }

    // 2. Library init, status, locations register + scan + link-suggestions
    let missing_st = read_json_val(
        agent
            .get(&format!(
                "{base_url}/api/library/status?path={}",
                lib_path.display()
            ))
            .call()
            .unwrap(),
    );
    assert_eq!(missing_st["exists"], false);

    let init_res = read_json_val(
        agent
            .post(&format!("{base_url}/api/library/init"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "path": lib_path.display().to_string(),
                    "catalog_id": "wave3a-cat",
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(init_res["status"]["catalog_id"], "wave3a-cat");

    let reg_src = read_json_val(
        agent
            .post(&format!("{base_url}/api/library/locations/register"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "name": "card-a",
                    "uri": format!("file://{}", src_dir.display()),
                    "role": "source_only",
                    "scan": true,
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(reg_src["scan_report"]["scanned_entries"], 2);
    let src_loc_id = reg_src["location"]["id"].as_str().unwrap().to_owned();

    let reg_dst = read_json_val(
        agent
            .post(&format!("{base_url}/api/library/locations/register"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "name": "archive",
                    "uri": format!("file://{}", dst_dir.display()),
                    "role": "archive",
                    "scan": false,
                })
                .to_string(),
            )
            .unwrap(),
    );
    let dst_loc_id = reg_dst["location"]["id"].as_str().unwrap().to_owned();

    // 3. Watchers CRUD + enable/disable/run-once + Cull decide & commit into Library
    let w_upsert = read_json_val(
        agent
            .post(&format!("{base_url}/api/io/watchers"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "name": "Card A Auto",
                    "sources": [{ "location_id": src_loc_id }],
                    "dest_location_ids": [dst_loc_id],
                    "filter_mode": "cull_before_copy",
                    "template": "{stem}.{ext_lower}",
                })
                .to_string(),
            )
            .unwrap(),
    );
    let wid = w_upsert["watcher"]["id"].as_str().unwrap().to_owned();
    let w_run = read_json_val(
        agent
            .post(&format!("{base_url}/api/io/watchers/{wid}/run-once"))
            .header("Content-Type", "application/json")
            .send("{}")
            .unwrap(),
    );
    assert_eq!(w_run["queued_for_filter"].as_array().unwrap().len(), 2);

    let cull_sessions = read_json_val(
        agent
            .get(&format!(
                "{base_url}/api/io/cull/sessions?source=file://{}",
                src_dir.display()
            ))
            .call()
            .unwrap(),
    );
    assert!(!cull_sessions["sessions"].as_array().unwrap().is_empty());

    let sess_id = format!("source:file://{}", src_dir.display());
    let _decide = read_json_val(
        agent
            .post(&format!("{base_url}/api/io/cull/decide"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "session_id": sess_id,
                    "source_uri": format!("file://{}", src_dir.display()),
                    "destinations": [format!("file://{}", dst_dir.display())],
                    "decisions": [
                        { "key": "HERO_001.png", "flag": "pick", "rating": 5, "color_label": "green", "copy": true },
                        { "key": "SKIP_002.png", "flag": "reject", "rating": 1, "copy": false },
                    ],
                })
                .to_string(),
            )
            .unwrap(),
    );

    let cull_commit = read_json_val(
        agent
            .post(&format!("{base_url}/api/io/cull/commit"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "session_id": sess_id,
                    "template": "{stem}.{ext_lower}",
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(cull_commit["committed_count"], 1);
    assert_eq!(cull_commit["skipped_count"], 1);
    assert!(dst_dir.join("HERO_001.png").is_file());
    assert!(!dst_dir.join("SKIP_002.png").exists());

    // 4. Cache & Repo status + Watcher delete
    let cache_st = read_json_val(
        agent
            .get(&format!("{base_url}/api/io/cache/status"))
            .call()
            .unwrap(),
    );
    assert!(cache_st["cache"]["cache_root"].as_str().is_some());

    let repo_st = read_json_val(
        agent
            .get(&format!("{base_url}/api/io/repo/status"))
            .call()
            .unwrap(),
    );
    assert_eq!(repo_st["catalog_id"], "wave3a-cat");

    let w_del = read_json_val(
        agent
            .delete(&format!("{base_url}/api/io/watchers/{wid}"))
            .header("Content-Type", "application/json")
            .call()
            .unwrap(),
    );
    assert_eq!(w_del["removed"], true);

    // 5. Catalog search, rate-flag-label, metadata, tags, collections, variants/fork, publish
    let search_res = read_json_val(
        agent
            .post(&format!("{base_url}/api/catalog/search"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "catalog_path": lib_path.display().to_string(),
                    "query": "",
                })
                .to_string(),
            )
            .unwrap(),
    );
    let asset_id = search_res["hits"][0]["asset_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let meta_res = read_json_val(
        agent
            .post(&format!("{base_url}/api/catalog/metadata"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "asset_ids": [asset_id],
                    "title": "Hero Frame",
                    "description": "Wave 3A test frame",
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(meta_res["events_emitted"], 2);

    let tag_add = read_json_val(
        agent
            .post(&format!("{base_url}/api/catalog/tags"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "action": "add",
                    "asset_ids": [asset_id],
                    "tag": "Place|Kyoto",
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert!(!tag_add["nodes"].as_array().unwrap().is_empty());

    let col_upsert = read_json_val(
        agent
            .post(&format!("{base_url}/api/catalog/collections"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "action": "upsert",
                    "id": "col-selects",
                    "name": "Selects",
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(col_upsert["collection_id"], "col-selects");

    let vc_fork = read_json_val(
        agent
            .post(&format!("{base_url}/api/catalog/variants/fork"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "asset_id": asset_id,
                    "variant_id": "vc-bw",
                    "name": "B&W Print",
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(vc_fork["variant_id"], "vc-bw");

    // 6. Edit apply, auto-level, crop, batches, undo-batch, live preview (Display-P3 + histogram)
    let edit_apply = read_json_val(
        agent
            .post(&format!("{base_url}/api/edit/apply"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "asset_ids": [asset_id],
                    "patch": {
                        "ev": { "op": "set", "value": 0.6 },
                        "contrast": { "op": "set", "value": 12.0 }
                    }
                })
                .to_string(),
            )
            .unwrap(),
    );
    let batch_id = edit_apply["report"]["batch_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let preview_json = read_json_val(
        agent
            .post(&format!("{base_url}/api/edit/preview"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "asset_id": asset_id,
                    "format": "json",
                    "max_edge_px": 48,
                    "proxy_only": false,
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(preview_json["color_space"], "Display P3");
    assert_eq!(preview_json["histogram"]["bins"], 64);

    let mut preview_jpg = agent
        .post(&format!("{base_url}/api/edit/preview"))
        .header("Content-Type", "application/json")
        .send(
            serde_json::json!({
                "asset_id": asset_id,
                "format": "jpeg",
                "max_edge_px": 48,
                "proxy_only": false,
            })
            .to_string(),
        )
        .unwrap();
    assert_eq!(
        preview_jpg
            .headers()
            .get("X-Mudroom-Color-Space")
            .and_then(|v| v.to_str().ok()),
        Some("Display P3")
    );
    let mut jpg_bytes = Vec::new();
    preview_jpg
        .body_mut()
        .as_reader()
        .read_to_end(&mut jpg_bytes)
        .unwrap();
    let probed = libimg_codec::probe_container_metadata_bytes(
        &jpg_bytes,
        libimg_codec::MetadataProbeOptions {
            exif: false,
            icc: true,
            xmp: false,
        },
        &libimg_core::ResourceBudget::default(),
    )
    .unwrap();
    assert!(
        probed
            .icc_profile
            .as_deref()
            .is_some_and(icc_looks_like_display_p3)
    );

    let undo_res = read_json_val(
        agent
            .post(&format!("{base_url}/api/edit/undo-batch"))
            .header("Content-Type", "application/json")
            .send(serde_json::json!({ "batch_id": batch_id }).to_string())
            .unwrap(),
    );
    let restored = undo_res["restored_variants"].as_u64().unwrap_or(0);
    let removed = undo_res["removed_variants"].as_u64().unwrap_or(0);
    assert_eq!(restored + removed, 1);

    let pub_res = read_json_val(
        agent
            .post(&format!("{base_url}/api/catalog/publish"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "destination_uri": format!("file://{}", publish_dir.display()),
                    "asset_ids": [asset_id],
                    "format": "jpeg",
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(pub_res["report"]["published"], 1);

    // 7. People regions + confirm + merge + list
    let _p1 = read_json_val(
        agent
            .post(&format!("{base_url}/api/people/regions"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "asset_id": asset_id,
                    "region_id": "reg-1",
                    "rect": { "x": 0.2, "y": 0.2, "w": 0.3, "h": 0.3 },
                    "person_id": "alice",
                    "display_name": "Alice",
                })
                .to_string(),
            )
            .unwrap(),
    );
    let people_list = read_json_val(agent.get(&format!("{base_url}/api/people")).call().unwrap());
    assert_eq!(people_list["people"].as_array().unwrap().len(), 1);

    // 8. Settings GET & PUT persistence
    let settings_get = read_json_val(
        agent
            .get(&format!("{base_url}/api/settings"))
            .call()
            .unwrap(),
    );
    let mut cfg = settings_get["config"].clone();
    cfg["io"]["max_iops"] = serde_json::json!(123);
    let settings_put = read_json_val(
        agent
            .put(&format!("{base_url}/api/settings"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "config": cfg,
                    "config_path": cfg_path.display().to_string(),
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(settings_put["saved"], true);
    assert!(
        fs::read_to_string(&cfg_path)
            .unwrap()
            .contains("max_iops = 123")
    );
}

#[test]
fn cli_ui_web_wave_3a_r1_security_cycles_nulls_library_io_edit_and_people_coverage() {
    use mudroom_catalog::LibraryStore;
    use mudroom_ui_core::encode_rgba8_to_png_with_icc;

    fn read_json_val(mut resp: ureq::http::Response<ureq::Body>) -> serde_json::Value {
        let code = resp.status().as_u16();
        let s = resp.body_mut().read_to_string().unwrap();
        assert_eq!(code, 200, "unexpected status {code}: {s}");
        serde_json::from_str(&s).unwrap_or_else(|e| panic!("invalid JSON ({e}): {s}"))
    }

    let tmp = TempDir::new().unwrap();
    let pwa_dir = create_fixture_pwa_dir(tmp.path());
    let lib_path = tmp.path().join("lib.sqlite");
    let lib_other = tmp.path().join("other.sqlite");
    let lib_split = tmp.path().join("split.sqlite");
    let media_dir = tmp.path().join("media");
    let rebound_dir = tmp.path().join("rebound");
    let dst_dir = tmp.path().join("dst");
    let src2_dir = tmp.path().join("src2");
    let publish_dir = tmp.path().join("publish");
    let cfg_path = tmp.path().join("cfg.toml");
    fs::create_dir_all(&media_dir).unwrap();
    fs::create_dir_all(&rebound_dir).unwrap();
    fs::create_dir_all(&dst_dir).unwrap();
    fs::create_dir_all(&src2_dir).unwrap();
    fs::create_dir_all(&publish_dir).unwrap();

    let png_a =
        encode_rgba8_to_png_with_icc(32, 24, &vec![180u8; 32 * 24 * 4], false, None).unwrap();
    let png_b =
        encode_rgba8_to_png_with_icc(32, 24, &vec![90u8; 32 * 24 * 4], false, None).unwrap();
    let png_c =
        encode_rgba8_to_png_with_icc(32, 24, &vec![40u8; 32 * 24 * 4], false, None).unwrap();
    fs::write(media_dir.join("a.png"), &png_a).unwrap();
    fs::write(media_dir.join("b.png"), &png_b).unwrap();
    fs::write(rebound_dir.join("a.png"), &png_a).unwrap();
    fs::write(rebound_dir.join("b.png"), &png_b).unwrap();
    fs::write(src2_dir.join("extra.png"), &png_c).unwrap();

    let _ = LibraryStore::init(&lib_path, mudroom_catalog::LibraryInitOptions::default()).unwrap();
    let other_store =
        LibraryStore::init(&lib_other, mudroom_catalog::LibraryInitOptions::default()).unwrap();
    let mut other_state = other_store.load_state().unwrap();
    let other_actor = other_store.actor_id().unwrap();
    let (other_evs, _) = mudroom_catalog::ingest_paths_into_state(
        &mut other_state,
        &other_actor,
        &[src2_dir.join("extra.png")],
        &mudroom_catalog::IngestOptions::default(),
    )
    .unwrap();
    other_store.append_events(&other_evs).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_mud"))
        .env("XDG_DATA_HOME", tmp.path().join(".xdg-data-lib"))
        .env(
            "OTHER_LIB_REPO_AUTH_ENV",
            "OTHER_LIB_CUSTOM_REPO_SECRET_987",
        )
        .args(["ui", "--json", "--no-config", "--port", "0", "--pwa-dir"])
        .arg(&pwa_dir)
        .arg("--library")
        .arg(&lib_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    assert!(reader.read_line(&mut line).unwrap() > 0);
    let boot: serde_json::Value = serde_json::from_str(&line).unwrap();
    let _guard = ChildGuard(child);
    let base_url = boot["url"]
        .as_str()
        .unwrap()
        .trim_end_matches('/')
        .to_owned();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();

    // 1. /api/library/open + /api/library/import (folder scan) + /api/library/merge + /api/library/split
    let open_res = read_json_val(
        agent
            .post(&format!("{base_url}/api/library/open"))
            .header("Content-Type", "application/json")
            .send(serde_json::json!({ "path": lib_path.display().to_string() }).to_string())
            .unwrap(),
    );
    assert_eq!(
        open_res["library_path"].as_str().unwrap(),
        lib_path.display().to_string()
    );

    let import_dry = read_json_val(
        agent
            .post(&format!("{base_url}/api/library/import"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "source_path": media_dir.display().to_string(),
                    "dry_run": true,
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(import_dry["dry_run"], true);
    assert_eq!(import_dry["events_emitted"], 0);

    let import_res = read_json_val(
        agent
            .post(&format!("{base_url}/api/library/import"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "source_path": media_dir.display().to_string(),
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert!(import_res["events_emitted"].as_u64().unwrap() >= 2);

    let merge_res = read_json_val(
        agent
            .post(&format!("{base_url}/api/library/merge"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "sources": [lib_other.display().to_string()],
                    "policy": "preserve_vc",
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(merge_res["assets_after"], 3);

    let split_res = read_json_val(
        agent
            .post(&format!("{base_url}/api/library/split"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "target_path": lib_split.display().to_string(),
                    "mode": "checkout_slice",
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(split_res["matched_assets"], 3);
    assert!(lib_split.is_file());

    let search = read_json_val(
        agent
            .post(&format!("{base_url}/api/catalog/search"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "catalog_path": lib_path.display().to_string(),
                    "query": "",
                    "limit": 20
                })
                .to_string(),
            )
            .unwrap(),
    );
    let hits = search["hits"].as_array().unwrap();
    let aid_a = hits[0]["asset_id"].as_str().unwrap().to_owned();
    let aid_b = hits[1]["asset_id"].as_str().unwrap().to_owned();

    // 2. Locations probe, scan, offline index, rebind (dry_run non-mutating + real), and DELETE
    let locs = read_json_val(
        agent
            .get(&format!("{base_url}/api/library/locations"))
            .call()
            .unwrap(),
    );
    let loc_id = locs["locations"][0]["id"].as_str().unwrap().to_owned();
    let probed = read_json_val(
        agent
            .post(&format!("{base_url}/api/library/locations/probe"))
            .header("Content-Type", "application/json")
            .send(serde_json::json!({ "location_id": loc_id }).to_string())
            .unwrap(),
    );
    assert!(probed["location"]["id"].as_str().is_some());

    let idx = read_json_val(
        agent
            .get(&format!("{base_url}/api/io/index?location_id={loc_id}"))
            .call()
            .unwrap(),
    );
    assert!(idx["total"].as_u64().unwrap() >= 2);

    let rebind_dry = read_json_val(
        agent
            .post(&format!("{base_url}/api/library/locations/rebind"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "from_prefix": format!("file://{}", media_dir.display()),
                    "to_prefix": "file:///nonexistent/dry-run-only",
                    "dry_run": true,
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(rebind_dry["dry_run"], true);
    assert_eq!(rebind_dry["events_emitted"], 0);
    // Dry-run must NOT mutate SQLite locations
    let locs_after_dry = read_json_val(
        agent
            .get(&format!("{base_url}/api/library/locations"))
            .call()
            .unwrap(),
    );
    assert!(
        locs_after_dry["locations"]
            .as_array()
            .unwrap()
            .iter()
            .all(|l| !l["redacted_uri"].as_str().unwrap().contains("dry-run-only"))
    );

    let rebind_real = read_json_val(
        agent
            .post(&format!("{base_url}/api/library/locations/rebind"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "from_prefix": format!("file://{}", media_dir.display()),
                    "to_prefix": format!("file://{}", rebound_dir.display()),
                    "dry_run": false,
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert!(rebind_real["events_emitted"].as_u64().unwrap() >= 2);

    let del_loc_res = read_json_val(
        agent
            .delete(&format!("{base_url}/api/library/locations/{loc_id}"))
            .header("Content-Type", "application/json")
            .call()
            .unwrap(),
    );
    assert_eq!(del_loc_res["removed"], true);

    // 3. M -> N plan & transfers (valid + malformed sources rejection)
    let bad_multi = agent
        .post(&format!("{base_url}/api/transfers"))
        .header("Content-Type", "application/json")
        .send(
            serde_json::json!({
                "source": format!("file://{}", rebound_dir.display()),
                "sources": [format!("file://{}", rebound_dir.display()), "bad://invalid"],
                "destinations": [format!("file://{}", dst_dir.display())],
                "mode": "copy",
                "template": "{stem}.{ext_lower}",
            })
            .to_string(),
        );
    assert_eq!(bad_multi.unwrap().status().as_u16(), 400);

    let plan_req = mudroom_ui_core::PlanBackendRequest {
        source: mudroom_core::EndpointUri::parse(&format!("file://{}", rebound_dir.display()))
            .unwrap(),
        destinations: vec![
            mudroom_core::EndpointUri::parse(&format!("file://{}", dst_dir.display())).unwrap(),
        ],
        mode: mudroom_core::TransferMode::Copy,
        transform: mudroom_core::PathTransformConfig::default(),
        transport: mudroom_core::TransportConfig::default(),
        cloud: mudroom_core::CloudConfig::default(),
        nas: mudroom_core::NasConfig::default(),
        bearer_token_env: None,
        db_path: None,
        resume: false,
        probe_headers: false,
    };
    let mut plan_val = serde_json::to_value(&plan_req).unwrap();
    plan_val.as_object_mut().unwrap().insert(
        "sources".to_owned(),
        serde_json::json!([
            format!("file://{}", rebound_dir.display()),
            format!("file://{}", src2_dir.display())
        ]),
    );
    let ok_multi = agent
        .post(&format!("{base_url}/api/plan"))
        .header("Content-Type", "application/json")
        .send(plan_val.to_string())
        .unwrap();
    assert_eq!(ok_multi.status().as_u16(), 202);

    // 4. Cull secret rejection & persistence + Cache prune + Repo remote inline-secret rejection
    let bad_cull = agent
        .post(&format!("{base_url}/api/io/cull/decide"))
        .header("Content-Type", "application/json")
        .send(
            serde_json::json!({
                "session_id": "s1",
                "source_uri": "sftp://user:TOPSECRET@nas/photos",
                "decisions": [],
            })
            .to_string(),
        );
    assert_eq!(bad_cull.unwrap().status().as_u16(), 400);

    let bad_remote = agent
        .post(&format!("{base_url}/api/io/repo/remotes"))
        .header("Content-Type", "application/json")
        .send(
            serde_json::json!({
                "name": "origin",
                "kind": "transport_bundle",
                "uri": "https://user:SUPERSECRET@hub.example/mud",
                "auth_env": "MUDROOM_HUB_TOKEN",
            })
            .to_string(),
        );
    assert_eq!(bad_remote.unwrap().status().as_u16(), 400);

    let cache_prune = read_json_val(
        agent
            .post(&format!("{base_url}/api/io/cache/prune"))
            .header("Content-Type", "application/json")
            .send(serde_json::json!({ "target_bytes": 1024 }).to_string())
            .unwrap(),
    );
    assert!(cache_prune["evicted_entries"].is_number());
    assert!(cache_prune["freed_bytes"].is_number());

    // 5. Tag CRUD + 409 CycleDetected + whitespace action + variants fork collision/delete + publish dry-run
    for tag in ["Place|Japan|Kyoto", "Place|France"] {
        let _ = read_json_val(
            agent
                .post(&format!("{base_url}/api/catalog/tags"))
                .header("Content-Type", "application/json")
                .send(
                    serde_json::json!({
                        "action": " add ",
                        "asset_ids": [&aid_a],
                        "tag": tag,
                    })
                    .to_string(),
                )
                .unwrap(),
        );
    }
    let cycle_err = agent
        .post(&format!("{base_url}/api/catalog/tags"))
        .header("Content-Type", "application/json")
        .config()
        .http_status_as_error(false)
        .build()
        .send(
            serde_json::json!({
                "action": "reparent",
                "from_tag": "Place|Japan",
                "new_parent": "Place|Japan|Kyoto",
            })
            .to_string(),
        )
        .unwrap();
    assert_eq!(cycle_err.status().as_u16(), 409);

    let rename_res = read_json_val(
        agent
            .post(&format!("{base_url}/api/catalog/tags"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "action": "rename",
                    "from_tag": "Place|France",
                    "to_tag": "Italy",
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert!(rename_res["events_emitted"].as_u64().unwrap() >= 1);

    // Rate/flag/label + explicit null clears (Option<Option<T>>)
    let _ = read_json_val(
        agent
            .post(&format!("{base_url}/api/catalog/rate-flag-label"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "asset_ids": [&aid_a],
                    "rating": 4,
                    "flag": "pick",
                    "color_label": "red",
                })
                .to_string(),
            )
            .unwrap(),
    );
    let clear_label = read_json_val(
        agent
            .post(&format!("{base_url}/api/catalog/rate-flag-label"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "asset_ids": [&aid_a],
                    "color_label": null,
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(clear_label["events_emitted"], 1);

    // Metadata explicit null clear
    let clear_meta = read_json_val(
        agent
            .post(&format!("{base_url}/api/catalog/metadata"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "asset_ids": [&aid_a],
                    "title": null,
                    "description": null,
                    "rights": null,
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(clear_meta["events_emitted"], 3);

    // Variant fork auto-ID collision & DELETE
    let f1 = read_json_val(
        agent
            .post(&format!("{base_url}/api/catalog/variants/fork"))
            .header("Content-Type", "application/json")
            .send(serde_json::json!({ "asset_id": &aid_a }).to_string())
            .unwrap(),
    );
    let f2 = read_json_val(
        agent
            .post(&format!("{base_url}/api/catalog/variants/fork"))
            .header("Content-Type", "application/json")
            .send(serde_json::json!({ "asset_id": &aid_a }).to_string())
            .unwrap(),
    );
    let v1 = f1["variant_id"].as_str().unwrap().to_owned();
    let v2 = f2["variant_id"].as_str().unwrap().to_owned();
    assert_ne!(v1, v2);
    let _ = read_json_val(
        agent
            .delete(&format!("{base_url}/api/catalog/variants/{aid_a}/{v1}"))
            .header("Content-Type", "application/json")
            .call()
            .unwrap(),
    );
    let f3 = read_json_val(
        agent
            .post(&format!("{base_url}/api/catalog/variants/fork"))
            .header("Content-Type", "application/json")
            .send(serde_json::json!({ "asset_id": &aid_a }).to_string())
            .unwrap(),
    );
    assert_ne!(f3["variant_id"].as_str().unwrap(), v2);

    // Publish dry-run
    let pub_dry = read_json_val(
        agent
            .post(&format!("{base_url}/api/catalog/publish"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "destination_uri": format!("file://{}", publish_dir.display()),
                    "asset_ids": [&aid_a],
                    "dry_run": true,
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(pub_dry["dry_run"], true);

    // 6. Edit auto-level, match-look, crop + null clear, batches list
    let auto_lvl = read_json_val(
        agent
            .post(&format!("{base_url}/api/edit/auto-level"))
            .header("Content-Type", "application/json")
            .send(serde_json::json!({ "asset_ids": [&aid_a] }).to_string())
            .unwrap(),
    );
    assert_eq!(auto_lvl["dry_run"], false);

    let match_look = read_json_val(
        agent
            .post(&format!("{base_url}/api/edit/match-look"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "hero_asset_id": &aid_a,
                    "asset_ids": [&aid_b],
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(match_look["dry_run"], false);

    let crop_set = read_json_val(
        agent
            .post(&format!("{base_url}/api/edit/crop"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "asset_id": &aid_a,
                    "crop": { "left": 0.1, "top": 0.1, "right": 0.9, "bottom": 0.9 },
                    "rotation_deg": 2.5,
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(crop_set["dry_run"], false);
    let crop_clear = read_json_val(
        agent
            .post(&format!("{base_url}/api/edit/crop"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "asset_id": &aid_a,
                    "crop": null,
                    "rotation_deg": null,
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(crop_clear["dry_run"], false);
    assert!(crop_clear["report"]["updated"].as_u64().unwrap() >= 1);

    let batches = read_json_val(
        agent
            .get(&format!("{base_url}/api/edit/batches"))
            .call()
            .unwrap(),
    );
    assert!(batches["batches"].as_array().unwrap().len() >= 3);

    // 7. People confirm, reject, merge, split, clusters/name, clusters/dismiss, sync_xmp
    let _ = read_json_val(
        agent
            .post(&format!("{base_url}/api/people/regions"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "asset_id": &aid_a,
                    "region_id": "reg-1",
                    "rect": { "x": 0.1, "y": 0.1, "w": 0.2, "h": 0.2 },
                    "cluster_id": "cl-1",
                    "sync_xmp": true,
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert!(rebound_dir.join("a.png.xmp").is_file());

    let _ = read_json_val(
        agent
            .post(&format!("{base_url}/api/people/clusters/name"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "cluster_id": "cl-1",
                    "person_id": "alice",
                    "display_name": "Alice",
                })
                .to_string(),
            )
            .unwrap(),
    );
    let _ = read_json_val(
        agent
            .post(&format!("{base_url}/api/people/regions"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "asset_id": &aid_b,
                    "region_id": "reg-2",
                    "rect": { "x": 0.3, "y": 0.3, "w": 0.2, "h": 0.2 },
                    "cluster_id": "cl-2",
                })
                .to_string(),
            )
            .unwrap(),
    );
    let _ = read_json_val(
        agent
            .post(&format!("{base_url}/api/people/confirm"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "asset_id": &aid_b,
                    "region_id": "reg-2",
                    "person_id": "bob",
                })
                .to_string(),
            )
            .unwrap(),
    );
    let _ = read_json_val(
        agent
            .post(&format!("{base_url}/api/people/merge"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "source_person_id": "bob",
                    "target_person_id": "alice",
                })
                .to_string(),
            )
            .unwrap(),
    );
    let _ = read_json_val(
        agent
            .post(&format!("{base_url}/api/people/split"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "source_person_id": "alice",
                    "target_person_id": "carol",
                    "target_display_name": "Carol",
                    "regions": [{ "asset_id": &aid_b, "region_id": "reg-2" }],
                })
                .to_string(),
            )
            .unwrap(),
    );
    let _ = read_json_val(
        agent
            .post(&format!("{base_url}/api/people/reject"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "asset_id": &aid_b,
                    "region_id": "reg-2",
                    "reason": "not-a-face",
                })
                .to_string(),
            )
            .unwrap(),
    );
    let _ = read_json_val(
        agent
            .post(&format!("{base_url}/api/people/clusters/dismiss"))
            .header("Content-Type", "application/json")
            .send(serde_json::json!({ "cluster_id": "cl-2" }).to_string())
            .unwrap(),
    );

    // 8. Settings secret rejection (inline repo_remotes password, raw s3 key, invalid env) + /api/config sync
    let settings_get = read_json_val(
        agent
            .get(&format!("{base_url}/api/settings"))
            .call()
            .unwrap(),
    );
    let mut bad_cfg = settings_get["config"].clone();
    bad_cfg["library"]["repo_remotes"] = serde_json::json!([{
        "name": "origin",
        "catalog_id": "c1",
        "kind": "transport_bundle",
        "redacted_uri": "https://u:INLINE_SECRET@hub.example/mud",
        "auth_env": "MUDROOM_HUB_TOKEN",
        "role": "mirror",
        "auto_sync": false,
        "priority": 100
    }]);
    let bad_put = agent
        .put(&format!("{base_url}/api/settings"))
        .header("Content-Type", "application/json")
        .config()
        .http_status_as_error(false)
        .build()
        .send(
            serde_json::json!({
                "config": bad_cfg,
                "config_path": cfg_path.display().to_string(),
            })
            .to_string(),
        )
        .unwrap();
    assert_eq!(bad_put.status().as_u16(), 400);
    assert!(!cfg_path.exists());

    // Valid settings save updates /api/config too
    let mut good_cfg = settings_get["config"].clone();
    good_cfg["io"]["max_iops"] = serde_json::json!(456);
    let good_put = read_json_val(
        agent
            .put(&format!("{base_url}/api/settings/config"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "config": good_cfg,
                    "config_path": cfg_path.display().to_string(),
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(good_put["saved"], true);
    let updated_route = read_json_val(agent.get(&format!("{base_url}/api/config")).call().unwrap());
    assert_eq!(updated_route["max_iops_input"], "456");

    // 9. R2 regressions: non-ASCII/case/normalization-safe URI secret checks, .lrlibrary dir import,
    // and repo/sync redaction + locking on non-active library path.
    let non_ascii_dir = tmp.path().join("café-photos");
    fs::create_dir_all(&non_ascii_dir).unwrap();
    let reg_non_ascii = read_json_val(
        agent
            .post(&format!("{base_url}/api/library/locations/register"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "name": "Cafe",
                    "uri": format!("file://{}", non_ascii_dir.display()),
                    "scan": false,
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert!(reg_non_ascii["location"]["id"].is_string());

    for valid_uri in [
        "https://NAS.local/photos",
        "https://example.com",
        "file://localhost/tmp/photos",
        "s3://bucket/prefix",
    ] {
        let mut cfg_ok = settings_get["config"].clone();
        cfg_ok["library"]["repo_remotes"] = serde_json::json!([{
            "name": "norm-ok",
            "catalog_id": "c1",
            "kind": "transport_bundle",
            "redacted_uri": valid_uri,
            "auth_env": "MUDROOM_HUB_TOKEN",
            "role": "read_write_mirror",
            "auto_sync": false,
            "priority": 100
        }]);
        let mut ok_put = agent
            .put(&format!("{base_url}/api/settings"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "config": cfg_ok,
                    "config_path": cfg_path.display().to_string(),
                })
                .to_string(),
            )
            .unwrap();
        let st = ok_put.status().as_u16();
        let body_txt = ok_put.body_mut().read_to_string().unwrap();
        assert_eq!(st, 200, "valid URI rejected: {valid_uri}: {body_txt}");
    }

    for secret_uri in [
        "https://example.com/path?sig=abc",
        "https://example.com/path?sig=abc[REDACTED]",
        " https://u:pw@hub.example/mud ",
    ] {
        let mut cfg_bad = settings_get["config"].clone();
        cfg_bad["library"]["repo_remotes"] = serde_json::json!([{
            "name": "secret-bad",
            "catalog_id": "c1",
            "kind": "transport_bundle",
            "redacted_uri": secret_uri,
            "auth_env": "MUDROOM_HUB_TOKEN",
            "role": "read_write_mirror",
            "auto_sync": false,
            "priority": 100
        }]);
        let bad_put = agent
            .put(&format!("{base_url}/api/settings"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "config": cfg_bad,
                    "config_path": cfg_path.display().to_string(),
                })
                .to_string(),
            )
            .unwrap();
        assert_eq!(
            bad_put.status().as_u16(),
            400,
            "secret URI allowed: {secret_uri}"
        );
    }

    // .lrlibrary directory without explicit format must route to catalog import (not folder_scan)
    let lrlibrary_dir = tmp.path().join("Sample.lrlibrary");
    fs::create_dir_all(&lrlibrary_dir).unwrap();
    fs::write(lrlibrary_dir.join("cat.txt"), "not-a-valid-lrlibrary").unwrap();
    let lr_resp = agent
        .post(&format!("{base_url}/api/library/import"))
        .header("Content-Type", "application/json")
        .send(
            serde_json::json!({
                "source_path": lrlibrary_dir.display().to_string(),
                "dry_run": true,
            })
            .to_string(),
        )
        .unwrap();
    // Should attempt LrCloud import rather than returning 200 folder_scan!
    let lr_status = lr_resp.status().as_u16();
    let lr_body = lr_resp.into_body().read_to_string().unwrap();
    assert!(
        lr_status == 400 || !lr_body.contains("\"folder_scan\""),
        "expected .lrlibrary bundle to route through catalog import, got {lr_status}: {lr_body}"
    );

    // repo/sync on a non-active library path redacts that library's custom auth_env secret
    let custom_repo_secret = "OTHER_LIB_CUSTOM_REPO_SECRET_987";
    let _ = read_json_val(
        agent
            .post(&format!("{base_url}/api/io/repo/remotes"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "path": lib_other.display().to_string(),
                    "name": "other-origin",
                    "kind": "transport_bundle",
                    "uri": "https://user@hub.example/mud",
                    "auth_env": "OTHER_LIB_REPO_AUTH_ENV",
                    "role": "read_write_mirror",
                })
                .to_string(),
            )
            .unwrap(),
    );
    // Test sync against non-active lib_other when the mirror fails mentioning custom auth_env
    let mut sync_other_resp = agent
        .post(&format!("{base_url}/api/io/repo/sync"))
        .header("Content-Type", "application/json")
        .send(
            serde_json::json!({
                "path": lib_other.display().to_string(),
                "remote_name": format!("missing-{custom_repo_secret}"),
            })
            .to_string(),
        )
        .unwrap();
    assert_eq!(sync_other_resp.status().as_u16(), 400);
    let sync_other_err = sync_other_resp.body_mut().read_to_string().unwrap();
    assert!(
        !sync_other_err.contains(custom_repo_secret),
        "leaked custom auth_env secret: {sync_other_err}"
    );
    assert!(sync_other_err.contains("[REDACTED]"));
    let sync_other_status = read_json_val(
        agent
            .get(&format!(
                "{base_url}/api/io/repo/status?path={}",
                lib_other.display()
            ))
            .call()
            .unwrap(),
    );
    assert_eq!(sync_other_status["remotes"].as_array().unwrap().len(), 1);

    // CRDT v2 endpoints: synced LocationDef, zero-event local location alias, and variant conflict resolution.
    let loc_def_id = "loc-crdt-v2-nas";
    let upsert_def = read_json_val(
        agent
            .post(&format!("{base_url}/api/library/locations/defs"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "def": {
                        "location_id": loc_def_id,
                        "label": "CRDT v2 NAS",
                        "kind": "nas",
                        "canonical_uri": "smb://nas.local/v2",
                        "role": "archive",
                        "trust": "trusted",
                        "wanted": {"mode": "full"},
                        "min_copies": 2
                    }
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(upsert_def["location_id"].as_str(), Some(loc_def_id));
    assert_eq!(upsert_def["events_emitted"].as_u64(), Some(1));

    let list_defs = read_json_val(
        agent
            .get(&format!("{base_url}/api/library/locations/defs"))
            .call()
            .unwrap(),
    );
    assert!(
        list_defs["location_defs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["location_id"].as_str() == Some(loc_def_id))
    );

    let local_mount = tmp.path().join("nas_local_mount");
    fs::create_dir_all(&local_mount).unwrap();
    let alias_resp = read_json_val(
        agent
            .post(&format!("{base_url}/api/library/locations/alias"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "location_id": loc_def_id,
                    "uri": format!("file://{}", local_mount.display()),
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(alias_resp["events_emitted"].as_u64(), Some(0));

    // Seed a concurrent variant conflict in lib_other and resolve via /api/catalog/conflicts/resolve.
    let conflict_aid = mudroom_core::AssetId(blake3::hash(b"ui-web-conflict-photo"));
    {
        let lib2 = mudroom_catalog::LibraryStore::open_existing(&lib_other).unwrap();
        let mut c1 = mudroom_catalog::HlcClock::new(
            mudroom_catalog::ActorId::parse("node-1").unwrap(),
            1_700_000_000_000,
        );
        let mut c2 = mudroom_catalog::HlcClock::new(
            mudroom_catalog::ActorId::parse("node-2").unwrap(),
            1_700_000_000_000,
        );
        lib2.append_events(&[
            mudroom_catalog::CatalogEvent::new(
                c1.tick(1_700_000_000_001),
                mudroom_catalog::CatalogOp::UpsertAsset {
                    asset_id: conflict_aid,
                    byte_len: Some(128),
                    format: Some("DNG".to_owned()),
                    pair_key: None,
                },
            )
            .unwrap(),
            mudroom_catalog::CatalogEvent::new(
                c1.tick(1_700_000_000_010),
                mudroom_catalog::CatalogOp::UpsertVariant {
                    asset_id: conflict_aid,
                    variant: mudroom_catalog::Variant {
                        id: mudroom_catalog::VariantId::master(),
                        name: Some("Master".to_owned()),
                        is_master: true,
                        look_profile_id: Some("look-1".to_owned()),
                        edit_delta: Default::default(),
                        foreign_passthrough: Default::default(),
                    },
                    base_revs: Vec::new(),
                },
            )
            .unwrap(),
            mudroom_catalog::CatalogEvent::new(
                c2.tick(1_700_000_000_015),
                mudroom_catalog::CatalogOp::UpsertVariant {
                    asset_id: conflict_aid,
                    variant: mudroom_catalog::Variant {
                        id: mudroom_catalog::VariantId::master(),
                        name: Some("Master".to_owned()),
                        is_master: true,
                        look_profile_id: Some("look-2".to_owned()),
                        edit_delta: Default::default(),
                        foreign_passthrough: Default::default(),
                    },
                    base_revs: Vec::new(),
                },
            )
            .unwrap(),
        ])
        .unwrap();
    }
    let conflicts_list = read_json_val(
        agent
            .get(&format!(
                "{base_url}/api/catalog/conflicts?path={}",
                lib_other.display()
            ))
            .call()
            .unwrap(),
    );
    assert_eq!(conflicts_list["count"].as_u64(), Some(1));
    let resolved = read_json_val(
        agent
            .post(&format!("{base_url}/api/catalog/conflicts/resolve"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "path": lib_other.display().to_string(),
                    "asset_id": conflict_aid.to_hex(),
                    "choice": "keep_both",
                    "copy_name": "Node 1 Alt",
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(resolved["remaining_conflicts"].as_u64(), Some(0));

    // 7. Slice 4: WorkspaceDoc CRUD + secret rejection
    let wd_put = read_json_val(
        agent
            .put(&format!("{base_url}/api/workspace/docs/catalog/selects-4"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "schema_version": 1,
                    "payload": {
                        "name": "Selects 4+",
                        "query": "rating:>=4",
                    }
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(wd_put["events_emitted"].as_u64(), Some(1));
    assert_eq!(wd_put["payload"]["name"], "Selects 4+");

    // Passing both payload_json and payload must return 400.
    let both_wd = agent
        .put(&format!("{base_url}/api/workspace/docs/catalog/both-err"))
        .header("Content-Type", "application/json")
        .send(
            serde_json::json!({
                "payload": { "name": "x" },
                "payload_json": "{\"name\":\"y\"}"
            })
            .to_string(),
        );
    match both_wd {
        Ok(r) => assert_eq!(r.status().as_u16(), 400),
        Err(ureq::Error::StatusCode(code)) => assert_eq!(code, 400),
        Err(e) => panic!("unexpected error: {e}"),
    }

    let wd_list = read_json_val(
        agent
            .get(&format!("{base_url}/api/workspace/docs?namespace=catalog"))
            .call()
            .unwrap(),
    );
    assert_eq!(wd_list["count"].as_u64(), Some(1));
    assert_eq!(wd_list["docs"][0]["doc_id"], "selects-4");
    assert_eq!(wd_list["docs"][0]["payload"]["name"], "Selects 4+");

    let wd_get = read_json_val(
        agent
            .get(&format!("{base_url}/api/workspace/docs/catalog/selects-4"))
            .call()
            .unwrap(),
    );
    assert_eq!(wd_get["schema_version"].as_u64(), Some(1));

    // Secret-bearing WorkspaceDoc payload must be rejected with 400 and no secret echo.
    let secret_probe = "MUDROOM_TEST_SECRET_VALUE_999";
    let bad_wd = agent
        .put(&format!("{base_url}/api/workspace/docs/catalog/bad"))
        .header("Content-Type", "application/json")
        .send(
            serde_json::json!({
                "payload": { "api_token": secret_probe }
            })
            .to_string(),
        );
    match bad_wd {
        Ok(mut r) => {
            assert_eq!(r.status().as_u16(), 400);
            let txt = r.body_mut().read_to_string().unwrap();
            assert!(!txt.contains(secret_probe), "secret leaked: {txt}");
        }
        Err(ureq::Error::StatusCode(code)) => assert_eq!(code, 400),
        Err(e) => panic!("unexpected error: {e}"),
    }

    let wd_del = read_json_val(
        agent
            .delete(&format!("{base_url}/api/workspace/docs/catalog/selects-4"))
            .header("Content-Type", "application/json")
            .call()
            .unwrap(),
    );
    assert_eq!(wd_del["removed"], true);
    match agent
        .get(&format!("{base_url}/api/workspace/docs/catalog/selects-4"))
        .call()
    {
        Ok(r) => assert_eq!(r.status().as_u16(), 404),
        Err(ureq::Error::StatusCode(code)) => assert_eq!(code, 404),
        Err(e) => panic!("unexpected error: {e}"),
    }
}

#[test]
fn web_ui_library_import_edge_cases_and_browser_upload() {
    use mudroom_ui_core::encode_rgba8_to_png_with_icc;

    let tmp = TempDir::new().unwrap();
    let pwa_dir = create_fixture_pwa_dir(tmp.path());
    let lib_path = tmp.path().join("fresh").join("library.sqlite");
    let media_dir = tmp.path().join("media_folder");
    let single_dir = tmp.path().join("single_dir");
    let empty_dir = tmp.path().join("empty_dir");
    let corrupt_dir = tmp.path().join("corrupt_dir");
    for d in [&media_dir, &single_dir, &empty_dir, &corrupt_dir] {
        fs::create_dir_all(d).unwrap();
    }

    let png_a =
        encode_rgba8_to_png_with_icc(32, 24, &vec![210u8; 32 * 24 * 4], false, None).unwrap();
    let png_b =
        encode_rgba8_to_png_with_icc(32, 24, &vec![120u8; 32 * 24 * 4], false, None).unwrap();
    let png_c =
        encode_rgba8_to_png_with_icc(32, 24, &vec![50u8; 32 * 24 * 4], false, None).unwrap();
    fs::write(media_dir.join("a.png"), &png_a).unwrap();
    fs::write(single_dir.join("single.png"), &png_b).unwrap();
    fs::write(corrupt_dir.join("bad.jpg"), b"not-a-valid-jpeg-payload").unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_mud"))
        .env("XDG_DATA_HOME", tmp.path().join(".xdg-data"))
        .args(["ui", "--json", "--no-config", "--port", "0", "--pwa-dir"])
        .arg(&pwa_dir)
        .arg("--library")
        .arg(&lib_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    assert!(reader.read_line(&mut line).unwrap() > 0);
    let boot: serde_json::Value = serde_json::from_str(&line).unwrap();
    let _guard = ChildGuard(child);
    let base_url = boot["url"]
        .as_str()
        .unwrap()
        .trim_end_matches('/')
        .to_owned();
    let agent = http_agent();

    let read_status_and_json =
        |resp: ureq::http::Response<ureq::Body>| -> (u16, serde_json::Value) {
            let code = resp.status().as_u16();
            let text = resp.into_body().read_to_string().unwrap();
            let val = serde_json::from_str(&text)
                .unwrap_or_else(|e| panic!("bad JSON ({code}): {e}: {text}"));
            (code, val)
        };

    // 0. Failing imports before library exists MUST NOT create library.sqlite or mutate active_library_path.
    assert!(!lib_path.exists());
    let (code, err_empty_pre) = read_status_and_json(
        agent
            .post(&format!("{base_url}/api/library/import"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "source_path": empty_dir.display().to_string(),
                    "format": "folder",
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(code, 400, "empty folder must return 400: {err_empty_pre}");
    assert!(
        !lib_path.exists(),
        "empty folder failure must not auto-create library.sqlite"
    );

    let (code, err_missing_batch) = read_status_and_json(
        agent
            .post(&format!(
                "{base_url}/api/library/import/upload?batch_id=missing_batch&finalize=1"
            ))
            .header("Content-Type", "application/json")
            .send("{}")
            .unwrap(),
    );
    assert_eq!(
        code, 400,
        "missing upload batch must return 400: {err_missing_batch}"
    );
    assert!(
        !lib_path.exists(),
        "missing upload batch finalize must not auto-create library.sqlite"
    );

    // 1. Fresh/uninitialized library + explicit format="folder" auto-initializes and imports.
    let (code, imp_fresh) = read_status_and_json(
        agent
            .post(&format!("{base_url}/api/library/import"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "source_path": media_dir.display().to_string(),
                    "format": "folder",
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(code, 200, "fresh format=folder import failed: {imp_fresh}");
    assert_eq!(imp_fresh["mode"], "folder_scan");
    assert!(imp_fresh["events_emitted"].as_u64().unwrap_or(0) >= 1);
    assert!(lib_path.is_file(), "library should be auto-initialized");

    // 2. Single photo file (including symlinked file) + file:// URI succeed without scanning sibling files.
    fs::write(single_dir.join("sibling_unwanted.png"), &png_a).unwrap();
    #[cfg(unix)]
    let single_target = {
        let link_path = tmp.path().join("single_link.png");
        std::os::unix::fs::symlink(single_dir.join("single.png"), &link_path).unwrap();
        link_path
    };
    #[cfg(not(unix))]
    let single_target = single_dir.join("single.png");

    let (code, imp_single) = read_status_and_json(
        agent
            .post(&format!("{base_url}/api/library/import"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "source_path": format!("file://{}", single_target.display()),
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(code, 200, "single file URI import failed: {imp_single}");
    assert_eq!(imp_single["mode"], "folder_scan");
    assert!(
        imp_single["scan_report"].is_null(),
        "single-file import must not scan sibling files in parent folder: {imp_single}"
    );
    assert_eq!(imp_single["ingest_report"]["files_scanned"], 1);
    assert!(imp_single["events_emitted"].as_u64().unwrap_or(0) >= 1);

    // 3. Non-existent, empty, and invalid-image folders return actionable 400 errors.
    let (code, err_missing) = read_status_and_json(
        agent
            .post(&format!("{base_url}/api/library/import"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "source_path": tmp.path().join("does_not_exist").display().to_string(),
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(code, 400);
    assert!(
        err_missing["error"]
            .as_str()
            .unwrap_or("")
            .contains("does not exist"),
        "expected 'does not exist', got: {err_missing}"
    );

    let (code, err_empty) = read_status_and_json(
        agent
            .post(&format!("{base_url}/api/library/import"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "source_path": empty_dir.display().to_string(),
                    "format": "folder",
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(
        code, 400,
        "empty folder must not silently succeed: {err_empty}"
    );

    let (code, err_corrupt) = read_status_and_json(
        agent
            .post(&format!("{base_url}/api/library/import"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "source_path": corrupt_dir.display().to_string(),
                    "format": "folder",
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(code, 400, "corrupt folder must return 400: {err_corrupt}");

    // 4. Browser upload-and-ingest endpoint (/api/library/import/upload) security & end-to-end thumbnail check.
    let bad_ct = agent
        .post(&format!(
            "{base_url}/api/library/import/upload?batch_id=batch1&rel_path=up.png"
        ))
        .header("Content-Type", "text/plain")
        .send(&png_c[..])
        .unwrap();
    assert_eq!(bad_ct.status().as_u16(), 415);

    let (code, _) = read_status_and_json(
        agent
            .post(&format!(
                "{base_url}/api/library/import/upload?batch_id=batch1&rel_path=../escape.png"
            ))
            .header("Content-Type", "application/octet-stream")
            .send(&png_c[..])
            .unwrap(),
    );
    assert_eq!(code, 400);

    let (code, _) = read_status_and_json(
        agent
            .post(&format!(
                "{base_url}/api/library/import/upload?batch_id=batch1&rel_path=bad.jpg"
            ))
            .header("Content-Type", "application/octet-stream")
            .send(&b"not-a-jpeg"[..])
            .unwrap(),
    );
    assert_eq!(code, 400);

    // Spoofed MP4 container renamed to .heic/.jxl/.dng must be rejected, while real RAF/CR3/AVIF headers pass.
    let mp4_fake = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom";
    for bad_name in ["clip.heic", "clip.jxl", "clip.dng", "doc.pdf"] {
        let (code, spoof_err) = read_status_and_json(
            agent
                .post(&format!(
                    "{base_url}/api/library/import/upload?batch_id=batch1&rel_path={bad_name}"
                ))
                .header("Content-Type", "application/octet-stream")
                .send(&mp4_fake[..])
                .unwrap(),
        );
        assert_eq!(code, 400, "spoofed {bad_name} must fail: {spoof_err}");
    }

    // Valid upload succeeds, and a subsequent corrupt re-upload to the same rel_path must NOT delete/clobber it.
    let (code, up_ok) = read_status_and_json(
        agent
            .post(&format!(
                "{base_url}/api/library/import/upload?batch_id=batch1&rel_path=Sub/up.png"
            ))
            .header("Content-Type", "application/octet-stream")
            .send(&png_c[..])
            .unwrap(),
    );
    assert_eq!(code, 200, "upload file failed: {up_ok}");
    let uploaded_file = lib_path
        .parent()
        .unwrap()
        .join("imports")
        .join("batch1")
        .join("Sub")
        .join("up.png");
    assert_eq!(fs::read(&uploaded_file).unwrap(), png_c);

    let (code, clobber_err) = read_status_and_json(
        agent
            .post(&format!(
                "{base_url}/api/library/import/upload?batch_id=batch1&rel_path=Sub/up.png"
            ))
            .header("Content-Type", "application/octet-stream")
            .send(&b"corrupt-png-payload"[..])
            .unwrap(),
    );
    assert_eq!(code, 400, "corrupt overwrite must fail: {clobber_err}");
    assert_eq!(
        fs::read(&uploaded_file).unwrap(),
        png_c,
        "corrupt re-upload must not delete or clobber existing valid file"
    );

    // Mismatched Content-Type (application/octet-stream on finalize=1, application/json on upload) must return 415.
    let bad_fin_ct = agent
        .post(&format!(
            "{base_url}/api/library/import/upload?batch_id=batch1&finalize=1"
        ))
        .header("Content-Type", "application/octet-stream")
        .send("{}")
        .unwrap();
    assert_eq!(bad_fin_ct.status().as_u16(), 415);
    let bad_up_ct = agent
        .post(&format!(
            "{base_url}/api/library/import/upload?batch_id=batch1&rel_path=up2.png"
        ))
        .header("Content-Type", "application/json")
        .send(&png_c[..])
        .unwrap();
    assert_eq!(bad_up_ct.status().as_u16(), 415);

    // Valid RAF / CR3 / AVIF headers are accepted by upload validation (removed before finalize).
    let (code, raf_ok) = read_status_and_json(
        agent
            .post(&format!(
                "{base_url}/api/library/import/upload?batch_id=batch_raw&rel_path=sample.raf"
            ))
            .header("Content-Type", "application/octet-stream")
            .send(&b"FUJIFILMCCD-RAW 0201"[..])
            .unwrap(),
    );
    assert_eq!(code, 200, "valid RAF header rejected: {raf_ok}");
    let (code, cr3_ok) = read_status_and_json(
        agent
            .post(&format!(
                "{base_url}/api/library/import/upload?batch_id=batch_raw&rel_path=sample.cr3"
            ))
            .header("Content-Type", "application/octet-stream")
            .send(&b"\x00\x00\x00\x18ftypcrx \x00\x00\x00\x01crx isom"[..])
            .unwrap(),
    );
    assert_eq!(code, 200, "valid CR3 header rejected: {cr3_ok}");
    let (code, avif_ok) = read_status_and_json(
        agent
            .post(&format!(
                "{base_url}/api/library/import/upload?batch_id=batch_raw&rel_path=sample.avif"
            ))
            .header("Content-Type", "application/octet-stream")
            .send(&b"\x00\x00\x00\x18ftypavif\x00\x00\x00\x00avifmif1"[..])
            .unwrap(),
    );
    assert_eq!(code, 200, "valid AVIF header rejected: {avif_ok}");

    #[cfg(unix)]
    {
        let escape_dir = tmp.path().join("outside_escape");
        fs::create_dir_all(&escape_dir).unwrap();
        let sym_batch = lib_path.parent().unwrap().join("imports").join("sym_batch");
        std::os::unix::fs::symlink(&escape_dir, &sym_batch).unwrap();
        let (code, sym_err) = read_status_and_json(
            agent
                .post(&format!(
                    "{base_url}/api/library/import/upload?batch_id=sym_batch&rel_path=x.png"
                ))
                .header("Content-Type", "application/octet-stream")
                .send(&png_c[..])
                .unwrap(),
        );
        assert_eq!(code, 400, "symlink batch dir must be rejected: {sym_err}");
    }

    let (code, fin_ok) = read_status_and_json(
        agent
            .post(&format!(
                "{base_url}/api/library/import/upload?batch_id=batch1&finalize=1"
            ))
            .header("Content-Type", "application/json")
            .send("{}")
            .unwrap(),
    );
    assert_eq!(code, 200, "upload finalize failed: {fin_ok}");
    assert_eq!(fin_ok["mode"], "browser_upload");
    assert!(fin_ok["events_emitted"].as_u64().unwrap_or(0) >= 1);

    let (code, search) = read_status_and_json(
        agent
            .post(&format!("{base_url}/api/catalog/search"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({
                    "catalog_path": lib_path.display().to_string(),
                    "query": ""
                })
                .to_string(),
            )
            .unwrap(),
    );
    assert_eq!(code, 200);
    let hits = search["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 3, "expected 3 imported photos, got {hits:?}");
    for hit in hits {
        let aid = hit["asset_id"].as_str().unwrap();
        let thumb = agent
            .get(&format!("{base_url}/api/media/thumb/{aid}"))
            .call()
            .unwrap();
        assert_eq!(thumb.status().as_u16(), 200, "thumb missing for {aid}");
    }
}
