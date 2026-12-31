use std::{fs, path::Path, process::Command};

use mudroom_catalog::{
    ActorId, CatalogEvent, CatalogExporter, CatalogImporter, CatalogOp, ExportOptions,
    ExportTarget, HlcClock, ImportOptions, ImportSource, LibraryInitOptions, LibraryStore,
    LightroomAdapter, TagPath, XmpSidecarAdapter, push_to_remote,
};
use mudroom_core::{AssetId, EndpointUri, MudroomConfig, RepoBackendKind, RepoRemote, RepoRole};
use serde_json::Value;
use tempfile::TempDir;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_mud")
}

fn create_min_lrcat(dir: &Path) -> std::path::PathBuf {
    let media_dir = dir.join("raws");
    fs::create_dir_all(&media_dir).unwrap();
    fs::write(media_dir.join("DSC_0001.NEF"), b"NIKON-NEF-SAMPLE-1").unwrap();
    fs::write(
        media_dir.join("DSC_0001.NEF.xmp"),
        r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/"><rdf:Description rdf:about="" xmp:Rating="5" xmp:Label="Red" crs:Exposure2012="0.5"/></rdf:RDF></x:xmpmeta>"#,
    )
    .unwrap();

    let out = XmpSidecarAdapter
        .import(
            &ImportSource::Path(media_dir),
            &ImportOptions::new(ActorId::parse("cli-seed").unwrap(), "shoot"),
        )
        .unwrap();

    let db = dir.join("shoot.lrcat");
    LightroomAdapter
        .export(
            &out.state,
            &ExportTarget::Path(db.clone()),
            &ExportOptions {
                allow_db_copy_write: true,
                ..Default::default()
            },
        )
        .unwrap();
    db
}

#[test]
fn cli_catalog_init_inspect_convert_merge_verify_and_lock_safety() {
    let tmp = TempDir::new().unwrap();
    let cat_init = tmp.path().join("empty.mudroom.cat.json");
    let lrcat = create_min_lrcat(tmp.path());

    // 1. `mud lib init` (canonical .mudroom.cat.json)
    let out = Command::new(bin())
        .args(["lib", "init"])
        .arg(&cat_init)
        .args(["--id", "cli-test", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["catalog_id"], "cli-test");
    assert_eq!(v["schema_version"], 1);

    // 2. Lock check on `convert --inspect` + `--ignore-locks`
    let lock = tmp.path().join("shoot.lrcat-lock");
    fs::write(&lock, b"locked").unwrap();
    let blocked = Command::new(bin())
        .args(["lib", "convert", "--inspect"])
        .arg(&lrcat)
        .arg("--json")
        .output()
        .unwrap();
    assert!(!blocked.status.success());

    let unlocked = Command::new(bin())
        .args(["lib", "convert"])
        .arg(&lrcat)
        .args(["--ignore-locks", "--json"])
        .output()
        .unwrap();
    assert!(
        unlocked.status.success(),
        "{}",
        String::from_utf8_lossy(&unlocked.stderr)
    );
    let insp: Value = serde_json::from_slice(&unlocked.stdout).unwrap();
    assert_eq!(insp["assets"], 1);
    assert_eq!(insp["format"], "lightroom");
    fs::remove_file(&lock).unwrap();

    // 3. `mud lib convert` dry-run + live star conversions (Lightroom -> Canonical -> Capture One -> XMP)
    let c1_dir = tmp.path().join("c1_xmp");
    let dry = Command::new(bin())
        .args(["lib", "convert"])
        .arg(&lrcat)
        .arg(&c1_dir)
        .args([
            "--from",
            "lightroom",
            "--to",
            "capture-one",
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
    assert!(!c1_dir.exists());
    let dry_json: Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(dry_json["export"]["dry_run"], true);
    assert_eq!(
        dry_json["export"]["judgment_calls"]
            .as_array()
            .unwrap()
            .len(),
        6
    );

    let canon_path = tmp.path().join("converted.mudroom.cat.json");
    let conv_canon = Command::new(bin())
        .args(["lib", "convert"])
        .arg(&lrcat)
        .arg(&canon_path)
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        conv_canon.status.success(),
        "{}",
        String::from_utf8_lossy(&conv_canon.stderr)
    );
    assert!(canon_path.is_file());

    let c1_db = tmp.path().join("exported.cocatalogdb");
    let conv_c1 = Command::new(bin())
        .args(["lib", "convert"])
        .arg(&canon_path)
        .arg(&c1_db)
        .args(["--allow-db-copy-write", "--json"])
        .output()
        .unwrap();
    assert!(
        conv_c1.status.success(),
        "{}",
        String::from_utf8_lossy(&conv_c1.stderr)
    );
    assert!(c1_db.is_file());

    // 4. `mud lib sync --from` & `mud lib status --verify`
    let merged = tmp.path().join("merged.mudroom.cat.json");
    let merge_out = Command::new(bin())
        .args(["lib", "sync", "--from"])
        .arg(&cat_init)
        .arg("--from")
        .arg(&canon_path)
        .arg("--out")
        .arg(&merged)
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        merge_out.status.success(),
        "{}",
        String::from_utf8_lossy(&merge_out.stderr)
    );
    let merge_json: Value = serde_json::from_slice(&merge_out.stdout).unwrap();
    assert_eq!(merge_json["assets"], 1);

    let verify_out = Command::new(bin())
        .args(["lib", "status", "--verify"])
        .arg(&merged)
        .args(["--strict", "--json"])
        .output()
        .unwrap();
    assert!(
        verify_out.status.success(),
        "{}",
        String::from_utf8_lossy(&verify_out.stderr)
    );
    let verify_json: Value = serde_json::from_slice(&verify_out.stdout).unwrap();
    assert_eq!(verify_json["ok"], true);
}

#[test]
fn cli_catalog_converts_all_six_ecosystem_formats_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let media_dir = tmp.path().join("media");
    fs::create_dir_all(&media_dir).unwrap();
    fs::write(media_dir.join("DSC_0100.NEF"), b"NIKON-NEF-SIX-ECOSYSTEM").unwrap();
    fs::write(
        media_dir.join("DSC_0100.NEF.xmp"),
        r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
          xmlns:xmp="http://ns.adobe.com/xap/1.0/"
          xmlns:dc="http://purl.org/dc/elements/1.1/"
          xmlns:lr="http://ns.adobe.com/lightroom/1.0/"
          xmlns:photoshop="http://ns.adobe.com/photoshop/1.0/"
          xmlns:mudroom="https://mudroom.dev/ns/1.0/">
  <rdf:Description rdf:about=""
   xmp:Rating="5"
   xmp:Label="Green"
   mudroom:Flag="pick"
   photoshop:City="Kyoto">
   <dc:title><rdf:Alt><rdf:li xml:lang="x-default">Bamboo Grove</rdf:li></rdf:Alt></dc:title>
   <lr:hierarchicalSubject><rdf:Bag><rdf:li>Trip|Japan|Kyoto</rdf:li></rdf:Bag></lr:hierarchicalSubject>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>"#,
    )
    .unwrap();

    // Seed Canonical JSON from XMP
    let canon_seed = tmp.path().join("seed.mudroom.cat.json");
    let seed_out = Command::new(bin())
        .args(["lib", "convert"])
        .arg(&media_dir)
        .arg(&canon_seed)
        .args(["--from", "xmp", "--to", "canonical", "--json"])
        .output()
        .unwrap();
    assert!(
        seed_out.status.success(),
        "{}",
        String::from_utf8_lossy(&seed_out.stderr)
    );

    // Export Canonical -> all 6 ecosystem formats via CLI
    let lr_db = tmp.path().join("out.lrcat");
    let c1_db = tmp.path().join("out.cocatalogdb");
    let dt_db = tmp.path().join("library.db");
    let dk_db = tmp.path().join("digikam4.db");
    let pm_dir = tmp.path().join("pm_xmp");
    let ap_dir = tmp.path().join("apple_export");

    for (dst, to_fmt, extra) in [
        (&lr_db, "lightroom", vec!["--allow-db-copy-write"]),
        (&c1_db, "capture-one", vec!["--allow-db-copy-write"]),
        (&dt_db, "darktable", vec!["--allow-db-copy-write"]),
        (&dk_db, "digikam", vec!["--allow-db-copy-write"]),
        (&pm_dir, "photo-mechanic", vec![]),
        (&ap_dir, "apple-photos", vec![]),
    ] {
        let mut cmd = Command::new(bin());
        cmd.args(["lib", "convert"])
            .arg(&canon_seed)
            .arg(dst)
            .args(["--from", "canonical", "--to", to_fmt, "--json"]);
        for flag in extra {
            cmd.arg(flag);
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "convert to {to_fmt} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(rep["import"]["assets_processed"], 1);
    }

    // Inspect, verify, and convert each of the 6 formats back to Canonical (testing path inference + explicit --from)
    for (idx, (src, from_fmt)) in [
        (&lr_db, "lightroom"),
        (&c1_db, "capture-one"),
        (&dt_db, "darktable"),
        (&dk_db, "digikam"),
        (&pm_dir, "photo-mechanic"),
        (&ap_dir, "apple-photos"),
    ]
    .into_iter()
    .enumerate()
    {
        let insp = Command::new(bin())
            .args(["lib", "convert", "--inspect"])
            .arg(src)
            .args(["--from", from_fmt, "--json"])
            .output()
            .unwrap();
        assert!(
            insp.status.success(),
            "inspect {from_fmt} failed: {}",
            String::from_utf8_lossy(&insp.stderr)
        );
        let insp_v: Value = serde_json::from_slice(&insp.stdout).unwrap();
        assert_eq!(insp_v["assets"], 1);

        let ver = Command::new(bin())
            .args(["lib", "status", "--verify"])
            .arg(src)
            .args(["--from", from_fmt, "--json"])
            .output()
            .unwrap();
        assert!(
            ver.status.success(),
            "verify {from_fmt} failed: {}",
            String::from_utf8_lossy(&ver.stderr)
        );
        let ver_v: Value = serde_json::from_slice(&ver.stdout).unwrap();
        assert_eq!(ver_v["ok"], true);

        let back_canon = tmp.path().join(format!("back_{idx}.mudroom.cat.json"));
        let conv_back = Command::new(bin())
            .args(["lib", "convert"])
            .arg(src)
            .arg(&back_canon)
            .args(["--from", from_fmt, "--to", "canonical", "--json"])
            .output()
            .unwrap();
        assert!(
            conv_back.status.success(),
            "convert back from {from_fmt} failed: {}",
            String::from_utf8_lossy(&conv_back.stderr)
        );
        let back_v: Value = serde_json::from_slice(&conv_back.stdout).unwrap();
        assert_eq!(back_v["import"]["assets_processed"], 1);
    }

    // Cross-ecosystem CLI conversion: darktable library.db (inferred) -> digikam4.db (inferred)
    let dt_to_dk = tmp.path().join("cross").join("digikam4.db");
    let cross = Command::new(bin())
        .args(["lib", "convert"])
        .arg(&dt_db)
        .arg(&dt_to_dk)
        .args(["--allow-db-copy-write", "--json"])
        .output()
        .unwrap();
    assert!(
        cross.status.success(),
        "darktable -> digikam failed: {}",
        String::from_utf8_lossy(&cross.stderr)
    );
    let cross_v: Value = serde_json::from_slice(&cross.stdout).unwrap();
    assert_eq!(cross_v["source_format"], "darktable");
    assert_eq!(
        cross_v["target_format"],
        serde_json::to_value(mudroom_catalog::CatalogFormat::DigiKam).unwrap()
    );
}

#[test]
fn cli_catalog_search_lib_sync_and_secret_redaction() {
    let tmp = TempDir::new().unwrap();
    let hub_dir = tmp.path().join("hub-store");
    fs::create_dir_all(&hub_dir).unwrap();
    let hub_uri = EndpointUri::parse(&format!("file://{}", hub_dir.display())).unwrap();
    let hub_remote = RepoRemote {
        name: "origin".to_owned(),
        catalog_id: "cli-sync-shoot".to_owned(),
        kind: RepoBackendKind::TransportBundle,
        redacted_uri: hub_uri.as_str().to_owned(),
        auth_env: None,
        role: RepoRole::PrimaryHub,
        auto_sync: true,
        priority: 10,
    };
    let seed_lib = LibraryStore::init(
        tmp.path().join("seed/library.sqlite"),
        LibraryInitOptions {
            catalog_id: Some("cli-sync-shoot".to_owned()),
            library_id: None,
            actor_id: Some(ActorId::parse("hub-seed").unwrap()),
            force: true,
        },
    )
    .unwrap();

    let aid1 = AssetId(blake3::hash(b"cli-kyoto-asset-1"));
    let mut seed_clock = HlcClock::new(ActorId::parse("hub-seed").unwrap(), 1_700_000_000_000);
    let seed_events = vec![
        CatalogEvent::new(
            seed_clock.tick(1_700_000_000_001),
            CatalogOp::UpsertAsset {
                asset_id: aid1,
                byte_len: Some(25_000_000),
                format: Some("RAF".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            seed_clock.tick(1_700_000_000_002),
            CatalogOp::SetTitle {
                asset_id: aid1,
                title: Some("Arashiyama Morning".to_owned()),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            seed_clock.tick(1_700_000_000_003),
            CatalogOp::AddTag {
                asset_id: aid1,
                tag: TagPath::parse("Trip|Japan|Kyoto").unwrap(),
            },
        )
        .unwrap(),
    ];
    seed_lib.append_events(&seed_events).unwrap();
    push_to_remote(&seed_lib, &hub_remote, &MudroomConfig::default()).unwrap();

    // 1. `mud lib init file://...`
    let local_db = tmp.path().join("field/library.sqlite");
    let co_out = Command::new(bin())
        .args(["lib", "init", hub_uri.as_str()])
        .arg(&local_db)
        .args(["--actor", "field-cli", "--json"])
        .output()
        .unwrap();
    assert!(
        co_out.status.success(),
        "{}",
        String::from_utf8_lossy(&co_out.stderr)
    );
    let co_json: Value = serde_json::from_slice(&co_out.stdout).unwrap();
    assert_eq!(co_json["local_assets"], 1);

    // 2. `mud lib query` before & after deleting library.sqlite + `mud lib sync --pull --rebuild`
    let search_before = Command::new(bin())
        .args(["lib", "query", "Kyoto", "--library"])
        .arg(&local_db)
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        search_before.status.success(),
        "{}",
        String::from_utf8_lossy(&search_before.stderr)
    );
    let sb_json: Value = serde_json::from_slice(&search_before.stdout).unwrap();
    assert_eq!(sb_json["backend"], "sqlite_library");
    assert_eq!(sb_json["total"], 1);

    fs::remove_file(&local_db).unwrap();
    let rebuild_out = Command::new(bin())
        .args(["lib", "sync", "--pull", "--library"])
        .arg(&local_db)
        .args(["--rebuild", "--json"])
        .output()
        .unwrap();
    assert!(
        rebuild_out.status.success(),
        "{}",
        String::from_utf8_lossy(&rebuild_out.stderr)
    );

    let search_after = Command::new(bin())
        .args(["lib", "query", "Kyoto", "--library"])
        .arg(&local_db)
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        search_after.status.success(),
        "{}",
        String::from_utf8_lossy(&search_after.stderr)
    );
    let sa_json: Value = serde_json::from_slice(&search_after.stdout).unwrap();
    assert_eq!(sb_json["hits"], sa_json["hits"]);

    // 3. Offline edit -> `mud lib sync` -> idempotent second sync
    let mut field_clock = HlcClock::new(ActorId::parse("field-cli").unwrap(), 1_700_000_020_000);
    let aid2 = AssetId(blake3::hash(b"cli-field-new-asset-2"));
    let field_ev = CatalogEvent::new(
        field_clock.tick(1_700_000_020_001),
        CatalogOp::UpsertAsset {
            asset_id: aid2,
            byte_len: Some(9_000_000),
            format: Some("DNG".to_owned()),
            pair_key: None,
        },
    )
    .unwrap();
    LibraryStore::open_existing(&local_db)
        .unwrap()
        .append_events(&[field_ev])
        .unwrap();

    let sync1 = Command::new(bin())
        .args(["lib", "sync", "--library"])
        .arg(&local_db)
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        sync1.status.success(),
        "{}",
        String::from_utf8_lossy(&sync1.stderr)
    );
    let s1_json: Value = serde_json::from_slice(&sync1.stdout).unwrap();
    assert_eq!(s1_json[0]["pushed_events"], 1);
    assert_eq!(s1_json[0]["pulled_events"], 0);
    assert_eq!(s1_json[0]["converged"], true);
    assert_eq!(s1_json[0]["local_assets"], 2);

    let sync2 = Command::new(bin())
        .args(["lib", "sync", "--library"])
        .arg(&local_db)
        .arg("--json")
        .output()
        .unwrap();
    assert!(sync2.status.success());
    let s2_json: Value = serde_json::from_slice(&sync2.stdout).unwrap();
    assert_eq!(s2_json[0]["pushed_events"], 0);
    assert_eq!(s2_json[0]["pulled_events"], 0);

    // 4. Secret hygiene: passwords in remote hub URIs must NEVER leak in stderr/stdout
    let fail_hub = Command::new(bin())
        .args([
            "lib",
            "init",
            "https://alice:CliUriSecret99@127.0.0.1:1/mudroom",
        ])
        .arg(tmp.path().join("hub-fail/library.sqlite"))
        .arg("--json")
        .output()
        .unwrap();
    assert!(!fail_hub.status.success());
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&fail_hub.stdout),
        String::from_utf8_lossy(&fail_hub.stderr)
    );
    assert!(
        !combined.contains("CliUriSecret99"),
        "URI secret leaked in CLI output: {combined}"
    );
    let fail_query_hub = Command::new(bin())
        .args([
            "lib",
            "init",
            "https://alice@bad host/mudroom?password=CliQuerySecret99",
        ])
        .arg(tmp.path().join("hub-query-fail/library.sqlite"))
        .arg("--json")
        .output()
        .unwrap();
    assert!(!fail_query_hub.status.success());
    let query_combined = format!(
        "{}{}",
        String::from_utf8_lossy(&fail_query_hub.stdout),
        String::from_utf8_lossy(&fail_query_hub.stderr)
    );
    assert!(
        !query_combined.contains("CliQuerySecret99"),
        "query secret leaked in CLI output: {query_combined}"
    );
    assert!(
        query_combined.contains("[REDACTED]"),
        "expected [REDACTED] in CLI output: {query_combined}"
    );

    // 5. P1.6: Hierarchical pipe-delimited tag search on --hub file://...
    let hub_tag_search = Command::new(bin())
        .args(["lib", "query", "Trip|Japan|Kyoto", "--hub"])
        .arg(hub_uri.as_str())
        .args(["--id", "cli-sync-shoot", "--json"])
        .output()
        .unwrap();
    assert!(
        hub_tag_search.status.success(),
        "{}",
        String::from_utf8_lossy(&hub_tag_search.stderr)
    );
    let hts_json: Value = serde_json::from_slice(&hub_tag_search.stdout).unwrap();
    assert_eq!(hts_json["backend"], "transport");
    assert_eq!(hts_json["total"], 1);

    // 6. P2.1: Negative --min-rating -1 accepted; out-of-range --min-rating 9 rejected
    let neg_rating = Command::new(bin())
        .args(["lib", "query", "", "--library"])
        .arg(&local_db)
        .args(["--min-rating", "-1", "--json"])
        .output()
        .unwrap();
    assert!(
        neg_rating.status.success(),
        "{}",
        String::from_utf8_lossy(&neg_rating.stderr)
    );
    let bad_rating = Command::new(bin())
        .args(["lib", "query", "", "--library"])
        .arg(&local_db)
        .args(["--min-rating", "9", "--json"])
        .output()
        .unwrap();
    assert!(!bad_rating.status.success());

    // 7. P3.1: --cache-db existing.db --rebuild without --library/--hub reports clear error
    let rebuild_err = Command::new(bin())
        .args(["lib", "query", "Kyoto", "--cache-db"])
        .arg(&local_db)
        .args(["--rebuild", "--json"])
        .output()
        .unwrap();
    assert!(!rebuild_err.status.success());
    let rebuild_stderr = String::from_utf8_lossy(&rebuild_err.stderr);
    assert!(
        rebuild_stderr.contains("cannot rebuild cache database"),
        "unexpected stderr: {rebuild_stderr}"
    );
}

#[test]
fn cli_lib_init_merge_sync_and_respects_force() {
    let tmp = TempDir::new().unwrap();
    let lrcat = create_min_lrcat(tmp.path());

    // Merge .lrcat into new SQLite Library -> synthesizes pending events that push cleanly
    let seeded_db = tmp.path().join("seeded/library.sqlite");
    let init = Command::new(bin())
        .args(["lib", "init"])
        .arg(&seeded_db)
        .args(["--actor", "seed-laptop", "--json"])
        .output()
        .unwrap();
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );

    let merged = Command::new(bin())
        .args(["lib", "sync", "--library"])
        .arg(&seeded_db)
        .arg("--from")
        .arg(&lrcat)
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        merged.status.success(),
        "{}",
        String::from_utf8_lossy(&merged.stderr)
    );
    let mv: Value = serde_json::from_slice(&merged.stdout).unwrap();
    assert_eq!(mv["assets_after"], 1);

    let empty_hub_dir = tmp.path().join("empty-hub");
    fs::create_dir_all(&empty_hub_dir).unwrap();
    let empty_hub_uri = format!("file://{}", empty_hub_dir.display());
    assert!(
        Command::new(bin())
            .args([
                "lib",
                "remote",
                "add",
                "origin",
                &empty_hub_uri,
                "--library"
            ])
            .arg(&seeded_db)
            .output()
            .unwrap()
            .status
            .success()
    );
    let synced = Command::new(bin())
        .args(["lib", "sync", "--library"])
        .arg(&seeded_db)
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        synced.status.success(),
        "{}",
        String::from_utf8_lossy(&synced.stderr)
    );
    let synced_v: Value = serde_json::from_slice(&synced.stdout).unwrap();
    assert_eq!(synced_v[0]["converged"], true);
    assert_eq!(synced_v[0]["local_assets"], 1);
    assert!(synced_v[0]["pushed_events"].as_u64().unwrap() > 0);

    // P2.8: re-init into existing file fails without --force, succeeds with --force
    let no_force = Command::new(bin())
        .args(["lib", "init"])
        .arg(&seeded_db)
        .arg("--json")
        .output()
        .unwrap();
    assert!(!no_force.status.success());

    let with_force = Command::new(bin())
        .args(["lib", "init"])
        .arg(&seeded_db)
        .args(["--force", "--json"])
        .output()
        .unwrap();
    assert!(
        with_force.status.success(),
        "{}",
        String::from_utf8_lossy(&with_force.stderr)
    );
    let wf_v: Value = serde_json::from_slice(&with_force.stdout).unwrap();
    assert_eq!(wf_v["assets"], 0);
    assert_eq!(wf_v["pending_local_events"], 0);
}

#[test]
fn cli_catalog_search_dsl_sort_explain_and_actionable_errors() {
    let tmp = TempDir::new().unwrap();
    let cat_dir = tmp.path().join("dsl-hub");
    fs::create_dir_all(&cat_dir).unwrap();
    let hub_uri = EndpointUri::parse(&format!("file://{}", cat_dir.display())).unwrap();
    let hub_remote = RepoRemote {
        name: "origin".to_owned(),
        catalog_id: "dsl-cli".to_owned(),
        kind: RepoBackendKind::TransportBundle,
        redacted_uri: hub_uri.as_str().to_owned(),
        auth_env: None,
        role: RepoRole::PrimaryHub,
        auto_sync: true,
        priority: 10,
    };
    let hub = LibraryStore::init(
        tmp.path().join("dsl-seed/library.sqlite"),
        LibraryInitOptions {
            catalog_id: Some("dsl-cli".to_owned()),
            library_id: None,
            actor_id: Some(ActorId::parse("cli-seed").unwrap()),
            force: true,
        },
    )
    .unwrap();

    let aid1 = AssetId(blake3::hash(b"dsl-cli-kyoto-1"));
    let aid2 = AssetId(blake3::hash(b"dsl-cli-tokyo-2"));
    let mut clock = HlcClock::new(ActorId::parse("cli-seed").unwrap(), 1_700_000_000_000);
    let events = vec![
        CatalogEvent::new(
            clock.tick(1_700_000_000_001),
            CatalogOp::UpsertAsset {
                asset_id: aid1,
                byte_len: Some(25_000_000),
                format: Some("RAF".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_002),
            CatalogOp::SetRating {
                asset_id: aid1,
                rating: mudroom_catalog::Rating::new(5).unwrap(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_003),
            CatalogOp::SetCaptureInfo {
                asset_id: aid1,
                capture_time: Some("2026-06-15T18:30:00Z".to_owned()),
                camera_make: None,
                camera_model: None,
                lens: None,
                orientation: None,
                gps: Some(mudroom_catalog::GpsCoords {
                    latitude: 35.0116,
                    longitude: 135.7681,
                    altitude_m: None,
                }),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_005),
            CatalogOp::UpsertAsset {
                asset_id: aid2,
                byte_len: Some(20_000_000),
                format: Some("NEF".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_006),
            CatalogOp::SetRating {
                asset_id: aid2,
                rating: mudroom_catalog::Rating::new(3).unwrap(),
            },
        )
        .unwrap(),
    ];
    hub.append_events(&events).unwrap();
    push_to_remote(&hub, &hub_remote, &MudroomConfig::default()).unwrap();

    let co_dir = tmp.path().join("dsl-lib/library.sqlite");
    let co = Command::new(bin())
        .args(["lib", "init", hub_uri.as_str()])
        .arg(&co_dir)
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        co.status.success(),
        "{}",
        String::from_utf8_lossy(&co.stderr)
    );

    // DSL geo + rating query with --sort, --desc, --explain
    let search = Command::new(bin())
        .args([
            "lib",
            "query",
            "rating:>=4 near:35.0116,135.7681:10km",
            "--library",
        ])
        .arg(&co_dir)
        .args(["--sort", "captured", "--desc", "--explain", "--json"])
        .output()
        .unwrap();
    assert!(
        search.status.success(),
        "{}",
        String::from_utf8_lossy(&search.stderr)
    );
    let v: Value = serde_json::from_slice(&search.stdout).unwrap();
    assert_eq!(v["total"], 1);
    assert_eq!(v["hits"][0]["asset_id"], aid1.to_hex());
    assert!(
        v["explain"]["sql"]
            .as_str()
            .unwrap()
            .contains("mudroom_haversine_m")
    );
    assert!(v["explain"]["parsed_ast"].is_object());

    // Malformed DSL produces actionable error with column & caret
    let bad = Command::new(bin())
        .args(["lib", "query", "title:\"unclosed", "--library"])
        .arg(&co_dir)
        .output()
        .unwrap();
    assert!(!bad.status.success());
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(
        stderr.contains("column") && stderr.contains("^"),
        "expected actionable caret parse error, got: {stderr}"
    );

    // --raw-text allows searching literal unmatched-quote / DSL-like tokens safely
    let raw_ok = Command::new(bin())
        .args([
            "lib",
            "query",
            "title:\"unclosed",
            "--raw-text",
            "--library",
        ])
        .arg(&co_dir)
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        raw_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&raw_ok.stderr)
    );

    // --save-smart persists CollectionKind::Smart onto the writable Library
    let save_smart = Command::new(bin())
        .args(["lib", "query", "rating:>=4", "--library"])
        .arg(&co_dir)
        .args(["--save-smart", "Top Picks", "--json"])
        .output()
        .unwrap();
    assert!(
        save_smart.status.success(),
        "{}",
        String::from_utf8_lossy(&save_smart.stderr)
    );
    let ss_v: Value = serde_json::from_slice(&save_smart.stdout).unwrap();
    assert_eq!(ss_v["saved_smart_collection"], "smart-top-picks");

    // `mud lib query --tag` auto -> list -> confirm -> set(number) -> reject -> remove + search integration
    let pfx1 = &aid1.to_hex()[..12];
    let tag_auto = Command::new(bin())
        .args(["lib", "query", "--library"])
        .arg(&co_dir)
        .args([
            "--assets",
            pfx1,
            "--tag",
            "auto:semantic.scene=sunset",
            "--model",
            "siglip2",
            "--confidence",
            "0.93",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        tag_auto.status.success(),
        "{}",
        String::from_utf8_lossy(&tag_auto.stderr)
    );

    let tag_set_iso = Command::new(bin())
        .args(["lib", "query", "--library"])
        .arg(&co_dir)
        .args([
            "--assets",
            pfx1,
            "--tag",
            "+exif.iso=1600",
            "--tag-kind",
            "number",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        tag_set_iso.status.success(),
        "{}",
        String::from_utf8_lossy(&tag_set_iso.stderr)
    );

    let tag_confirm = Command::new(bin())
        .args(["lib", "query", "--library"])
        .arg(&co_dir)
        .args([
            "--assets",
            pfx1,
            "--tag",
            "confirm:semantic.scene",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        tag_confirm.status.success(),
        "{}",
        String::from_utf8_lossy(&tag_confirm.stderr)
    );

    let tag_list = Command::new(bin())
        .args(["lib", "query", "--library"])
        .arg(&co_dir)
        .args([
            "--assets",
            pfx1,
            "--list-tags",
            "--tag-source",
            "human",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        tag_list.status.success(),
        "{}",
        String::from_utf8_lossy(&tag_list.stderr)
    );
    let tl_v: Value = serde_json::from_slice(&tag_list.stdout).unwrap();
    let keys: Vec<&str> = tl_v["tags"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["key"].as_str())
        .collect();
    assert!(keys.contains(&"semantic|scene"));
    assert!(keys.contains(&"exif|iso"));

    // Immediate search reflects newly tagged exif.iso=1600 and confirmed semantic.scene
    let iso_search = Command::new(bin())
        .args([
            "lib",
            "query",
            "iso:1600 semantic.scene:sunset@human",
            "--library",
        ])
        .arg(&co_dir)
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        iso_search.status.success(),
        "{}",
        String::from_utf8_lossy(&iso_search.stderr)
    );
    let iso_v: Value = serde_json::from_slice(&iso_search.stdout).unwrap();
    assert_eq!(iso_v["total"], 1);
    assert_eq!(iso_v["hits"][0]["asset_id"], aid1.to_hex());

    // Reject & remove round-trip
    let tag_reject = Command::new(bin())
        .args(["lib", "query", "--library"])
        .arg(&co_dir)
        .args([
            "--assets",
            pfx1,
            "--tag",
            "reject:semantic.scene",
            "--reason",
            "dismissed",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(tag_reject.status.success());

    let tag_remove = Command::new(bin())
        .args(["lib", "query", "--library"])
        .arg(&co_dir)
        .args(["--assets", pfx1, "--tag", "-semantic.scene", "--json"])
        .output()
        .unwrap();
    assert!(tag_remove.status.success());

    // --format paths emits clean pipeable lines with zero headers when locations exist
    let mut loc_clock = HlcClock::new(ActorId::parse("cli-seed").unwrap(), 1_700_000_050_000);
    hub.append_events(&[CatalogEvent::new(
        loc_clock.tick(1_700_000_050_001),
        CatalogOp::UpsertLocation {
            asset_id: aid1,
            binding: mudroom_catalog::LocationBinding {
                endpoint_uri: EndpointUri::parse("file:///nas/kyoto").unwrap(),
                rel_path: mudroom_core::RelPath::parse("DSCF0001.RAF").unwrap(),
                role: Default::default(),
                present: true,
                byte_len: Some(25_000_000),
                mtime_ns: None,
                sidecar_path: None,
                sidecar_blake3: None,
            },
        },
    )
    .unwrap()])
        .unwrap();
    push_to_remote(&hub, &hub_remote, &MudroomConfig::default()).unwrap();
    let co_paths = tmp.path().join("dsl-paths/library.sqlite");
    let co_p = Command::new(bin())
        .args(["lib", "init", hub_uri.as_str()])
        .arg(&co_paths)
        .output()
        .unwrap();
    assert!(co_p.status.success());
    let paths_out = Command::new(bin())
        .args(["lib", "query", "rating:>=4", "--library"])
        .arg(&co_paths)
        .args(["--format", "paths"])
        .output()
        .unwrap();
    assert!(paths_out.status.success());
    let paths_stdout = String::from_utf8_lossy(&paths_out.stdout);
    assert_eq!(paths_stdout.trim(), "file:///nas/kyoto/DSCF0001.RAF");

    // R1 regression checks:
    // 1. --version alias + negative value (-1.5) + confirm without value
    let tag_ev = Command::new(bin())
        .args(["lib", "query", "--library"])
        .arg(&co_dir)
        .args([
            "--assets",
            pfx1,
            "--tag",
            "auto:custom.ExposureBias=-1.5",
            "--tag-kind",
            "number",
            "--tag-unit",
            "ev",
            "--model",
            "exif-pass",
            "--version",
            "v2",
            "--confidence",
            "0.95",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        tag_ev.status.success(),
        "negative value + --version failed: {}",
        String::from_utf8_lossy(&tag_ev.stderr)
    );
    let confirm_no_val = Command::new(bin())
        .args(["lib", "query", "--library"])
        .arg(&co_dir)
        .args([
            "--assets",
            pfx1,
            "--tag",
            "confirm:custom|ExposureBias",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        confirm_no_val.status.success(),
        "confirm without value failed: {}",
        String::from_utf8_lossy(&confirm_no_val.stderr)
    );

    // 2. --list-tags --tag-source human excludes canonical-only tags
    let human_only = Command::new(bin())
        .args(["lib", "query", "--library"])
        .arg(&co_dir)
        .args([
            "--assets",
            pfx1,
            "--list-tags",
            "--tag-source",
            "human",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(human_only.status.success());
    let ho_v: Value = serde_json::from_slice(&human_only.stdout).unwrap();
    assert!(
        ho_v["tags"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["source"] == "human"),
        "expected only human provenance rows, got: {ho_v}"
    );
    assert!(
        ho_v["tags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["key"] == "custom|ExposureBias"),
        "expected confirmed custom|ExposureBias in human list: {ho_v}"
    );

    // 3. --explain table output includes explain_ast and explain_predicate
    let explain_tbl = Command::new(bin())
        .args(["lib", "query", "rating:>=4", "--library"])
        .arg(&co_dir)
        .args(["--explain", "--format", "table"])
        .output()
        .unwrap();
    assert!(explain_tbl.status.success());
    let ex_s = String::from_utf8_lossy(&explain_tbl.stdout);
    assert!(ex_s.contains("explain_ast:"), "missing explain_ast: {ex_s}");
    assert!(
        ex_s.contains("explain_predicate:"),
        "missing explain_predicate: {ex_s}"
    );
    assert!(ex_s.contains("explain_sql:"), "missing explain_sql: {ex_s}");

    // 4. --save-smart refuses to overwrite a non-smart (static) collection
    let mut col_clk = HlcClock::new(ActorId::parse("cli-seed").unwrap(), 1_700_000_060_000);
    hub.append_events(&[CatalogEvent::new(
        col_clk.tick(1_700_000_060_001),
        CatalogOp::UpsertCollection {
            id: mudroom_catalog::CollectionId::parse("static-album").unwrap(),
            name: "Static Album".to_owned(),
            parent_id: None,
            role: mudroom_catalog::CollectionRole::Album,
            sort_order: 0,
            smart_query: None,
        },
    )
    .unwrap()])
        .unwrap();
    push_to_remote(&hub, &hub_remote, &MudroomConfig::default()).unwrap();
    let co_sync = Command::new(bin())
        .args(["lib", "sync", "--library"])
        .arg(&co_dir)
        .output()
        .unwrap();
    assert!(co_sync.status.success());
    let bad_save = Command::new(bin())
        .args(["lib", "query", "rating:>=4", "--library"])
        .arg(&co_dir)
        .args(["--save-smart", "Static Album"])
        .output()
        .unwrap();
    assert!(
        !bad_save.status.success(),
        "--save-smart should refuse to overwrite non-smart collection"
    );

    // 5. Canonical .mudroom.cat.json --save-smart leaves exported_at None (not actor id)
    let snap_file = tmp.path().join("canon.mudroom.cat.json");
    let snap =
        mudroom_catalog::CanonicalCatalogSnapshot::new(hub.load_state().unwrap(), None).unwrap();
    snap.write_to_file(&snap_file).unwrap();
    let snap_save = Command::new(bin())
        .args(["lib", "query", "rating:>=4", "--library"])
        .arg(&snap_file)
        .args(["--save-smart", "Top Picks", "--json"])
        .output()
        .unwrap();
    assert!(
        snap_save.status.success(),
        "{}",
        String::from_utf8_lossy(&snap_save.stderr)
    );
    let reloaded_snap =
        mudroom_catalog::CanonicalCatalogSnapshot::read_from_file(&snap_file).unwrap();
    assert_eq!(reloaded_snap.exported_at, None);
}

fn make_uncompressed_rgb_tiff(w: u32, h: u32, rgb: &[u8]) -> Vec<u8> {
    assert_eq!(rgb.len(), (w * h * 3) as usize);
    let mut out = Vec::new();
    // Little-endian TIFF header: II, 42, IFD0 at offset 8.
    out.extend_from_slice(b"II\x2a\x00\x08\x00\x00\x00");
    let num_entries: u16 = 9;
    let ifd_start = 8usize;
    let ifd_size = 2 + (num_entries as usize) * 12 + 4;
    let bps_offset = (ifd_start + ifd_size) as u32;
    let strip_offset = bps_offset + 6;
    let strip_bytes = rgb.len() as u32;

    out.extend_from_slice(&num_entries.to_le_bytes());
    let mut push_tag = |tag: u16, ty: u16, count: u32, val_or_off: u32| {
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&ty.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&val_or_off.to_le_bytes());
    };
    push_tag(256, 4, 1, w); // ImageWidth
    push_tag(257, 4, 1, h); // ImageLength
    push_tag(258, 3, 3, bps_offset); // BitsPerSample = [8, 8, 8]
    push_tag(259, 3, 1, 1); // Compression = None
    push_tag(262, 3, 1, 2); // Photometric = RGB
    push_tag(273, 4, 1, strip_offset); // StripOffsets
    push_tag(277, 3, 1, 3); // SamplesPerPixel = 3
    push_tag(278, 4, 1, h); // RowsPerStrip
    push_tag(279, 4, 1, strip_bytes); // StripByteCounts
    out.extend_from_slice(&0u32.to_le_bytes()); // Next IFD = 0

    for _ in 0..3 {
        out.extend_from_slice(&8u16.to_le_bytes());
    }
    out.extend_from_slice(rgb);
    out
}

#[test]
fn cli_catalog_ingest_relink_link_and_promote_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let co_dir = tmp.path().join("ingest-lib/library.sqlite");
    let media_dir = tmp.path().join("media");
    let moved_dir = tmp.path().join("moved_media");
    fs::create_dir_all(&media_dir).unwrap();
    fs::create_dir_all(&moved_dir).unwrap();

    // 1. Create SQLite Library
    let co = Command::new(bin())
        .args(["lib", "init"])
        .arg(&co_dir)
        .args(["--catalog-id", "ingest-cli", "--json"])
        .output()
        .unwrap();
    assert!(
        co.status.success(),
        "{}",
        String::from_utf8_lossy(&co.stderr)
    );

    // Synthesize 24x16 gradient TIFF (original) + brightness-shifted TIFF (smart preview)
    let w = 24u32;
    let h = 16u32;
    let mut rgb_a = Vec::with_capacity((w * h * 3) as usize);
    let mut rgb_b = Vec::with_capacity((w * h * 3) as usize);
    for y in 0..h {
        for x in 0..w {
            let v = (((x * 9 + y * 5) % 180) as u8).saturating_add(10);
            rgb_a.extend_from_slice(&[v, v / 2, (200 - v) / 3]);
            let v2 = v.saturating_add(15);
            rgb_b.extend_from_slice(&[v2, v2 / 2, (200 - v) / 3]);
        }
    }
    let tiff_a = make_uncompressed_rgb_tiff(w, h, &rgb_a);
    let tiff_b = make_uncompressed_rgb_tiff(w, h, &rgb_b);
    let orig_file = media_dir.join("IMG_1001.tif");
    let preview_file = moved_dir.join("IMG_1001_preview.tif");
    fs::write(&orig_file, &tiff_a).unwrap();
    fs::write(&preview_file, &tiff_b).unwrap();
    let id_a = AssetId(blake3::hash(&tiff_a));

    // 2. Dry-run import does not mutate library
    let dry = Command::new(bin())
        .args(["lib", "import", "--library"])
        .arg(&co_dir)
        .arg(&orig_file)
        .args(["--root"])
        .arg(&media_dir)
        .args(["--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_v: serde_json::Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(dry_v["assets_created"], 1);
    let lib_after_dry = LibraryStore::open_existing(&co_dir).unwrap();
    assert_eq!(lib_after_dry.load_state().unwrap().active_assets().len(), 0);

    // 3. Live import original
    let live = Command::new(bin())
        .args(["lib", "import", "--library"])
        .arg(&co_dir)
        .arg(&orig_file)
        .args(["--root"])
        .arg(&media_dir)
        .args(["--role", "original", "--json"])
        .output()
        .unwrap();
    assert!(
        live.status.success(),
        "{}",
        String::from_utf8_lossy(&live.stderr)
    );
    let live_v: serde_json::Value = serde_json::from_slice(&live.stdout).unwrap();
    assert_eq!(live_v["assets_created"], 1);

    // 4. Import perceptually matching smart-preview -> Tier 2 auto-links onto id_a
    let prev = Command::new(bin())
        .args(["lib", "import", "--library"])
        .arg(&co_dir)
        .arg(&preview_file)
        .args(["--root"])
        .arg(&moved_dir)
        .args(["--role", "smart-preview", "--json"])
        .output()
        .unwrap();
    assert!(
        prev.status.success(),
        "{}",
        String::from_utf8_lossy(&prev.stderr)
    );
    let prev_v: serde_json::Value = serde_json::from_slice(&prev.stdout).unwrap();
    assert_eq!(prev_v["auto_linked"], 1);
    let state_after_prev = LibraryStore::open_existing(&co_dir)
        .unwrap()
        .load_state()
        .unwrap();
    assert_eq!(state_after_prev.active_assets().len(), 1);
    assert_eq!(state_after_prev.get_asset(id_a).unwrap().locations.len(), 2);

    // 5. Seed an offline surrogate on a canonical JSON file and test `promote`, `relink`, and `link list`
    let canon_file = tmp.path().join("canon.mudroom.cat.json");
    let surr_id = AssetId(blake3::hash(b"offline-surrogate-cli"));
    let target_id = AssetId(blake3::hash(&tiff_a));
    let mut st = mudroom_catalog::CatalogState::new("cli-relink").unwrap();
    let mut clk = HlcClock::new(ActorId::parse("seed").unwrap(), 1_700_000_000_000);
    st.apply_events(&[
        CatalogEvent::new(
            clk.tick(1_700_000_000_001),
            CatalogOp::UpsertAsset {
                asset_id: surr_id,
                byte_len: None,
                format: Some("TIF".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clk.tick(1_700_000_000_002),
            CatalogOp::SetAssetSurrogate {
                asset_id: surr_id,
                is_surrogate: true,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clk.tick(1_700_000_000_003),
            CatalogOp::UpsertLocation {
                asset_id: surr_id,
                binding: mudroom_catalog::LocationBinding {
                    endpoint_uri: EndpointUri::parse("file:///missing").unwrap(),
                    rel_path: mudroom_core::RelPath::parse("IMG_1001.tif").unwrap(),
                    role: Default::default(),
                    present: false,
                    byte_len: None,
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
    ])
    .unwrap();
    mudroom_catalog::CanonicalCatalogSnapshot::new(st, None)
        .unwrap()
        .write_to_file(&canon_file)
        .unwrap();

    // `mud lib import --promote`
    let prom = Command::new(bin())
        .args(["lib", "import", "--promote", "--library"])
        .arg(&canon_file)
        .args([
            "--from",
            &surr_id.to_hex()[..12],
            "--to",
            &target_id.to_hex(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        prom.status.success(),
        "{}",
        String::from_utf8_lossy(&prom.stderr)
    );
    let prom_v: serde_json::Value = serde_json::from_slice(&prom.stdout).unwrap();
    assert_eq!(prom_v["from_id"], surr_id.to_hex());
    assert_eq!(prom_v["to_id"], target_id.to_hex());

    // `mud lib import --relink --replace-missing`
    let relink = Command::new(bin())
        .args(["lib", "import", "--relink", "--library"])
        .arg(&canon_file)
        .arg(&media_dir)
        .args(["--replace-missing", "--json"])
        .output()
        .unwrap();
    assert!(
        relink.status.success(),
        "{}",
        String::from_utf8_lossy(&relink.stderr)
    );
    let relink_v: serde_json::Value = serde_json::from_slice(&relink.stdout).unwrap();
    assert_eq!(relink_v["relinked_locations"], 1);

    // `mud lib import --list-links --link-status all`
    let link_list = Command::new(bin())
        .args(["lib", "import", "--list-links", "--library"])
        .arg(&canon_file)
        .args(["--link-status", "all", "--json"])
        .output()
        .unwrap();
    assert!(
        link_list.status.success(),
        "{}",
        String::from_utf8_lossy(&link_list.stderr)
    );
    let link_v: serde_json::Value = serde_json::from_slice(&link_list.stdout).unwrap();
    assert_eq!(link_v["total"], 0);

    // 6. Test `mud lib import --confirm-link` + `--max-hamming` bounds validation
    let bad_ham = Command::new(bin())
        .args(["lib", "import", "--library"])
        .arg(&canon_file)
        .arg(&media_dir)
        .args(["--max-hamming", "65"])
        .output()
        .unwrap();
    assert!(!bad_ham.status.success());

    let mut st2 = mudroom_catalog::CatalogState::new("cli-link-resolve").unwrap();
    let mut clk2 = HlcClock::new(ActorId::parse("seed").unwrap(), 1_700_000_000_000);
    let canon_t = AssetId(blake3::hash(b"cli-link-target"));
    let sug_inc = AssetId(blake3::hash(b"cli-link-incoming"));
    let loc_b = mudroom_catalog::LocationBinding {
        endpoint_uri: EndpointUri::parse("file:///media").unwrap(),
        rel_path: mudroom_core::RelPath::parse("IMG_9999.jpg").unwrap(),
        role: mudroom_core::LocationRole::BackupCopy,
        present: true,
        byte_len: Some(42),
        mtime_ns: None,
        sidecar_path: None,
        sidecar_blake3: None,
    };
    let sid_confirm = mudroom_catalog::LinkSuggestion::deterministic_id(
        mudroom_catalog::LinkActionKind::AttachLocation,
        canon_t,
        sug_inc,
        &loc_b,
    );
    st2.apply_events(&[
        CatalogEvent::new(
            clk2.tick(1_700_000_000_001),
            CatalogOp::UpsertAsset {
                asset_id: canon_t,
                byte_len: Some(100),
                format: Some("PNG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clk2.tick(1_700_000_000_002),
            CatalogOp::ProposeLinkSuggestion {
                suggestion: mudroom_catalog::LinkSuggestion {
                    id: sid_confirm.clone(),
                    action: mudroom_catalog::LinkActionKind::AttachLocation,
                    target_asset_id: canon_t,
                    incoming_asset_id: sug_inc,
                    incoming_location: loc_b,
                    incoming_fingerprint: Default::default(),
                    confidence: 0.72,
                    rationale: "cli confirm test".to_owned(),
                    status: mudroom_catalog::LinkSuggestionStatus::Pending,
                },
            },
        )
        .unwrap(),
    ])
    .unwrap();
    let link_cat = tmp.path().join("link_cli.mudroom.cat.json");
    mudroom_catalog::CanonicalCatalogSnapshot::new(st2, None)
        .unwrap()
        .write_to_file(&link_cat)
        .unwrap();

    let conf_out = Command::new(bin())
        .args(["lib", "import", "--library"])
        .arg(&link_cat)
        .args(["--confirm-link", &sid_confirm, "--json"])
        .output()
        .unwrap();
    assert!(
        conf_out.status.success(),
        "{}",
        String::from_utf8_lossy(&conf_out.stderr)
    );
    let conf_v: serde_json::Value = serde_json::from_slice(&conf_out.stdout).unwrap();
    assert_eq!(conf_v["status"], "confirmed");

    // 7. Relative-path CLI import (`./rel_media`) discovers paired `.xmp` sidecar & DocumentID (P1.6)
    let rel_root = tmp.path().join("rel_cli_media");
    fs::create_dir_all(&rel_root).unwrap();
    let rel_img = rel_root.join("REL_001.png");
    fs::write(&rel_img, &tiff_a).unwrap();
    fs::write(
        rel_root.join("REL_001.png.xmp"),
        "<?xmp packet=\"\"?>
<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">
  <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">
    <rdf:Description rdf:about=\"\" xmlns:xmpMM=\"http://ns.adobe.com/xap/1.0/mm/\">
      <xmpMM:DocumentID>uuid:cli-rel-doc</xmpMM:DocumentID>
    </rdf:Description>
  </rdf:RDF>
</x:xmpmeta>",
    )
    .unwrap();
    let rel_cat = tmp.path().join("rel_cat.mudroom.cat.json");
    mudroom_catalog::CanonicalCatalogSnapshot::new(
        mudroom_catalog::CatalogState::new("rel-cli").unwrap(),
        None,
    )
    .unwrap()
    .write_to_file(&rel_cat)
    .unwrap();
    let rel_ing = Command::new(bin())
        .current_dir(tmp.path())
        .args([
            "lib",
            "import",
            "--library",
            "./rel_cat.mudroom.cat.json",
            "./rel_cli_media",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        rel_ing.status.success(),
        "{}",
        String::from_utf8_lossy(&rel_ing.stderr)
    );
    let rel_snap = mudroom_catalog::CanonicalCatalogSnapshot::read_from_file(&rel_cat).unwrap();
    let rel_asset = &rel_snap.state.active_assets()[0];
    assert!(rel_asset.locations[0].sidecar_path.is_some());
    assert_eq!(
        rel_asset.fingerprint.xmp_document_id.as_deref(),
        Some("uuid:cli-rel-doc")
    );

    // 8. `--previews` CLI flag (`all` | `smart` | `standard` | `none`) on `convert` & `convert --inspect`
    let lr_prev_dir = tmp.path().join("cli_lr_previews");
    let lr_cat_file = create_min_lrcat(&lr_prev_dir);
    let seeded_lr = LightroomAdapter
        .import(
            &ImportSource::Path(lr_cat_file.clone()),
            &ImportOptions::new(ActorId::parse("cli-prev-seed").unwrap(), "cli-prev"),
        )
        .unwrap();
    let asset_hex = seeded_lr.state.active_assets()[0].id.to_hex();
    let lr_sp_dir = lr_prev_dir.join("shoot Smart Previews.lrdata");
    let lr_std_dir = lr_prev_dir.join("shoot Previews.lrdata");
    fs::create_dir_all(lr_sp_dir.join("0")).unwrap();
    fs::create_dir_all(lr_std_dir.join("0")).unwrap();
    fs::write(
        lr_sp_dir.join(format!("0/mr-file-{asset_hex}.dng")),
        &tiff_a,
    )
    .unwrap();
    let mut lrprev_blob = b"AgHg\x00\x01".to_vec();
    lrprev_blob.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10]);
    lrprev_blob.resize(196, 0x55);
    lrprev_blob.extend_from_slice(&[0xFF, 0xD9]);
    fs::write(
        lr_std_dir.join(format!(
            "0/mr-img-{}-1-deadbeef01234567.lrprev",
            &asset_hex[..8]
        )),
        &lrprev_blob,
    )
    .unwrap();

    for (mode, expect_smart, expect_std) in [
        ("all", true, true),
        ("smart", true, false),
        ("standard", false, true),
        ("none", false, false),
    ] {
        let out_cat = tmp.path().join(format!("cli_prev_{mode}.mudroom.cat.json"));
        let conv = Command::new(bin())
            .args(["lib", "convert"])
            .arg(&lr_cat_file)
            .arg(&out_cat)
            .args(["--previews", mode, "--json"])
            .output()
            .unwrap();
        assert!(
            conv.status.success(),
            "convert --previews {mode} failed: {}",
            String::from_utf8_lossy(&conv.stderr)
        );
        let snap = mudroom_catalog::CanonicalCatalogSnapshot::read_from_file(&out_cat).unwrap();
        let locs = &snap.state.active_assets()[0].locations;
        assert_eq!(
            locs.iter()
                .any(|l| l.role == mudroom_core::LocationRole::SmartPreview),
            expect_smart,
            "mode={mode}"
        );
        assert_eq!(
            locs.iter()
                .any(|l| l.role == mudroom_core::LocationRole::PreviewCache),
            expect_std,
            "mode={mode}"
        );
    }

    let insp = Command::new(bin())
        .args(["lib", "convert", "--inspect"])
        .arg(&lr_cat_file)
        .args(["--previews", "standard", "--json"])
        .output()
        .unwrap();
    assert!(insp.status.success());

    // 9. Query-scoped metadata mutations (`--rate`, `--flag`, `--color`)
    let mut_out = Command::new(bin())
        .args(["lib", "query", "rating:>=0", "--library"])
        .arg(&rel_cat)
        .args([
            "--rate", "4", "--flag", "pick", "--color", "green", "--json",
        ])
        .output()
        .unwrap();
    assert!(
        mut_out.status.success(),
        "{}",
        String::from_utf8_lossy(&mut_out.stderr)
    );
    let mut_v: serde_json::Value = serde_json::from_slice(&mut_out.stdout).unwrap();
    assert_eq!(mut_v["matched_assets"], 1);
    let rel_after = mudroom_catalog::CanonicalCatalogSnapshot::read_from_file(&rel_cat).unwrap();
    let a_after = &rel_after.state.active_assets()[0];
    assert_eq!(a_after.metadata.rating.as_i8(), 4);
    assert_eq!(a_after.metadata.flag, mudroom_catalog::Flag::Pick);
    assert_eq!(
        a_after.metadata.color_label.as_ref().map(|c| c.as_str()),
        Some("green")
    );
}

#[test]
fn cli_lib_r2_dry_run_over200_tag_split_records_and_global_flags() {
    let tmp = TempDir::new().unwrap();
    let lib_path = tmp.path().join("r2.sqlite");
    let lib = LibraryStore::init(
        &lib_path,
        mudroom_catalog::LibraryInitOptions {
            catalog_id: Some("r2-cli".to_owned()),
            library_id: None,
            actor_id: Some(ActorId::parse("r2-seed").unwrap()),
            force: true,
        },
    )
    .unwrap();

    // Seed 215 picked assets (> 200 search default limit) + 1 surrogate.
    let mut clk = HlcClock::new(ActorId::parse("r2-seed").unwrap(), 1_700_000_000_000);
    let mut evs = Vec::with_capacity(432);
    let mut first_id = None;
    for i in 0..215u32 {
        let aid = AssetId(blake3::hash(format!("r2-asset-{i}").as_bytes()));
        if first_id.is_none() {
            first_id = Some(aid);
        }
        evs.push(
            CatalogEvent::new(
                clk.tick(1_700_000_000_001 + i64::from(i)),
                CatalogOp::UpsertAsset {
                    asset_id: aid,
                    byte_len: Some(1024),
                    format: Some("DNG".to_owned()),
                    pair_key: None,
                },
            )
            .unwrap(),
        );
        evs.push(
            CatalogEvent::new(
                clk.tick(1_700_000_000_001 + i64::from(i)),
                CatalogOp::SetFlag {
                    asset_id: aid,
                    flag: mudroom_catalog::Flag::Pick,
                },
            )
            .unwrap(),
        );
    }
    let surr_id = AssetId(blake3::hash(b"r2-surrogate"));
    evs.push(
        CatalogEvent::new(
            clk.tick(1_700_000_001_000),
            CatalogOp::UpsertAsset {
                asset_id: surr_id,
                byte_len: None,
                format: Some("DNG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
    );
    evs.push(
        CatalogEvent::new(
            clk.tick(1_700_000_001_001),
            CatalogOp::SetAssetSurrogate {
                asset_id: surr_id,
                is_surrogate: true,
            },
        )
        .unwrap(),
    );
    lib.append_events(&evs).unwrap();
    let target_id = first_id.unwrap();

    // P1-2: `mud lib query` mutation without --limit mutates ALL 215 (> 200) matching assets.
    let mut_all = Command::new(bin())
        .args(["lib", "query", "flag:pick", "--library"])
        .arg(&lib_path)
        .args(["--rate", "5", "--tag", "+beta", "--json"])
        .output()
        .unwrap();
    assert!(
        mut_all.status.success(),
        "{}",
        String::from_utf8_lossy(&mut_all.stderr)
    );
    let ma_v: Value = serde_json::from_slice(&mut_all.stdout).unwrap();
    assert_eq!(ma_v["matched_assets"], 215);

    // P1-3: `--tag +alpha,-beta` adds `alpha` and removes `beta`, while `--tag-kind geo` preserves lat,lon commas.
    let pfx = &target_id.to_hex()[..12];
    let tag_split = Command::new(bin())
        .args(["lib", "query", "--library"])
        .arg(&lib_path)
        .args(["--assets", pfx, "--tag", "+alpha,-beta", "--json"])
        .output()
        .unwrap();
    assert!(
        tag_split.status.success(),
        "{}",
        String::from_utf8_lossy(&tag_split.stderr)
    );
    let tag_geo = Command::new(bin())
        .args(["lib", "query", "--library"])
        .arg(&lib_path)
        .args([
            "--assets",
            pfx,
            "--tag",
            "+geo.loc=35.0,-122.4",
            "--tag-kind",
            "geo",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        tag_geo.status.success(),
        "{}",
        String::from_utf8_lossy(&tag_geo.stderr)
    );
    let st_after_tags = lib.load_state().unwrap();
    let a0 = st_after_tags.get_asset(target_id).unwrap();
    assert!(
        a0.metadata.tags.iter().any(|t| t.to_string() == "alpha"),
        "expected alpha tag, got {:?}",
        a0.metadata.tags
    );
    assert!(
        !a0.metadata.tags.iter().any(|t| t.to_string() == "beta"),
        "expected beta tag removed, got {:?}",
        a0.metadata.tags
    );
    let geo_key = mudroom_catalog::TagKey::parse_user("geo.loc").unwrap();
    assert!(a0.metadata.typed_tags.contains_key(&geo_key));

    // P1-1: `--dry-run` on `sync --compact`, `import --promote`, and `query --save-smart`.
    let compact_dry = Command::new(bin())
        .args(["lib", "sync", "--compact", "--dry-run", "--library"])
        .arg(&lib_path)
        .output()
        .unwrap();
    assert!(
        !compact_dry.status.success(),
        "sync --compact --dry-run must fail closed"
    );

    let promote_dry = Command::new(bin())
        .args(["lib", "import", "--promote", "--library"])
        .arg(&lib_path)
        .args([
            "--from",
            &surr_id.to_hex()[..12],
            "--to",
            &target_id.to_hex(),
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        promote_dry.status.success(),
        "{}",
        String::from_utf8_lossy(&promote_dry.stderr)
    );
    let pd_v: Value = serde_json::from_slice(&promote_dry.stdout).unwrap();
    assert_eq!(pd_v["dry_run"], true);
    assert!(
        lib.load_state().unwrap().get_asset(surr_id).is_some(),
        "surrogate must remain active after --promote --dry-run"
    );

    let smart_dry = Command::new(bin())
        .args(["lib", "query", "flag:pick", "--library"])
        .arg(&lib_path)
        .args(["--save-smart", "Dry Smart", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(
        smart_dry.status.success(),
        "{}",
        String::from_utf8_lossy(&smart_dry.stderr)
    );
    let sd_v: Value = serde_json::from_slice(&smart_dry.stdout).unwrap();
    assert!(sd_v["saved_smart_collection"].is_null());
    assert!(
        lib.load_state().unwrap().active_collections().is_empty(),
        "--save-smart --dry-run must not write collection"
    );

    // P1-4 & P2-3: `mud lib export --records --target-id <ID>` without `--to` AND trailing `--config`.
    let cfg_path = tmp.path().join("mudroom.toml");
    fs::write(&cfg_path, "").unwrap();
    let rec_out = Command::new(bin())
        .args([
            "lib",
            "export",
            "--records",
            "--target-id",
            "file:///tmp/unused-export",
            "--library",
        ])
        .arg(&lib_path)
        .args(["--config"])
        .arg(&cfg_path)
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        rec_out.status.success(),
        "{}",
        String::from_utf8_lossy(&rec_out.stderr)
    );
    let rec_v: Value = serde_json::from_slice(&rec_out.stdout).unwrap();
    assert_eq!(rec_v, serde_json::json!([]));

    // P2-4 & P0-1: `mud lib --library <snap.mudroom.cat.json> status --verify --json`,
    // `mud lib status --verify <r2.sqlite>`, and read-only `mud lib status --verify <shoot.lrcat>` without `--from`.
    let snap_path = tmp.path().join("verify_snap.mudroom.cat.json");
    mudroom_catalog::CanonicalCatalogSnapshot::new(lib.load_state().unwrap(), None)
        .unwrap()
        .write_to_file(&snap_path)
        .unwrap();
    let snap_verify = Command::new(bin())
        .args(["lib", "--library"])
        .arg(&snap_path)
        .args(["status", "--verify", "--json"])
        .output()
        .unwrap();
    assert!(
        snap_verify.status.success(),
        "{}",
        String::from_utf8_lossy(&snap_verify.stderr)
    );
    let sv_v: Value = serde_json::from_slice(&snap_verify.stdout).unwrap();
    assert_eq!(sv_v["ok"], true);

    let lib_verify = Command::new(bin())
        .args(["lib", "status", "--verify"])
        .arg(&lib_path)
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        lib_verify.status.success(),
        "{}",
        String::from_utf8_lossy(&lib_verify.stderr)
    );
    let lv_v: Value = serde_json::from_slice(&lib_verify.stdout).unwrap();
    assert_eq!(lv_v["ok"], true);
    assert_eq!(lv_v["assets"], 216);

    let lr_dir = tmp.path().join("foreign_ro_verify");
    let foreign_lr = create_min_lrcat(&lr_dir);
    let lr_before = fs::read(&foreign_lr).unwrap();
    let lr_verify = Command::new(bin())
        .args(["lib", "status", "--verify"])
        .arg(&foreign_lr)
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        lr_verify.status.success(),
        "{}",
        String::from_utf8_lossy(&lr_verify.stderr)
    );
    let lrv_v: Value = serde_json::from_slice(&lr_verify.stdout).unwrap();
    assert_eq!(lrv_v["ok"], true);
    assert_eq!(lrv_v["format"], "lightroom");
    assert_eq!(
        fs::read(&foreign_lr).unwrap(),
        lr_before,
        "verify must not mutate foreign .lrcat bytes"
    );
    assert!(
        !lr_dir.join("local.sqlite").exists(),
        "verify must not create sibling local.sqlite next to foreign catalog"
    );

    // P2-5: `mud lib query --list-collections --format json`.
    let lc_out = Command::new(bin())
        .args(["lib", "query", "--library"])
        .arg(&lib_path)
        .args(["--list-collections", "--format", "json"])
        .output()
        .unwrap();
    assert!(
        lc_out.status.success(),
        "{}",
        String::from_utf8_lossy(&lc_out.stderr)
    );
    let lc_v: Value = serde_json::from_slice(&lc_out.stdout).unwrap();
    assert_eq!(lc_v, serde_json::json!([]));
}
