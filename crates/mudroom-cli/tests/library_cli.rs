use std::fs;
use std::process::Command;

use mudroom_catalog::LibraryStore;
use mudroom_core::AssetId;
use serde_json::Value;
use tempfile::TempDir;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_mud")
}

#[test]
fn cli_library_zero_config_init_status_io_copy_bridge_split_merge_and_mirror() {
    let tmp = TempDir::new().unwrap();
    let xdg_data = tmp.path().join("xdg_data");
    let lib_default = xdg_data.join("mudroom").join("library.sqlite");

    // 1. Zero-config `mud library init` uses $XDG_DATA_HOME/mudroom/library.sqlite.
    let init = Command::new(bin())
        .env("XDG_DATA_HOME", &xdg_data)
        .env_remove("MUDROOM_LIBRARY")
        .args(["library", "init", "--actor", "studio-cli", "--json"])
        .output()
        .unwrap();
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    let init_v: Value = serde_json::from_slice(&init.stdout).unwrap();
    assert_eq!(init_v["actor_id"], "studio-cli");
    assert!(lib_default.is_file());

    // 2. `mud library status --json` works against the same XDG default library.
    let st = Command::new(bin())
        .env("XDG_DATA_HOME", &xdg_data)
        .env_remove("MUDROOM_LIBRARY")
        .args(["library", "status", "--json"])
        .output()
        .unwrap();
    assert!(
        st.status.success(),
        "{}",
        String::from_utf8_lossy(&st.stderr)
    );

    // 3. `mud io copy --library ...` automatically registers assets, hashes, LocationBindings,
    //    location_index, and raw `ingest|*` KV tags.
    let src_dir = tmp.path().join("card");
    let dst1 = tmp.path().join("nvme");
    let dst2 = tmp.path().join("backup");
    fs::create_dir_all(&src_dir).unwrap();
    let raw1 = b"RAW-PHOTO-ALPHA";
    let raw2 = b"RAW-PHOTO-BETA";
    fs::write(src_dir.join("A.DNG"), raw1).unwrap();
    fs::write(src_dir.join("B.DNG"), raw2).unwrap();
    let aid1 = AssetId(blake3::hash(raw1));

    let cp = Command::new(bin())
        .env("XDG_DATA_HOME", &xdg_data)
        .args(["io", "copy"])
        .arg(&src_dir)
        .arg(&dst1)
        .arg(&dst2)
        .arg("--library")
        .arg(&lib_default)
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        cp.status.success(),
        "{}",
        String::from_utf8_lossy(&cp.stderr)
    );

    let lib = LibraryStore::open_existing(&lib_default).unwrap();
    let st_after = lib.status().unwrap();
    assert_eq!(st_after.assets, 2);
    assert_eq!(st_after.location_bindings, 4);
    assert_eq!(st_after.location_index_entries, 4);
    assert_eq!(st_after.transfers_committed, 4);

    let state = lib.load_state().unwrap();
    let a1 = state.get_asset(aid1).unwrap();
    assert!(
        a1.metadata
            .typed_tags
            .contains_key(&mudroom_catalog::TagKey::new("ingest", "batch").unwrap())
    );
    drop(lib);

    // 4. `mud lib sync --split-mode checkout-slice` -> field edit -> `mud lib sync --from` roundtrip.
    let slice_path = tmp.path().join("field.sqlite");
    let split = Command::new(bin())
        .args([
            "lib",
            "sync",
            "--library",
            lib_default.to_str().unwrap(),
            "--split-query",
            "loc:A.DNG",
            "--split-out",
            slice_path.to_str().unwrap(),
            "--split-mode",
            "checkout-slice",
            "--split-actor",
            "field-laptop",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        split.status.success(),
        "{}",
        String::from_utf8_lossy(&split.stderr)
    );
    let split_v: Value = serde_json::from_slice(&split.stdout).unwrap();
    assert_eq!(split_v["matched_assets"], 1);

    // Mutate slice directly via LibraryStore, then merge back via CLI.
    {
        let slice_lib = LibraryStore::open_existing(&slice_path).unwrap();
        let (mut clk, now_ms) = slice_lib.next_clock().unwrap();
        let ev = mudroom_catalog::CatalogEvent::new(
            clk.tick(now_ms),
            mudroom_catalog::CatalogOp::SetRating {
                asset_id: aid1,
                rating: mudroom_catalog::Rating::new(5).unwrap(),
            },
        )
        .unwrap();
        slice_lib.append_events(&[ev]).unwrap();
    }

    let merge = Command::new(bin())
        .args([
            "lib",
            "sync",
            "--from",
            slice_path.to_str().unwrap(),
            "--library",
            lib_default.to_str().unwrap(),
            "--edit-conflict",
            "preserve-virtual-copy",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        merge.status.success(),
        "{}",
        String::from_utf8_lossy(&merge.stderr)
    );
    let merge_v: Value = serde_json::from_slice(&merge.stdout).unwrap();
    assert_eq!(merge_v["assets_after"], 2);

    let parent_after = LibraryStore::open_existing(&lib_default)
        .unwrap()
        .load_state()
        .unwrap();
    assert_eq!(
        parent_after
            .get_asset(aid1)
            .unwrap()
            .metadata
            .rating
            .as_i8(),
        5
    );

    // 5. `mud lib sync --rebind-prefix` + `mud lib remote add` / `sync`.
    let dst1_new = tmp.path().join("nvme_relocated");
    fs::rename(&dst1, &dst1_new).unwrap();
    let from_uri = format!("file://{}", dst1.display());
    let to_uri = format!("file://{}", dst1_new.display());
    let mig = Command::new(bin())
        .args([
            "lib",
            "sync",
            "--library",
            lib_default.to_str().unwrap(),
            "--rebind-prefix",
            &format!("{from_uri}={to_uri}"),
            "--verify",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        mig.status.success(),
        "{}",
        String::from_utf8_lossy(&mig.stderr)
    );
    let mig_v: Value = serde_json::from_slice(&mig.stdout).unwrap();
    assert_eq!(mig_v["assets_rebound"], 2);

    let replica_path = tmp.path().join("replica.sqlite");
    let init_rep = Command::new(bin())
        .args([
            "library",
            "init",
            replica_path.to_str().unwrap(),
            "--actor",
            "replica-2",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(init_rep.status.success());

    let add_rem = Command::new(bin())
        .args([
            "lib",
            "remote",
            "--library",
            lib_default.to_str().unwrap(),
            "add",
            "replica",
            replica_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        add_rem.status.success(),
        "{}",
        String::from_utf8_lossy(&add_rem.stderr)
    );

    let sync_rem = Command::new(bin())
        .args([
            "lib",
            "sync",
            "--library",
            lib_default.to_str().unwrap(),
            "replica",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        sync_rem.status.success(),
        "{}",
        String::from_utf8_lossy(&sync_rem.stderr)
    );
    let sync_v: Value = serde_json::from_slice(&sync_rem.stdout).unwrap();
    assert_eq!(sync_v[0]["converged"], true);
    assert_eq!(sync_v[0]["remote_assets"], 2);

    // 5b. Option D op-file remote: `mud lib remote add` + `push` + `clone` + `gc`.
    let op_remote_dir = tmp.path().join("op-remote");
    fs::create_dir_all(&op_remote_dir).unwrap();
    let add_op = Command::new(bin())
        .args([
            "lib",
            "remote",
            "add",
            "cloud",
            &format!("file://{}", op_remote_dir.display()),
            "--library",
            lib_default.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        add_op.status.success(),
        "{}",
        String::from_utf8_lossy(&add_op.stderr)
    );
    let push_op = Command::new(bin())
        .args([
            "lib",
            "sync",
            "--push",
            "cloud",
            "--library",
            lib_default.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        push_op.status.success(),
        "{}",
        String::from_utf8_lossy(&push_op.stderr)
    );
    let cloned_path = tmp.path().join("cloned/library.sqlite");
    let clone_op = Command::new(bin())
        .args([
            "lib",
            "init",
            &format!("file://{}", op_remote_dir.display()),
            cloned_path.to_str().unwrap(),
            "--actor",
            "cloned-laptop",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        clone_op.status.success(),
        "{}",
        String::from_utf8_lossy(&clone_op.stderr)
    );
    let clone_v: Value = serde_json::from_slice(&clone_op.stdout).unwrap();
    assert_eq!(clone_v["local_assets"], 2);
    let gc_op = Command::new(bin())
        .args([
            "lib",
            "sync",
            "--compact",
            "cloud",
            "--grace-secs",
            "0",
            "--library",
            lib_default.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        gc_op.status.success(),
        "{}",
        String::from_utf8_lossy(&gc_op.stderr)
    );
    let gc_v: Value = serde_json::from_slice(&gc_op.stdout).unwrap();
    assert!(gc_v["shards_written"].as_u64().unwrap() >= 1);

    // 6. Error secret scrubbing across `mud lib query` & `mud lib sync`.
    let leaked_err = Command::new(bin())
        .args([
            "lib",
            "query",
            "rating:>=1",
            "--hub",
            "https://alice:TopSecretCli99@127.0.0.1:1/mudroom",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!leaked_err.status.success());
    let stderr = String::from_utf8_lossy(&leaked_err.stderr);
    assert!(
        !stderr.contains("TopSecretCli99"),
        "secret leaked: {stderr}"
    );

    // 7. `mud io move --library` retires source binding & `mud io watch --library` reconciles.
    let mv_dst = tmp.path().join("archive_move");
    let mv = Command::new(bin())
        .args(["io", "move"])
        .arg(&dst2)
        .arg(&mv_dst)
        .arg("--library")
        .arg(&lib_default)
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        mv.status.success(),
        "{}",
        String::from_utf8_lossy(&mv.stderr)
    );
    let state_after_mv = LibraryStore::open_existing(&lib_default)
        .unwrap()
        .load_state()
        .unwrap();
    let dst2_uri = format!("file://{}", dst2.display());
    let mv_dst_uri = format!("file://{}", mv_dst.display());
    let a1_mv = state_after_mv.get_asset(aid1).unwrap();
    assert!(
        !a1_mv
            .locations
            .iter()
            .any(|l| l.endpoint_uri.as_str() == dst2_uri),
        "move must retire dst2 LocationBinding"
    );
    assert!(
        a1_mv
            .locations
            .iter()
            .any(|l| l.endpoint_uri.as_str() == mv_dst_uri),
        "move must attach mv_dst LocationBinding"
    );

    let watch_src = tmp.path().join("watch_drop");
    let watch_dst = tmp.path().join("watch_out");
    fs::create_dir_all(&watch_src).unwrap();
    let raw_w = b"RAW-WATCHED-FRAME";
    fs::write(watch_src.join("W_01.DNG"), raw_w).unwrap();
    let aid_w = AssetId(blake3::hash(raw_w));
    let wt = Command::new(bin())
        .args(["io", "watch"])
        .arg(&watch_src)
        .arg(&watch_dst)
        .args([
            "--library",
            lib_default.to_str().unwrap(),
            "--quiescence-ms",
            "20",
            "--max-events",
            "1",
            "--timeout-ms",
            "3000",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        wt.status.success(),
        "{}",
        String::from_utf8_lossy(&wt.stderr)
    );
    let state_after_watch = LibraryStore::open_existing(&lib_default)
        .unwrap()
        .load_state()
        .unwrap();
    assert!(state_after_watch.get_asset(aid_w).is_some());

    // 8. Multi-source `mud lib sync --from s1 --from s2 --dry-run` counts both sources & `sync` scrubs stored `auth_env`.
    let s1 = tmp.path().join("src_merge_1.sqlite");
    let s2 = tmp.path().join("src_merge_2.sqlite");
    let lib_s1 = LibraryStore::init(
        &s1,
        mudroom_catalog::LibraryInitOptions {
            catalog_id: Some("mudroom".to_owned()),
            library_id: None,
            actor_id: Some(mudroom_catalog::ActorId::parse("merge-s1").unwrap()),
            force: true,
        },
    )
    .unwrap();
    let lib_s2 = LibraryStore::init(
        &s2,
        mudroom_catalog::LibraryInitOptions {
            catalog_id: Some("mudroom".to_owned()),
            library_id: None,
            actor_id: Some(mudroom_catalog::ActorId::parse("merge-s2").unwrap()),
            force: true,
        },
    )
    .unwrap();
    let (mut c1, w1) = lib_s1.next_clock().unwrap();
    lib_s1
        .append_events(&[mudroom_catalog::CatalogEvent::new(
            c1.tick(w1),
            mudroom_catalog::CatalogOp::UpsertAsset {
                asset_id: AssetId(blake3::hash(b"MULTI-SRC-1")),
                byte_len: Some(11),
                format: Some("DNG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap()])
        .unwrap();
    let (mut c2, w2) = lib_s2.next_clock().unwrap();
    lib_s2
        .append_events(&[mudroom_catalog::CatalogEvent::new(
            c2.tick(w2),
            mudroom_catalog::CatalogOp::UpsertAsset {
                asset_id: AssetId(blake3::hash(b"MULTI-SRC-2")),
                byte_len: Some(12),
                format: Some("DNG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap()])
        .unwrap();

    let assets_before = LibraryStore::open_existing(&lib_default)
        .unwrap()
        .status()
        .unwrap()
        .assets;
    let multi_dry = Command::new(bin())
        .args([
            "lib",
            "sync",
            "--library",
            lib_default.to_str().unwrap(),
            "--from",
            s1.to_str().unwrap(),
            "--from",
            s2.to_str().unwrap(),
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        multi_dry.status.success(),
        "{}",
        String::from_utf8_lossy(&multi_dry.stderr)
    );
    let md_v: Value = serde_json::from_slice(&multi_dry.stdout).unwrap();
    assert_eq!(md_v["assets_before"], assets_before);
    assert_eq!(md_v["assets_after"], assets_before + 2);
    assert_eq!(md_v["dry_run"], true);

    // P1 #4: `mud lib sync` scrubs stored `repo_remotes[*].auth_env` secrets from errors.
    let add_bad = Command::new(bin())
        .args([
            "lib",
            "remote",
            "add",
            "hub_bad",
            "https://alice@127.0.0.1:1/mudroom",
            "--auth-env",
            "TEST_MUD_LIB_PW",
            "--library",
            lib_default.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        add_bad.status.success(),
        "{}",
        String::from_utf8_lossy(&add_bad.stderr)
    );
    let sync_bad_err = Command::new(bin())
        .env("TEST_MUD_LIB_PW", "SuperSecretMirrorPw99")
        .args([
            "lib",
            "sync",
            "hub_bad",
            "--library",
            lib_default.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!sync_bad_err.status.success());
    let bad_stderr = String::from_utf8_lossy(&sync_bad_err.stderr);
    assert!(
        !bad_stderr.contains("SuperSecretMirrorPw99"),
        "stored auth_env secret leaked: {bad_stderr}"
    );
}
