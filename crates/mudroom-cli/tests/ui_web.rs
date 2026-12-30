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
        .arg("ui")
        .arg("--web")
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
    let mut child = cmd.spawn().expect("spawn mud ui --web");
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
        assert!(n > 0, "mud ui --web exited before printing URL");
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

    // 3. Drive RemoteHttpBackend + UiState end-to-end against live mud ui --web.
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

    // 1. Non-loopback bind without --allow-remote must fail closed.
    let out = Command::new(env!("CARGO_BIN_EXE_mud"))
        .current_dir(tmp.path())
        .args([
            "ui",
            "--web",
            "--no-config",
            "--bind",
            "0.0.0.0",
            "--pwa-dir",
        ])
        .arg(&pwa_dir)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--allow-remote"), "stderr: {stderr}");

    // 2. Missing mudroom_ui_bg.wasm fails with actionable build-wasm.sh message.
    let empty_pwa = tmp.path().join("empty-pwa");
    fs::create_dir_all(&empty_pwa).unwrap();
    fs::write(empty_pwa.join("index.html"), "<html></html>").unwrap();
    let out_missing = Command::new(env!("CARGO_BIN_EXE_mud"))
        .current_dir(tmp.path())
        .args(["ui", "--web", "--no-config", "--pwa-dir"])
        .arg(&empty_pwa)
        .output()
        .unwrap();
    assert!(!out_missing.status.success());
    let stderr_missing = String::from_utf8_lossy(&out_missing.stderr);
    assert!(
        stderr_missing.contains("build-wasm.sh"),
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
        .args(["ui", "--web", "--json", "--no-config", "--port", "0"])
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
        ActorId, CanonicalCatalogSnapshot, CatalogCheckout, CatalogEvent, CatalogOp, CatalogState,
        CheckoutInitOptions, CheckoutMode, CollectionId, CollectionRole, ColorLabel, Flag,
        HlcClock, LocationBinding, Rating, TagPath, VariantRef,
    };
    use mudroom_core::{AssetId, EndpointUri, RelPath};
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
    let checkout_dir = tmp.path().join("checkout");
    CatalogCheckout::init(
        &checkout_dir,
        CheckoutInitOptions {
            cache_db_path: None,
            catalog_id: state.catalog_id.clone(),
            actor_id: actor,
            mode: CheckoutMode::Offline,
            hub_uri: Some(hub_uri),
            pg_password_env: None,
            seeded_from_hub: false,
            force: false,
        },
        &state,
        &events,
    )
    .unwrap();

    let pg_secret = "PG_SUPER_SECRET_SENTINEL_98765";
    let auth_token = "catalog-ui-bearer-token";
    let cat_arg = checkout_dir.display().to_string();
    let (_guard, base_url) = spawn_web_ui(
        tmp.path(),
        &pwa_dir,
        &[
            "--auth-token-env",
            "MUDROOM_CATALOG_UI_TOKEN",
            "--catalog",
            &cat_arg,
        ],
        &[
            ("MUDROOM_CATALOG_UI_TOKEN", auth_token),
            ("MUDROOM_TEST_PG_PW", pg_secret),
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

    // 3. Invalid pg_password_env rejected with 400; secret values scrubbed on failing Postgres URI.
    let bad_pg_env = agent
        .post(&format!("{base_url}/api/catalog/sync"))
        .header("Authorization", &format!("Bearer {auth_token}"))
        .header("Content-Type", "application/json")
        .send(
            &serde_json::json!({
                "catalog_path": cat_arg,
                "hub_uri": "postgres://user@127.0.0.1:1/db",
                "pg_password_env": "INVALID ENV NAME",
            })
            .to_string(),
        )
        .unwrap();
    assert_eq!(bad_pg_env.status().as_u16(), 400);

    let mut fail_pg_sync = agent
        .post(&format!("{base_url}/api/catalog/sync"))
        .header("Authorization", &format!("Bearer {auth_token}"))
        .header("Content-Type", "application/json")
        .send(
            &serde_json::json!({
                "catalog_path": cat_arg,
                "hub_uri": format!("postgres://alice:{pg_secret}@127.0.0.1:1/mudroom"),
                "pg_password_env": "MUDROOM_TEST_PG_PW",
            })
            .to_string(),
        )
        .unwrap();
    assert_eq!(fail_pg_sync.status().as_u16(), 400);
    let fail_pg_text = fail_pg_sync.body_mut().read_to_string().unwrap();
    assert!(
        !fail_pg_text.contains(pg_secret),
        "PG secret leaked in HTTP error: {fail_pg_text}"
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

    // Explicit query containing env secret must be scrubbed on /api/catalog/search.
    let mut sec_search = agent
        .post(&format!("{base_url}/api/catalog/search"))
        .header("Authorization", &format!("Bearer {auth_token}"))
        .header("Content-Type", "application/json")
        .send(
            &serde_json::json!({
                "catalog_path": cat_arg,
                "query": pg_secret,
                "pg_password_env": "MUDROOM_TEST_PG_PW",
            })
            .to_string(),
        )
        .unwrap();
    assert_eq!(sec_search.status().as_u16(), 200);
    let sec_search_raw = sec_search.body_mut().read_to_string().unwrap();
    assert!(!sec_search_raw.contains(pg_secret));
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
    fs::copy(env!("CARGO_BIN_EXE_mud"), &installed_bin).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&installed_bin).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&installed_bin, perms).unwrap();
    }

    let mut child = Command::new(&installed_bin)
        .current_dir(&empty_cwd)
        .env_remove("MUDROOM_PWA_DIR")
        .args(["ui", "--web", "--json", "--no-config", "--port", "0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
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
