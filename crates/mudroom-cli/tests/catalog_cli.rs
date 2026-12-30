use std::{fs, path::Path, process::Command};

use mudroom_catalog::{
    ActorId, CatalogExporter, CatalogImporter, ExportOptions, ExportTarget, ImportOptions,
    ImportSource, LightroomAdapter, XmpSidecarAdapter,
};
use serde_json::Value;
use tempfile::TempDir;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_mudroom")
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

    // 1. `mudroom catalog init`
    let out = Command::new(bin())
        .args(["catalog", "init"])
        .arg(&cat_init)
        .args(["--catalog-id", "cli-test", "--json"])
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

    // 2. Lock check on `inspect` + `--ignore-locks`
    let lock = tmp.path().join("shoot.lrcat-lock");
    fs::write(&lock, b"locked").unwrap();
    let blocked = Command::new(bin())
        .args(["catalog", "inspect"])
        .arg(&lrcat)
        .arg("--json")
        .output()
        .unwrap();
    assert!(!blocked.status.success());

    let unlocked = Command::new(bin())
        .args(["catalog", "inspect"])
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

    // 3. `mudroom catalog convert` dry-run + live star conversions (Lightroom -> Canonical -> Capture One -> XMP)
    let c1_dir = tmp.path().join("c1_xmp");
    let dry = Command::new(bin())
        .args(["catalog", "convert"])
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
        .args(["catalog", "convert"])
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
        .args(["catalog", "convert"])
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

    // 4. `mudroom catalog merge` & `mudroom catalog verify`
    let merged = tmp.path().join("merged.mudroom.cat.json");
    let merge_out = Command::new(bin())
        .args(["catalog", "merge"])
        .arg(&cat_init)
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
        .args(["catalog", "verify"])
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
