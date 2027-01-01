use std::path::Path;
use std::process::Command;

use libimg_core::{MetadataPolicy, ResourceBudget};
use mudroom_catalog::{
    CatalogEvent, CatalogOp, DecodedLinearFrame, ExportImageFormat, LibraryInitOptions,
    LibraryStore, LocationBinding, LocationRole, encode_linear_frame,
};
use mudroom_core::{AssetId, EndpointUri, RelPath};
use serde_json::Value;
use tempfile::TempDir;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_mud")
}

fn write_pattern_png(path: &Path, seed: f32) {
    let w = 24_u32;
    let h = 24_u32;
    let mut px = Vec::with_capacity((w * h) as usize);
    for y in 0..h {
        for x in 0..w {
            let checker = if (x + y) % 2 == 0 { 0.75 } else { 0.15 };
            let r = (checker * seed).clamp(0.05, 0.9);
            let g = ((1.0 - checker) * 0.6).clamp(0.05, 0.9);
            let b = (0.3 + 0.2 * seed).clamp(0.05, 0.9);
            px.push([r, g, b, 1.0]);
        }
    }
    let frame = DecodedLinearFrame::new(w, h, px).unwrap();
    let bytes = encode_linear_frame(
        &frame,
        ExportImageFormat::Png,
        MetadataPolicy::KeepAll,
        None,
        &ResourceBudget::default(),
    )
    .unwrap();
    std::fs::write(path, bytes).unwrap();
}

#[test]
fn cli_ai_burst_cull_proposal_accept_undo_and_workflow_trust() {
    let tmp = TempDir::new().unwrap();
    let lib_path = tmp.path().join("lib.sqlite");
    let media_dir = tmp.path().join("media");
    std::fs::create_dir_all(&media_dir).unwrap();
    let p1 = media_dir.join("IMG_A.png");
    let p2 = media_dir.join("IMG_B.png");
    write_pattern_png(&p1, 0.85);
    write_pattern_png(&p2, 0.45);

    let lib = LibraryStore::init(&lib_path, LibraryInitOptions::default()).unwrap();
    let (mut clock, now_ms) = lib.next_clock().unwrap();
    let a_id = AssetId(blake3::hash(&std::fs::read(&p1).unwrap()));
    let b_id = AssetId(blake3::hash(&std::fs::read(&p2).unwrap()));
    let ep = EndpointUri::parse(&format!("file://{}", media_dir.display())).unwrap();
    let evs = vec![
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::UpsertAsset {
                asset_id: a_id,
                byte_len: Some(std::fs::metadata(&p1).unwrap().len()),
                format: Some("PNG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::UpsertLocation {
                asset_id: a_id,
                binding: LocationBinding {
                    endpoint_uri: ep.clone(),
                    rel_path: RelPath::parse("IMG_A.png").unwrap(),
                    role: LocationRole::Original,
                    present: true,
                    byte_len: Some(std::fs::metadata(&p1).unwrap().len()),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::UpsertAsset {
                asset_id: b_id,
                byte_len: Some(std::fs::metadata(&p2).unwrap().len()),
                format: Some("PNG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::UpsertLocation {
                asset_id: b_id,
                binding: LocationBinding {
                    endpoint_uri: ep,
                    rel_path: RelPath::parse("IMG_B.png").unwrap(),
                    role: LocationRole::Original,
                    present: true,
                    byte_len: Some(std::fs::metadata(&p2).unwrap().len()),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
    ];
    lib.append_events(&evs).unwrap();

    // 1. `mud ai workflow list` & `inspect`
    let list_out = Command::new(bin())
        .args([
            "ai",
            "workflow",
            "list",
            "--lib",
            lib_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        list_out.status.success(),
        "{}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    let list_json: Value = serde_json::from_slice(&list_out.stdout).unwrap();
    let wfs = list_json["workflows"].as_array().unwrap();
    assert!(wfs.iter().any(|w| w["id"] == "burst-cull"));
    assert!(wfs.iter().any(|w| w["id"] == "target-look"));

    let insp_out = Command::new(bin())
        .args([
            "ai",
            "workflow",
            "inspect",
            "burst-cull",
            "--lib",
            lib_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(insp_out.status.success());
    let insp_json: Value = serde_json::from_slice(&insp_out.stdout).unwrap();
    assert!(
        insp_json["source"]
            .as_str()
            .unwrap()
            .contains("proposals.stage")
    );

    // 2. `mud ai run burst-cull --lib ...` (unconfigured `--oracle auto` abstains cleanly) -> `mud proposal list` -> `accept` -> `undo-batch`
    let run_out = Command::new(bin())
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path())
        .env("MUDROOM_DISABLE_KEYCHAIN", "1")
        .env_remove("IMP_CONFIG_PATH")
        .env_remove("IMP_SECRET_BACKEND")
        .env_remove("GEMINI_API_KEY")
        .env_remove("GOOGLE_API_KEY")
        .env_remove("XAI_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("MUDROOM_VLM_ENDPOINT")
        .env_remove("MUDROOM_VLM_API_KEY")
        .env_remove("MUDROOM_VLM_DIALECT")
        .env_remove("MUDROOM_VLM_MODEL")
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .args([
            "ai",
            "run",
            "burst-cull",
            "--lib",
            lib_path.to_str().unwrap(),
            "--query",
            "all",
            "--param",
            "burst_window_ms=5000",
            "--oracle",
            "auto",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        run_out.status.success(),
        "{}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    let run_json: Value = serde_json::from_slice(&run_out.stdout).unwrap();
    assert_eq!(run_json["capability"], "stage_only");
    let staged_pid = run_json["result"]["proposal"]["proposal_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let plist_out = Command::new(bin())
        .args([
            "proposal",
            "list",
            "--status",
            "staged",
            "--lib",
            lib_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(plist_out.status.success());
    let plist_json: Value = serde_json::from_slice(&plist_out.stdout).unwrap();
    assert_eq!(plist_json["proposals"].as_array().unwrap().len(), 1);
    assert_eq!(plist_json["proposals"][0]["proposal_id"], staged_pid);

    let accept_out = Command::new(bin())
        .args([
            "proposal",
            "accept",
            &staged_pid,
            "--lib",
            lib_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(accept_out.status.success());
    let accept_json: Value = serde_json::from_slice(&accept_out.stdout).unwrap();
    let batch_id = accept_json["batch_id"].as_str().unwrap().to_owned();

    let undo_out = Command::new(bin())
        .args([
            "edit",
            "undo-batch",
            &batch_id,
            "--lib",
            lib_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(undo_out.status.success());
    let undo_json: Value = serde_json::from_slice(&undo_out.stdout).unwrap();
    assert_eq!(undo_json["reverted_proposal_id"], staged_pid);

    // 3. Save custom script -> untrusted commit fails -> trust -> replay test passes
    let custom_js = tmp.path().join("custom.js");
    std::fs::write(
        &custom_js,
        r#"(async () => {
          const assets = await mud.query("all", { limit: 10 });
          const ans = await ask({
            prompt: "pick one",
            output_schema: { type: "object", required: ["ok"], additionalProperties: false, properties: { ok: { type: "boolean" } } },
            fixture_key: "custom_key"
          });
          return { count: assets.length, ans };
        })();"#,
    )
    .unwrap();
    let replay_json = tmp.path().join("replay.json");
    std::fs::write(
        &replay_json,
        r#"{ "entries": [{ "key": "custom_key", "value": { "ok": true } }] }"#,
    )
    .unwrap();

    let save_out = Command::new(bin())
        .args([
            "ai",
            "workflow",
            "save",
            custom_js.to_str().unwrap(),
            "--id",
            "custom-check",
            "--title",
            "Custom Check",
            "--cap",
            "commit",
            "--lib",
            lib_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        save_out.status.success(),
        "{}",
        String::from_utf8_lossy(&save_out.stderr)
    );
    let save_json: Value = serde_json::from_slice(&save_out.stdout).unwrap();
    assert_eq!(save_json["trusted"], false);

    // Untrusted commit run MUST be denied
    let untrusted_run = Command::new(bin())
        .args([
            "ai",
            "run",
            "custom-check",
            "--cap",
            "commit",
            "--replay",
            replay_json.to_str().unwrap(),
            "--lib",
            lib_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!untrusted_run.status.success());

    // Trust and replay test
    let trust_out = Command::new(bin())
        .args([
            "ai",
            "workflow",
            "trust",
            "custom-check",
            "--cap",
            "commit",
            "--lib",
            lib_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(trust_out.status.success());
    let trust_json: Value = serde_json::from_slice(&trust_out.stdout).unwrap();
    assert_eq!(trust_json["trusted"], true);

    let test_out = Command::new(bin())
        .args([
            "ai",
            "workflow",
            "test",
            "custom-check",
            "--replay",
            replay_json.to_str().unwrap(),
            "--strict-oracle",
            "--lib",
            lib_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        test_out.status.success(),
        "{}",
        String::from_utf8_lossy(&test_out.stderr)
    );
    let test_json: Value = serde_json::from_slice(&test_out.stdout).unwrap();
    assert_eq!(test_json["result"]["count"], 2);
    assert_eq!(test_json["result"]["ans"]["value"]["ok"], true);

    // P2-4: `workflow test` without --replay or embedded fixture uses empty replay (never live VLM)
    let no_replay_test = Command::new(bin())
        .env("MUDROOM_VLM_ENDPOINT", "http://127.0.0.1:1/unreachable")
        .args([
            "ai",
            "workflow",
            "test",
            "custom-check",
            "--lib",
            lib_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        no_replay_test.status.success(),
        "{}",
        String::from_utf8_lossy(&no_replay_test.stderr)
    );
    let no_replay_json: Value = serde_json::from_slice(&no_replay_test.stdout).unwrap();
    assert_eq!(no_replay_json["result"]["ans"]["abstained"], true);

    let strict_no_replay = Command::new(bin())
        .args([
            "ai",
            "workflow",
            "test",
            "custom-check",
            "--strict-oracle",
            "--lib",
            lib_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!strict_no_replay.status.success());

    // P1-1: corrupt workflow_trust.json must fail loudly and NOT be silently overwritten
    let trust_path = tmp.path().join("workflow_trust.json");
    assert!(trust_path.is_file());
    std::fs::write(&trust_path, "{corrupt json").unwrap();
    let corrupt_trust = Command::new(bin())
        .args([
            "ai",
            "workflow",
            "trust",
            "custom-check",
            "--lib",
            lib_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!corrupt_trust.status.success());
    assert_eq!(
        std::fs::read_to_string(&trust_path).unwrap(),
        "{corrupt json"
    );
}

#[test]
fn cli_ai_run_burst_cull_with_model_gemini_and_vision_contact_sheet() {
    let tmp = TempDir::new().unwrap();
    let lib_path = tmp.path().join("lib.sqlite");
    let media_dir = tmp.path().join("media");
    std::fs::create_dir_all(&media_dir).unwrap();
    let p1 = media_dir.join("IMG_1.png");
    let p2 = media_dir.join("IMG_2.png");
    // Identical pattern so sharpness scores tie and burst-cull calls ask() with a contact sheet!
    write_pattern_png(&p1, 0.85);
    write_pattern_png(&p2, 0.85);

    let lib = LibraryStore::init(&lib_path, LibraryInitOptions::default()).unwrap();
    let (mut clock, now_ms) = lib.next_clock().unwrap();
    let p2_bytes = {
        // Re-encode p2 with slightly shifted green channel so asset IDs differ while sharpness ties.
        let w = 24_u32;
        let h = 24_u32;
        let mut px = Vec::with_capacity((w * h) as usize);
        for y in 0..h {
            for x in 0..w {
                let checker = if (x + y) % 2 == 0 { 0.75_f32 } else { 0.15_f32 };
                px.push([
                    (checker * 0.85_f32).clamp(0.05, 0.9),
                    ((1.0_f32 - checker) * 0.6_f32).clamp(0.05, 0.9),
                    0.5,
                    1.0,
                ]);
            }
        }
        let frame = DecodedLinearFrame::new(w, h, px).unwrap();
        let bytes = encode_linear_frame(
            &frame,
            ExportImageFormat::Png,
            MetadataPolicy::KeepAll,
            None,
            &ResourceBudget::default(),
        )
        .unwrap();
        std::fs::write(&p2, &bytes).unwrap();
        bytes
    };

    let a_id = AssetId(blake3::hash(&std::fs::read(&p1).unwrap()));
    let b_id = AssetId(blake3::hash(&p2_bytes));
    let ep = EndpointUri::parse(&format!("file://{}", media_dir.display())).unwrap();
    let evs = vec![
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::UpsertAsset {
                asset_id: a_id,
                byte_len: Some(std::fs::metadata(&p1).unwrap().len()),
                format: Some("PNG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::UpsertLocation {
                asset_id: a_id,
                binding: LocationBinding {
                    endpoint_uri: ep.clone(),
                    rel_path: RelPath::parse("IMG_1.png").unwrap(),
                    role: LocationRole::Original,
                    present: true,
                    byte_len: Some(std::fs::metadata(&p1).unwrap().len()),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::UpsertAsset {
                asset_id: b_id,
                byte_len: Some(std::fs::metadata(&p2).unwrap().len()),
                format: Some("PNG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::UpsertLocation {
                asset_id: b_id,
                binding: LocationBinding {
                    endpoint_uri: ep,
                    rel_path: RelPath::parse("IMG_2.png").unwrap(),
                    role: LocationRole::Original,
                    present: true,
                    byte_len: Some(std::fs::metadata(&p2).unwrap().len()),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
    ];
    lib.append_events(&evs).unwrap();

    let server = tiny_http::Server::http("127.0.0.1:0").expect("bind mock gemini");
    let addr = server.server_addr().to_ip().expect("ip");
    let endpoint = format!("http://{addr}/v1beta");
    let b_hex = b_id.to_hex();
    let seen_inline_png = std::sync::Arc::new(std::sync::Mutex::new(false));
    let seen_inline_srv = std::sync::Arc::clone(&seen_inline_png);

    let srv = std::thread::spawn(move || {
        let mut req = server
            .recv_timeout(std::time::Duration::from_secs(15))
            .expect("recv gemini err")
            .expect("expected gemini req within 15s");
        let mut body = String::new();
        std::io::Read::read_to_string(&mut req.as_reader(), &mut body).unwrap();
        let parsed: Value = serde_json::from_str(&body).unwrap();
        let has_png = parsed["contents"][0]["parts"]
            .as_array()
            .is_some_and(|parts| {
                parts.iter().any(|p| {
                    p["inlineData"]["mimeType"] == "image/png"
                        && p["inlineData"]["data"]
                            .as_str()
                            .is_some_and(|d| d.len() > 16)
                })
            });
        *seen_inline_srv.lock().unwrap() = has_png;
        let reply = serde_json::json!({
            "candidates": [{
                "content": {
                    "parts": [{
                        "text": serde_json::json!({
                            "winner_asset_id": b_hex,
                            "confidence": 0.94
                        }).to_string()
                    }]
                }
            }]
        });
        let _ = req.respond(tiny_http::Response::from_string(reply.to_string()));
    });

    let out = Command::new(bin())
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path())
        .env("MUDROOM_DISABLE_KEYCHAIN", "1")
        .env_remove("IMP_CONFIG_PATH")
        .env_remove("IMP_SECRET_BACKEND")
        .env_remove("MUDROOM_VLM_DIALECT")
        .env_remove("MUDROOM_VLM_MODEL")
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env("MUDROOM_VLM_ENDPOINT", &endpoint)
        .env("MUDROOM_VLM_API_KEY", "test-gemini-key-123456")
        .args([
            "ai",
            "run",
            "burst-cull",
            "--lib",
            lib_path.to_str().unwrap(),
            "--query",
            "all",
            "--param",
            "burst_window_ms=5000",
            "--model",
            "gemini/gemini-2.5-flash",
            "--oracle",
            "vlm",
            "--json",
        ])
        .output()
        .unwrap();
    srv.join().expect("join mock gemini");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        *seen_inline_png.lock().unwrap(),
        "expected inlineData image/png contact sheet in Gemini payload"
    );
    let run_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(run_json["result"]["ties_asked"], 1);
    assert_eq!(run_json["result"]["abstained_ties"], 0);
    assert_eq!(
        run_json["result"]["picks"],
        serde_json::json!([b_id.to_hex()])
    );
}

#[test]
fn cli_ai_cross_provider_isolation_endpoint_normalization_and_custom_api_key_env() {
    let tmp = TempDir::new().unwrap();
    let lib_path = tmp.path().join("lib.sqlite");
    let media_dir = tmp.path().join("media");
    std::fs::create_dir_all(&media_dir).unwrap();
    let p1 = media_dir.join("IMG_1.png");
    write_pattern_png(&p1, 0.85);
    let lib = LibraryStore::init(&lib_path, LibraryInitOptions::default()).unwrap();
    let (mut clock, now_ms) = lib.next_clock().unwrap();
    let p1_bytes = std::fs::read(&p1).unwrap();
    let a_id = AssetId(blake3::hash(&p1_bytes));
    let ep = EndpointUri::parse(&format!("file://{}", media_dir.display())).unwrap();
    lib.append_events(&[
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::UpsertAsset {
                asset_id: a_id,
                byte_len: Some(p1_bytes.len() as u64),
                format: Some("PNG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::UpsertLocation {
                asset_id: a_id,
                binding: LocationBinding {
                    endpoint_uri: ep,
                    rel_path: RelPath::parse("IMG_1.png").unwrap(),
                    role: LocationRole::Original,
                    present: true,
                    byte_len: Some(p1_bytes.len() as u64),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
    ])
    .unwrap();

    let ask_js = tmp.path().join("ask_once.js");
    std::fs::write(
        &ask_js,
        r#"
(async () => {
  return await ask({
    prompt: "Pick ok",
    output_schema: {
      type: "object",
      additionalProperties: false,
      properties: { ok: { type: "boolean" } },
      required: ["ok"]
    }
  });
})();
"#,
    )
    .unwrap();

    // 1. OPENAI_API_KEY must NOT be sent to Grok (--model grok/grok-4 -> abstains as unconfigured).
    let out_no_leak_grok = Command::new(bin())
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path())
        .env("MUDROOM_DISABLE_KEYCHAIN", "1")
        .env_remove("IMP_CONFIG_PATH")
        .env_remove("XAI_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .env_remove("GOOGLE_API_KEY")
        .env_remove("MUDROOM_VLM_ENDPOINT")
        .env_remove("MUDROOM_VLM_API_KEY")
        .env_remove("MUDROOM_VLM_DIALECT")
        .env_remove("MUDROOM_VLM_MODEL")
        .env("OPENAI_API_KEY", "sk-openai-never-send-to-xai")
        .args([
            "ai",
            "run",
            ask_js.to_str().unwrap(),
            "--lib",
            lib_path.to_str().unwrap(),
            "--model",
            "grok/grok-4",
            "--oracle",
            "vlm",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out_no_leak_grok.status.success(),
        "{}",
        String::from_utf8_lossy(&out_no_leak_grok.stderr)
    );
    let j1: Value = serde_json::from_slice(&out_no_leak_grok.stdout).unwrap();
    assert_eq!(j1["result"]["abstained"], true);

    // 2. XAI_API_KEY must NOT be sent to OpenAI (--model openai/gpt-4o-mini -> abstains as unconfigured).
    let out_no_leak_openai = Command::new(bin())
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path())
        .env("MUDROOM_DISABLE_KEYCHAIN", "1")
        .env_remove("IMP_CONFIG_PATH")
        .env_remove("OPENAI_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .env_remove("GOOGLE_API_KEY")
        .env_remove("MUDROOM_VLM_ENDPOINT")
        .env_remove("MUDROOM_VLM_API_KEY")
        .env_remove("MUDROOM_VLM_DIALECT")
        .env_remove("MUDROOM_VLM_MODEL")
        .env("XAI_API_KEY", "xai-never-send-to-openai")
        .args([
            "ai",
            "run",
            ask_js.to_str().unwrap(),
            "--lib",
            lib_path.to_str().unwrap(),
            "--model",
            "openai/gpt-4o-mini",
            "--oracle",
            "vlm",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out_no_leak_openai.status.success(),
        "{}",
        String::from_utf8_lossy(&out_no_leak_openai.stderr)
    );
    let j2: Value = serde_json::from_slice(&out_no_leak_openai.stdout).unwrap();
    assert_eq!(j2["result"]["abstained"], true);

    // 3. Loopback MUDROOM_VLM_ENDPOINT without MUDROOM_VLM_API_KEY stays keyless (never leaks OPENAI_API_KEY)
    //    AND normalizes full `/v1/chat/completions` URL.
    let oai_srv = tiny_http::Server::http("127.0.0.1:0").expect("bind loopback openai");
    let oai_addr = oai_srv.server_addr().to_ip().unwrap();
    let oai_ep = format!("http://{oai_addr}/v1/chat/completions");
    let seen_auth = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
    let seen_auth_srv = std::sync::Arc::clone(&seen_auth);
    let seen_url = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
    let seen_url_srv = std::sync::Arc::clone(&seen_url);
    let t_oai = std::thread::spawn(move || {
        let req = oai_srv
            .recv_timeout(std::time::Duration::from_secs(15))
            .expect("recv oai")
            .expect("expected oai req");
        *seen_url_srv.lock().unwrap() = Some(req.url().to_string());
        let auth = req
            .headers()
            .iter()
            .find(|h| h.field.equiv("authorization"))
            .map(|h| h.value.as_str().to_string());
        *seen_auth_srv.lock().unwrap() = auth;
        let reply = serde_json::json!({
            "choices": [{ "message": { "content": "{\"ok\":true}" } }]
        });
        let _ = req.respond(tiny_http::Response::from_string(reply.to_string()));
    });
    let out_loopback = Command::new(bin())
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path())
        .env("MUDROOM_DISABLE_KEYCHAIN", "1")
        .env_remove("IMP_CONFIG_PATH")
        .env_remove("MUDROOM_VLM_API_KEY")
        .env_remove("MUDROOM_VLM_MODEL")
        .env("OPENAI_API_KEY", "sk-ambient-must-not-leak-to-loopback")
        .env("XAI_API_KEY", "xai-ambient-must-not-leak-to-loopback")
        .env("MUDROOM_VLM_ENDPOINT", &oai_ep)
        .env("MUDROOM_VLM_DIALECT", "openai_compatible")
        .args([
            "ai",
            "run",
            ask_js.to_str().unwrap(),
            "--lib",
            lib_path.to_str().unwrap(),
            "--oracle",
            "vlm",
            "--json",
        ])
        .output()
        .unwrap();
    t_oai.join().unwrap();
    assert!(
        out_loopback.status.success(),
        "{}",
        String::from_utf8_lossy(&out_loopback.stderr)
    );
    assert_eq!(
        seen_url.lock().unwrap().as_deref(),
        Some("/v1/chat/completions")
    );
    assert!(
        seen_auth.lock().unwrap().is_none(),
        "loopback MUDROOM_VLM_ENDPOINT must not inherit ambient OPENAI_API_KEY"
    );

    // 4. Custom `[gemini].api_key_env` in IMP_CONFIG_PATH + full `/v1beta/models/...:generateContent?key=old`
    let gem_srv = tiny_http::Server::http("127.0.0.1:0").expect("bind gemini custom env");
    let gem_addr = gem_srv.server_addr().to_ip().unwrap();
    let seen_gem_key = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
    let seen_gem_key_srv = std::sync::Arc::clone(&seen_gem_key);
    let t_gem = std::thread::spawn(move || {
        let req = gem_srv
            .recv_timeout(std::time::Duration::from_secs(15))
            .expect("recv gem")
            .expect("expected gem req");
        let key = req
            .headers()
            .iter()
            .find(|h| h.field.equiv("x-goog-api-key"))
            .map(|h| h.value.as_str().to_string());
        *seen_gem_key_srv.lock().unwrap() = key;
        let reply = serde_json::json!({
            "candidates": [{ "content": { "parts": [{ "text": "{\"ok\":true}" }] } }]
        });
        let _ = req.respond(tiny_http::Response::from_string(reply.to_string()));
    });
    let imp_cfg = tmp.path().join("impromptu_custom.toml");
    std::fs::write(
        &imp_cfg,
        format!(
            r#"
[gemini]
default_model = "gemini-2.5-flash"
base_url = "http://{gem_addr}/v1beta"
api_key_env = "MUDROOM_TEST_CUSTOM_GEM_KEY"
"#
        ),
    )
    .unwrap();
    let out_custom_env = Command::new(bin())
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path())
        .env("MUDROOM_DISABLE_KEYCHAIN", "1")
        .env("IMP_CONFIG_PATH", &imp_cfg)
        .env("MUDROOM_TEST_CUSTOM_GEM_KEY", "AIzaCustomEnvKey987654")
        .env_remove("MUDROOM_VLM_ENDPOINT")
        .env_remove("MUDROOM_VLM_API_KEY")
        .env_remove("MUDROOM_VLM_DIALECT")
        .env_remove("MUDROOM_VLM_MODEL")
        .args([
            "ai",
            "run",
            ask_js.to_str().unwrap(),
            "--lib",
            lib_path.to_str().unwrap(),
            "--oracle",
            "vlm",
            "--json",
        ])
        .output()
        .unwrap();
    t_gem.join().unwrap();
    assert!(
        out_custom_env.status.success(),
        "{}",
        String::from_utf8_lossy(&out_custom_env.stderr)
    );
    assert_eq!(
        seen_gem_key.lock().unwrap().as_deref(),
        Some("AIzaCustomEnvKey987654")
    );

    // 5. Malformed IMP_CONFIG_PATH fails closed, bare MUDROOM_VLM_API_KEY fails closed, and
    //    `--oracle vlm --interactive` fails closed.
    let bad_cfg = tmp.path().join("bad_impromptu.toml");
    std::fs::write(&bad_cfg, "[gemini\nbroken =").unwrap();
    let bad_cfg_out = Command::new(bin())
        .env("HOME", tmp.path())
        .env("MUDROOM_DISABLE_KEYCHAIN", "1")
        .env("IMP_CONFIG_PATH", &bad_cfg)
        .args([
            "ai",
            "run",
            ask_js.to_str().unwrap(),
            "--lib",
            lib_path.to_str().unwrap(),
            "--oracle",
            "vlm",
        ])
        .output()
        .unwrap();
    assert!(!bad_cfg_out.status.success());

    let bare_key_out = Command::new(bin())
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path())
        .env("MUDROOM_DISABLE_KEYCHAIN", "1")
        .env_remove("IMP_CONFIG_PATH")
        .env_remove("MUDROOM_VLM_ENDPOINT")
        .env_remove("MUDROOM_VLM_DIALECT")
        .env_remove("MUDROOM_VLM_MODEL")
        .env("MUDROOM_VLM_API_KEY", "bare-secret-without-provider")
        .args([
            "ai",
            "run",
            ask_js.to_str().unwrap(),
            "--lib",
            lib_path.to_str().unwrap(),
            "--oracle",
            "vlm",
        ])
        .output()
        .unwrap();
    assert!(!bare_key_out.status.success());

    let conflict_flags = Command::new(bin())
        .args([
            "ai",
            "run",
            ask_js.to_str().unwrap(),
            "--lib",
            lib_path.to_str().unwrap(),
            "--oracle",
            "vlm",
            "--interactive",
        ])
        .output()
        .unwrap();
    assert!(!conflict_flags.status.success());
}
