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
fn cli_agent_burst_cull_proposal_accept_undo_and_workflow_trust() {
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

    // 1. `mud agent workflow list` & `inspect`
    let list_out = Command::new(bin())
        .args([
            "agent",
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
            "agent",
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

    // 2. `mud agent run burst-cull --lib ...` -> `mud proposal list` -> `accept` -> `undo-batch`
    let run_out = Command::new(bin())
        .args([
            "agent",
            "run",
            "burst-cull",
            "--lib",
            lib_path.to_str().unwrap(),
            "--query",
            "all",
            "--param",
            "burst_window_ms=5000",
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
            "agent",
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
            "agent",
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
            "agent",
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
            "agent",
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
            "agent",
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
            "agent",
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
            "agent",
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
