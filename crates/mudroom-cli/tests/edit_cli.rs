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

fn write_png(path: &Path, rgb: [f32; 3]) {
    let frame =
        DecodedLinearFrame::new(24, 24, vec![[rgb[0], rgb[1], rgb[2], 1.0]; 24 * 24]).unwrap();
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
fn cli_edit_people_and_publish_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let lib_path = tmp.path().join("lib.sqlite");
    let media_dir = tmp.path().join("media");
    let out_dir = tmp.path().join("out");
    let sheet_path = tmp.path().join("sheet.png");
    let xmp_path = tmp.path().join("a.xmp");
    std::fs::create_dir_all(&media_dir).unwrap();
    write_png(&media_dir.join("a.png"), [0.15, 0.14, 0.13]);
    write_png(&media_dir.join("b.png"), [0.22, 0.20, 0.19]);

    let lib = LibraryStore::init(&lib_path, LibraryInitOptions::default()).unwrap();
    let (mut clock, now_ms) = lib.next_clock().unwrap();
    let a_id = AssetId(blake3::hash(b"cli-a"));
    let b_id = AssetId(blake3::hash(b"cli-b"));
    let dir_uri = EndpointUri::parse(&format!("file://{}", media_dir.display())).unwrap();
    let evs = vec![
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::UpsertAsset {
                asset_id: a_id,
                byte_len: None,
                format: Some("png".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::UpsertLocation {
                asset_id: a_id,
                binding: LocationBinding {
                    endpoint_uri: dir_uri.clone(),
                    rel_path: RelPath::parse("a.png").unwrap(),
                    role: LocationRole::Original,
                    present: true,
                    byte_len: None,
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
                byte_len: None,
                format: Some("png".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::UpsertLocation {
                asset_id: b_id,
                binding: LocationBinding {
                    endpoint_uri: dir_uri,
                    rel_path: RelPath::parse("b.png").unwrap(),
                    role: LocationRole::Original,
                    present: true,
                    byte_len: None,
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
    ];
    lib.append_events(&evs).unwrap();
    drop(lib);

    // 1. `mud edit apply --dry-run --json` + commit
    let dry = Command::new(bin())
        .args([
            "edit",
            "apply",
            "--library",
            lib_path.to_str().unwrap(),
            "--ev-rel",
            "0.5",
            "--contrast-rel",
            "12",
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_v: Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(dry_v["summary"]["would_update"], 2);

    let commit = Command::new(bin())
        .args([
            "edit",
            "apply",
            "--library",
            lib_path.to_str().unwrap(),
            "--ev-rel",
            "0.5",
            "--contrast-rel",
            "12",
            "--contact-sheet",
            sheet_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        commit.status.success(),
        "{}",
        String::from_utf8_lossy(&commit.stderr)
    );
    let commit_v: Value = serde_json::from_slice(&commit.stdout).unwrap();
    assert_eq!(commit_v["updated"], 2);
    assert!(sheet_path.is_file());
    let batch_id = commit_v["batch_id"].as_str().unwrap().to_owned();

    // 2. `mud edit variants {fork, list, promote, delete}`
    let fork = Command::new(bin())
        .args([
            "edit",
            "variants",
            "fork",
            "--library",
            lib_path.to_str().unwrap(),
            "--assets",
            &a_id.to_hex(),
            "bw",
            "--name",
            "B&W",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        fork.status.success(),
        "{}",
        String::from_utf8_lossy(&fork.stderr)
    );

    let list_v = Command::new(bin())
        .args([
            "edit",
            "variants",
            "list",
            "--library",
            lib_path.to_str().unwrap(),
            "--assets",
            &a_id.to_hex(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(list_v.status.success());
    let list_json: Value = serde_json::from_slice(&list_v.stdout).unwrap();
    assert_eq!(list_json[0]["variants"].as_array().unwrap().len(), 2);

    // 3. `mud edit undo-batch`
    let undo = Command::new(bin())
        .args([
            "edit",
            "undo-batch",
            &batch_id,
            "--library",
            lib_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        undo.status.success(),
        "{}",
        String::from_utf8_lossy(&undo.stderr)
    );
    let undo_v: Value = serde_json::from_slice(&undo.stdout).unwrap();
    assert_eq!(undo_v["removed_variants"], 2);
    // Undo the undo (redo) restores both variants via `restored_variants`.
    let redo_id = undo_v["undo_batch_id"].as_str().unwrap();
    let redo = Command::new(bin())
        .args([
            "edit",
            "undo-batch",
            redo_id,
            "--library",
            lib_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        redo.status.success(),
        "{}",
        String::from_utf8_lossy(&redo.stderr)
    );
    let redo_v: Value = serde_json::from_slice(&redo.stdout).unwrap();
    assert_eq!(redo_v["restored_variants"], 2);

    // 4. `mud lib query --person` (add-region, --list-people, sync-xmp)
    let add_reg = Command::new(bin())
        .args([
            "lib",
            "query",
            "--library",
            lib_path.to_str().unwrap(),
            "--assets",
            &a_id.to_hex(),
            "--person",
            "add-region:r1@0.1,0.2,0.3,0.4:alice:Alice",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        add_reg.status.success(),
        "{}",
        String::from_utf8_lossy(&add_reg.stderr)
    );

    let ppl_list = Command::new(bin())
        .args([
            "lib",
            "query",
            "--library",
            lib_path.to_str().unwrap(),
            "--list-people",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(ppl_list.status.success());
    let ppl_v: Value = serde_json::from_slice(&ppl_list.stdout).unwrap();
    assert_eq!(ppl_v["people"][0]["region_count"], 1);

    let sync_xmp = Command::new(bin())
        .args([
            "lib",
            "query",
            "--library",
            lib_path.to_str().unwrap(),
            "--assets",
            &a_id.to_hex(),
            "--person",
            &format!("sync-xmp:{}", xmp_path.display()),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(sync_xmp.status.success());
    assert!(
        std::fs::read_to_string(&xmp_path)
            .unwrap()
            .contains("mwg-rs:Regions")
    );

    // 5. `mud lib export` (run 1 exports 2, run 2 skips 2 unchanged)
    let dest_uri = format!("file://{}", out_dir.display());
    let pub1 = Command::new(bin())
        .args([
            "lib",
            "export",
            "--to",
            &dest_uri,
            "--library",
            lib_path.to_str().unwrap(),
            "--format",
            "png",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        pub1.status.success(),
        "{}",
        String::from_utf8_lossy(&pub1.stderr)
    );
    let pub1_v: Value = serde_json::from_slice(&pub1.stdout).unwrap();
    assert_eq!(pub1_v["published"], 2);

    let pub2 = Command::new(bin())
        .args([
            "lib",
            "export",
            "--to",
            &dest_uri,
            "--library",
            lib_path.to_str().unwrap(),
            "--format",
            "png",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(pub2.status.success());
    let pub2_v: Value = serde_json::from_slice(&pub2.stdout).unwrap();
    assert_eq!(pub2_v["published"], 0);
    assert_eq!(pub2_v["skipped_unchanged"], 2);

    // 6. R1 CLI contracts: --ndjson, nonexistent --catalog zero-write, --dry-run --save-style zero-write,
    // invalid --lut rejection, and --metadata-policy strip-all omitting sidecar .xmp.
    let ndjson_out = Command::new(bin())
        .args([
            "edit",
            "--ndjson",
            "apply",
            "--library",
            lib_path.to_str().unwrap(),
            "--ev",
            "0.25",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(
        ndjson_out.status.success(),
        "{}",
        String::from_utf8_lossy(&ndjson_out.stderr)
    );
    let ndjson_lines: Vec<Value> = String::from_utf8_lossy(&ndjson_out.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(ndjson_lines.len(), 3); // 2 items + 1 summary
    assert_eq!(ndjson_lines[2]["kind"], "summary");

    let missing_db = tmp.path().join("does_not_exist.db");
    let missing_out = Command::new(bin())
        .args([
            "edit",
            "apply",
            "--library",
            missing_db.to_str().unwrap(),
            "--ev",
            "0.1",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(!missing_out.status.success());
    assert!(!missing_db.exists());

    let styled_path = media_dir.join("styled_cli.png");
    write_png(&styled_path, [0.8, 0.7, 0.5]);
    let save_style_path = tmp.path().join("never_written_style.toml");
    let dry_style = Command::new(bin())
        .args([
            "edit",
            "apply-style",
            "--library",
            lib_path.to_str().unwrap(),
            "--fit-pairs",
            &format!(
                "{}:{}",
                media_dir.join("a.png").display(),
                styled_path.display()
            ),
            "--save-style",
            save_style_path.to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(
        dry_style.status.success(),
        "{}",
        String::from_utf8_lossy(&dry_style.stderr)
    );
    assert!(!save_style_path.exists());

    let bad_lut_path = tmp.path().join("bad.cube");
    std::fs::write(&bad_lut_path, b"NOT_A_VALID_CUBE_LUT\n").unwrap();
    let bad_lut_out = Command::new(bin())
        .args([
            "edit",
            "apply-style",
            "--library",
            lib_path.to_str().unwrap(),
            "--lut",
            bad_lut_path.to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(!bad_lut_out.status.success());

    let strip_dir = tmp.path().join("out_strip");
    let strip_uri = format!("file://{}", strip_dir.display());
    let strip_pub = Command::new(bin())
        .args([
            "lib",
            "export",
            "--to",
            &strip_uri,
            "--library",
            lib_path.to_str().unwrap(),
            "--format",
            "png",
            "--metadata-policy",
            "strip-all",
            "--write-sidecar-xmp",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        strip_pub.status.success(),
        "{}",
        String::from_utf8_lossy(&strip_pub.stderr)
    );
    assert!(strip_dir.join("a.png").is_file());
    assert!(!strip_dir.join("a.xmp").exists());
}

#[test]
fn cli_rpc_proposal_and_undo_sync_end_to_end() {
    use std::io::Write;
    use std::process::Stdio;

    let tmp = TempDir::new().unwrap();
    let lib_path = tmp.path().join("lib.sqlite");
    let media_dir = tmp.path().join("media");
    std::fs::create_dir_all(&media_dir).unwrap();
    write_png(&media_dir.join("a.png"), [0.25, 0.25, 0.25]);

    let lib = LibraryStore::init(&lib_path, LibraryInitOptions::default()).unwrap();
    let (mut clock, now_ms) = lib.next_clock().unwrap();
    let a_id = AssetId(blake3::hash(b"cli-prop-a"));
    let dir_uri = EndpointUri::parse(&format!("file://{}", media_dir.display())).unwrap();
    let evs = vec![
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::UpsertAsset {
                asset_id: a_id,
                byte_len: None,
                format: Some("png".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::UpsertLocation {
                asset_id: a_id,
                binding: LocationBinding {
                    endpoint_uri: dir_uri,
                    rel_path: RelPath::parse("a.png").unwrap(),
                    role: LocationRole::Original,
                    present: true,
                    byte_len: None,
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
    ];
    lib.append_events(&evs).unwrap();
    drop(lib);

    // 1. `mud rpc` stdio JSON-RPC 2.0 stages a proposal
    let mut rpc_child = Command::new(bin())
        .args(["rpc", "--library", lib_path.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = rpc_child.stdin.take().unwrap();
        let req1 = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "proposals.stage",
            "params": {
                "input": {
                    "title": "CLI Batch 1",
                    "ops": [
                        { "asset_id": a_id.to_hex(), "op_kind": "set_flag", "value": "pick" }
                    ]
                }
            }
        });
        let req2 = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "proposals.stage",
            "params": {
                "input": {
                    "title": "CLI Batch 2",
                    "ops": [
                        { "asset_id": a_id.to_hex(), "op_kind": "set_rating", "value": 3 }
                    ]
                }
            }
        });
        writeln!(stdin, "{req1}").unwrap();
        writeln!(stdin, "{req2}").unwrap();
    }
    let rpc_out = rpc_child.wait_with_output().unwrap();
    assert!(rpc_out.status.success());
    let lines: Vec<Value> = String::from_utf8_lossy(&rpc_out.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    let pid1 = lines[0]["result"]["proposal_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let pid2 = lines[1]["result"]["proposal_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // 2. `mud proposal list` & `diff` & `accept`
    let list_out = Command::new(bin())
        .args([
            "proposal",
            "list",
            "--status",
            "staged",
            "--library",
            lib_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(list_out.status.success());
    let list_json: Value = serde_json::from_slice(&list_out.stdout).unwrap();
    assert_eq!(list_json["proposals"].as_array().unwrap().len(), 2);

    let diff_out = Command::new(bin())
        .args([
            "proposal",
            "diff",
            &pid1,
            "--library",
            lib_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(diff_out.status.success());
    let diff_json: Value = serde_json::from_slice(&diff_out.stdout).unwrap();
    assert_eq!(diff_json["counts"]["picks"], 1);

    let accept_out = Command::new(bin())
        .args([
            "proposal",
            "accept",
            &pid1,
            "--on-conflict",
            "abort",
            "--library",
            lib_path.to_str().unwrap(),
            "--agent",
        ])
        .output()
        .unwrap();
    assert!(accept_out.status.success());
    let accept_json: Value = serde_json::from_slice(&accept_out.stdout).unwrap();
    let batch_id = accept_json["batch_id"].as_str().unwrap().to_owned();

    // 3. `mud edit undo-batch` syncs ProposalStatus::Reverted in local.sqlite
    let undo_out = Command::new(bin())
        .args([
            "edit",
            "undo-batch",
            &batch_id,
            "--library",
            lib_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(undo_out.status.success());
    let undo_json: Value = serde_json::from_slice(&undo_out.stdout).unwrap();
    assert_eq!(undo_json["reverted_proposal_id"], pid1);

    let rev_out = Command::new(bin())
        .args([
            "proposal",
            "list",
            "--status",
            "reverted",
            "--library",
            lib_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(rev_out.status.success());
    let rev_json: Value = serde_json::from_slice(&rev_out.stdout).unwrap();
    assert_eq!(rev_json["proposals"].as_array().unwrap().len(), 1);

    // 4. `mud proposal discard`
    let disc_out = Command::new(bin())
        .args([
            "proposal",
            "discard",
            &pid2,
            "--library",
            lib_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(disc_out.status.success());
    let disc_json: Value = serde_json::from_slice(&disc_out.stdout).unwrap();
    assert_eq!(disc_json["status"]["status"], "discarded");
}
