use std::fs;
use std::path::Path;
use std::process::Command;

use libimg_codec::encode_jpeg;
use libimg_core::{
    BitDepth, ChannelLayout, ImageSpec, MetadataPolicy, PixelFormat, ResourceBudget, SampleType,
};
use mudroom_catalog::{
    ActorId, CanonicalCatalogSnapshot, CatalogEvent, CatalogExporter, CatalogOp, CatalogState,
    CollectionId, CollectionRole, DecodedLinearFrame, ExportImageFormat, ExportOptions,
    ExportTarget, FaceRegion, Flag, HlcClock, LightroomAdapter, LocationBinding, LocationRole,
    PersonId, Rating, RegionId, RegionKind, RegionRect, RegionSubject, TagProvenance, VariantId,
    VariantRef, decode_path_to_linear, encode_linear_frame,
};
use mudroom_core::{AssetId, EndpointUri, RelPath};
use mudroom_io::{hash_bytes, hash_file};
use serde_json::Value;
use tempfile::TempDir;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_mud")
}

fn run_mud(args: &[&str]) -> Value {
    let out = Command::new(bin()).args(args).output().expect("spawn mud");
    assert!(
        out.status.success(),
        "mud {:?} failed (exit={:?}):\nstdout:\n{}\nstderr:\n{}",
        args,
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "mud {:?} did not emit valid JSON ({e}):\nstdout:\n{}",
            args,
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

fn make_textured_png(path: &Path, r_bias: f32, g_bias: f32, b_bias: f32) -> Vec<u8> {
    let w = 48u32;
    let h = 32u32;
    let mut px = Vec::with_capacity((w * h) as usize);
    for y in 0..h {
        for x in 0..w {
            let fx = x as f32 / (w - 1) as f32;
            let fy = y as f32 / (h - 1) as f32;
            let r = (0.12 + 0.35 * fx + r_bias).clamp(0.02, 0.85);
            let g = (0.15 + 0.30 * fy + g_bias).clamp(0.02, 0.85);
            let b = (0.18 + 0.25 * (1.0 - fx) + b_bias).clamp(0.02, 0.85);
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
    fs::write(path, &bytes).unwrap();
    bytes
}

fn build_lrcat_with_previews(dir: &Path) -> std::path::PathBuf {
    fs::create_dir_all(dir).unwrap();
    let media_dir = dir.join("Shoot");
    fs::create_dir_all(&media_dir).unwrap();

    let actor = ActorId::parse("wf-lr-seed").unwrap();
    let now_ms = 1_780_000_000_000i64;
    let mut clock = HlcClock::new(actor.clone(), now_ms);
    let mut state = CatalogState::new("wf-lr-shoot").unwrap();

    let online_bytes = make_textured_png(&media_dir.join("LR_ONLINE_01.png"), 0.08, 0.04, 0.02);
    let online_id = AssetId(blake3::hash(&online_bytes));
    let offline_id = AssetId(blake3::hash(b"wf-lr-offline-raw-02"));

    let fmt = PixelFormat::new(ChannelLayout::Rgb, SampleType::U8, BitDepth::B8, false).unwrap();
    let mut rgb = Vec::with_capacity(48 * 32 * 3);
    for y in 0..32u32 {
        for x in 0..48u32 {
            rgb.push(((x * 5 + y * 3) % 220) as u8);
            rgb.push(((x * 2 + y * 7) % 220) as u8);
            rgb.push(((200 - (x + y) * 2) % 220) as u8);
        }
    }
    let prev_jpg = encode_jpeg(&ImageSpec::new(48, 32, fmt).unwrap(), &rgb).unwrap();
    let smart_dng_tiff = {
        let mut frame_px = Vec::with_capacity(48 * 32);
        for c in rgb.as_chunks::<3>().0 {
            frame_px.push([
                f32::from(c[0]) / 255.0,
                f32::from(c[1]) / 255.0,
                f32::from(c[2]) / 255.0,
                1.0,
            ]);
        }
        let frame = DecodedLinearFrame::new(48, 32, frame_px).unwrap();
        encode_linear_frame(
            &frame,
            ExportImageFormat::Tiff,
            MetadataPolicy::KeepAll,
            None,
            &ResourceBudget::default(),
        )
        .unwrap()
    };

    let media_uri = EndpointUri::parse(&format!("file://{}", media_dir.display())).unwrap();
    let offline_uri = EndpointUri::parse("file:///offline/archive_drive").unwrap();
    let col_id = CollectionId::parse("col-lr-selects").unwrap();

    let evs = vec![
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::UpsertAsset {
                asset_id: online_id,
                byte_len: Some(online_bytes.len() as u64),
                format: Some("png".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::UpsertLocation {
                asset_id: online_id,
                binding: LocationBinding {
                    endpoint_uri: media_uri,
                    rel_path: RelPath::parse("LR_ONLINE_01.png").unwrap(),
                    role: LocationRole::Original,
                    present: true,
                    byte_len: Some(online_bytes.len() as u64),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::SetRating {
                asset_id: online_id,
                rating: Rating::new(5).unwrap(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::SetFlag {
                asset_id: online_id,
                flag: Flag::Pick,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::SetCaptureInfo {
                asset_id: online_id,
                capture_time: Some("2026-07-04T09:15:00Z".to_owned()),
                camera_make: Some("NIKON CORPORATION".to_owned()),
                camera_model: Some("NIKON Z f".to_owned()),
                lens: Some("NIKKOR Z 40mm f/2".to_owned()),
                orientation: None,
                gps: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::UpsertFaceRegion {
                asset_id: online_id,
                region: FaceRegion {
                    id: RegionId::parse("face-kenji-1").unwrap(),
                    kind: RegionKind::Face,
                    rect: RegionRect {
                        x: 0.2,
                        y: 0.2,
                        w: 0.3,
                        h: 0.3,
                    },
                    subject: RegionSubject::Named(PersonId::parse("kenji").unwrap()),
                    display_name: Some("Kenji".to_owned()),
                    provenance: TagProvenance::Human { actor_id: actor },
                    detector_landmarks: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::UpsertAsset {
                asset_id: offline_id,
                byte_len: None,
                format: Some("arw".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::UpsertLocation {
                asset_id: offline_id,
                binding: LocationBinding {
                    endpoint_uri: offline_uri,
                    rel_path: RelPath::parse("OFF_LR_02.ARW").unwrap(),
                    role: LocationRole::Original,
                    present: false,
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
            CatalogOp::UpsertCollection {
                id: col_id.clone(),
                name: "LrSelects".to_owned(),
                parent_id: None,
                role: CollectionRole::Album,
                sort_order: 0,
                smart_query: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::AddCollectionItem {
                collection_id: col_id,
                item: VariantRef {
                    asset_id: online_id,
                    variant_id: VariantId::master(),
                },
                order_key: 1.0,
            },
        )
        .unwrap(),
    ];
    for ev in evs {
        state.apply_event(&ev).unwrap();
    }

    let lrcat = dir.join("Studio.lrcat");
    LightroomAdapter
        .export(
            &state,
            &ExportTarget::Path(lrcat.clone()),
            &ExportOptions {
                allow_db_copy_write: true,
                ..Default::default()
            },
        )
        .unwrap();

    // Populate both `Studio Smart Previews.lrdata` (DNG) and `Studio Previews.lrdata` (.lrprev JPEG pyramid)
    let sp_dir = dir.join("Studio Smart Previews.lrdata");
    let std_dir = dir.join("Studio Previews.lrdata");
    fs::create_dir_all(sp_dir.join("0")).unwrap();
    fs::create_dir_all(std_dir.join("0")).unwrap();
    let off_hex = offline_id.to_hex();
    fs::write(
        sp_dir.join(format!("0/mr-file-{off_hex}.dng")),
        &smart_dng_tiff,
    )
    .unwrap();
    let mut lrprev_blob = b"AgHg\x00\x01\x00\x00meta".to_vec();
    lrprev_blob.extend_from_slice(&prev_jpg);
    fs::write(
        std_dir.join(format!(
            "0/mr-img-{}-1-deadbeef01234567.lrprev",
            &off_hex[..8]
        )),
        &lrprev_blob,
    )
    .unwrap();

    lrcat
}

#[test]
fn cli_five_step_personal_workflow_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let lr_dir = tmp.path().join("lr_source");
    let lrcat = build_lrcat_with_previews(&lr_dir);
    let canon_path = tmp.path().join("lr_converted.mudroom.cat.json");
    let lib_path = tmp.path().join("studio_library.sqlite");

    let card_a = tmp.path().join("card_a");
    let card_b = tmp.path().join("card_b_unmounted");
    let extra_ingest_dir = tmp.path().join("extra_ingest");
    let dest_a = tmp.path().join("dest_a_nvme");
    let dest_b = tmp.path().join("dest_b_unmounted");
    fs::create_dir_all(&card_a).unwrap();
    fs::create_dir_all(&extra_ingest_dir).unwrap();
    fs::create_dir_all(&dest_a).unwrap();

    let a1_bytes = make_textured_png(&card_a.join("PHOTO_A1.png"), 0.05, 0.05, 0.05);
    let a1_hash = hash_bytes(&a1_bytes);
    let extra_bytes = make_textured_png(&extra_ingest_dir.join("INGEST_01.png"), 0.12, 0.02, 0.08);
    let extra_hash = hash_bytes(&extra_bytes);

    let lib_s = lib_path.to_str().unwrap();

    // -------------------------------------------------------------------------
    // Step 0: Import realistic .lrcat + Smart Previews.lrdata + Previews.lrdata (`--previews all`)
    // -------------------------------------------------------------------------
    let conv_v = run_mud(&[
        "lib",
        "convert",
        lrcat.to_str().unwrap(),
        canon_path.to_str().unwrap(),
        "--previews",
        "all",
        "--json",
    ]);
    assert_eq!(conv_v["source_format"], "lightroom");
    assert_eq!(conv_v["import"]["assets_processed"], 2);

    let snap = CanonicalCatalogSnapshot::read_from_file(&canon_path).unwrap();
    let assets = snap.state.active_assets();
    assert_eq!(assets.len(), 2);
    let lr_online = assets
        .iter()
        .find(|a| a.metadata.rating == Rating::new(5).unwrap())
        .expect("5-star online Lightroom asset");
    assert_eq!(
        lr_online.metadata.camera_model.as_deref(),
        Some("NIKON Z f")
    );
    assert_eq!(lr_online.metadata.face_regions.len(), 1);
    assert_eq!(
        lr_online.metadata.face_regions[0].display_name.as_deref(),
        Some("Kenji")
    );
    let lr_offline = assets
        .iter()
        .find(|a| a.id != lr_online.id)
        .expect("offline Lightroom asset with previews");
    assert!(
        lr_offline
            .locations
            .iter()
            .any(|l| l.role == LocationRole::SmartPreview && l.present),
        "expected SmartPreview location from Smart Previews.lrdata"
    );
    assert!(
        lr_offline
            .locations
            .iter()
            .any(|l| l.role == LocationRole::PreviewCache && l.present),
        "expected PreviewCache location from Previews.lrdata"
    );
    assert!(
        snap.state
            .active_collections()
            .iter()
            .any(|c| c.name == "LrSelects"),
        "expected LrSelects collection imported from .lrcat"
    );

    run_mud(&["lib", "init", lib_s, "--id", "personal-workflow", "--json"]);
    let merge_v = run_mud(&[
        "lib",
        "sync",
        "--library",
        lib_s,
        "--from",
        canon_path.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(merge_v["assets_after"], 2);
    assert!(merge_v["collections_after"].as_u64().unwrap() >= 1);

    // -------------------------------------------------------------------------
    // Step 1: Ingest photos (`mud io copy` + `mud lib import`)
    // -------------------------------------------------------------------------
    let copy_v = run_mud(&[
        "io",
        "copy",
        &format!("file://{}", extra_ingest_dir.display()),
        &format!("file://{}", dest_a.display()),
        "--template",
        "{stem}.{ext_lower}",
        "--json",
    ]);
    assert_eq!(copy_v["files_succeeded"], 1);
    assert_eq!(
        hash_file(&dest_a.join("INGEST_01.png")).unwrap().0,
        extra_hash
    );

    let ing_v = run_mud(&[
        "lib",
        "import",
        "--library",
        lib_s,
        extra_ingest_dir.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(ing_v["assets_created"], 1);

    // -------------------------------------------------------------------------
    // Step 2: Destination & source availability sync
    // -------------------------------------------------------------------------
    run_mud(&[
        "io",
        "locations",
        "add",
        "CardA",
        card_a.to_str().unwrap(),
        "--id",
        "loc-card-a",
        "--role",
        "source-only",
        "--library",
        lib_s,
        "--json",
    ]);
    run_mud(&[
        "io",
        "locations",
        "add",
        "CardB",
        card_b.to_str().unwrap(),
        "--id",
        "loc-card-b",
        "--role",
        "source-only",
        "--library",
        lib_s,
        "--json",
    ]);
    run_mud(&[
        "io",
        "locations",
        "add",
        "DestA",
        dest_a.to_str().unwrap(),
        "--id",
        "loc-dest-a",
        "--role",
        "archive",
        "--library",
        lib_s,
        "--json",
    ]);
    run_mud(&[
        "io",
        "locations",
        "add",
        "DestB",
        dest_b.to_str().unwrap(),
        "--id",
        "loc-dest-b",
        "--role",
        "mirror",
        "--library",
        lib_s,
        "--json",
    ]);

    run_mud(&[
        "io",
        "watcher",
        "add",
        "SyncDestWatcher",
        "--id",
        "w-dest-sync",
        "--from",
        "loc-card-a",
        "--to",
        "loc-dest-a",
        "--to",
        "loc-dest-b",
        "--trigger",
        "continuous",
        "--filter",
        "immediate",
        "--template",
        "{stem}.{ext_lower}",
        "--library",
        lib_s,
        "--json",
    ]);

    // Ingest from CardA while DestB is offline -> DestA gets PHOTO_A1.png, DestB must NOT exist
    let w1 = run_mud(&[
        "io",
        "watcher",
        "run-once",
        "w-dest-sync",
        "--library",
        lib_s,
        "--json",
    ]);
    assert_eq!(w1["run_state"]["state"], "active");
    assert_eq!(w1["transfer_report"]["files_succeeded"], 1);
    assert_eq!(hash_file(&dest_a.join("PHOTO_A1.png")).unwrap().0, a1_hash);
    assert!(
        !dest_b.exists(),
        "offline DestB must not have a premature stub directory created"
    );

    // Mount DestB and run watcher again -> missing PHOTO_A1.png replicates to DestB with exact blake3
    fs::create_dir_all(&dest_b).unwrap();
    let w2 = run_mud(&[
        "io",
        "watcher",
        "run-once",
        "w-dest-sync",
        "--library",
        lib_s,
        "--json",
    ]);
    assert_eq!(w2["run_state"]["state"], "active");
    assert_eq!(w2["transfer_report"]["files_succeeded"], 1);
    assert_eq!(hash_file(&dest_b.join("PHOTO_A1.png")).unwrap().0, a1_hash);

    // Source availability sync: CardB starts offline -> mounts with PHOTO_B1.png -> syncs to DestA & DestB
    run_mud(&[
        "io",
        "watcher",
        "add",
        "SyncSourceBWatcher",
        "--id",
        "w-src-b",
        "--from",
        "loc-card-b",
        "--to",
        "loc-dest-a",
        "--to",
        "loc-dest-b",
        "--trigger",
        "on-mount",
        "--filter",
        "immediate",
        "--template",
        "{stem}.{ext_lower}",
        "--library",
        lib_s,
        "--json",
    ]);
    let wb_off = run_mud(&[
        "io",
        "watcher",
        "run-once",
        "w-src-b",
        "--library",
        lib_s,
        "--json",
    ]);
    assert_eq!(wb_off["run_state"]["state"], "waiting_for_location");

    fs::create_dir_all(&card_b).unwrap();
    let b1_bytes = make_textured_png(&card_b.join("PHOTO_B1.png"), 0.02, 0.14, 0.06);
    let b1_hash = hash_bytes(&b1_bytes);
    let wb_on = run_mud(&[
        "io",
        "watcher",
        "run-once",
        "w-src-b",
        "--library",
        lib_s,
        "--json",
    ]);
    assert_eq!(wb_on["run_state"]["state"], "active");
    assert_eq!(wb_on["transfer_report"]["files_succeeded"], 1);
    assert_eq!(hash_file(&dest_a.join("PHOTO_B1.png")).unwrap().0, b1_hash);
    assert_eq!(hash_file(&dest_b.join("PHOTO_B1.png")).unwrap().0, b1_hash);

    // -------------------------------------------------------------------------
    // Step 3: Add ingested/synced photos to a library collection
    // -------------------------------------------------------------------------
    let col_create = run_mud(&[
        "lib",
        "query",
        "--collection",
        "=Workflow Selects",
        "--library",
        lib_s,
        "--json",
    ]);
    assert_eq!(col_create["events_emitted"], 1);

    let assets_arg = format!("{},{}", a1_hash.to_hex(), b1_hash.to_hex());
    let col_add = run_mud(&[
        "lib",
        "query",
        "--collection",
        "+Workflow Selects",
        "--assets",
        &assets_arg,
        "--library",
        lib_s,
        "--json",
    ]);
    assert_eq!(col_add["matched_assets"], 2);

    // Exercise `--collection +Name`, `--collection -Name`, `--list-collections`, and smart-collection rejection
    run_mud(&[
        "lib",
        "query",
        "--collection",
        "+Workflow Selects",
        "--assets",
        &extra_hash.to_hex(),
        "--library",
        lib_s,
        "--json",
    ]);
    run_mud(&[
        "lib",
        "query",
        "--collection",
        "-Workflow Selects",
        "--assets",
        &extra_hash.to_hex(),
        "--library",
        lib_s,
        "--json",
    ]);
    let col_list = run_mud(&[
        "lib",
        "query",
        "--list-collections",
        "--library",
        lib_s,
        "--json",
    ]);
    let wf_row = col_list
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "Workflow Selects")
        .expect("Workflow Selects in collection list");
    assert_eq!(wf_row["item_count"], 2);

    run_mud(&[
        "lib",
        "query",
        "rating:>=5",
        "--save-smart",
        "FiveStars",
        "--library",
        lib_s,
        "--json",
    ]);
    let bad_smart_add = Command::new(bin())
        .args([
            "lib",
            "query",
            "--collection",
            "+FiveStars",
            "--assets",
            &a1_hash.to_hex(),
            "--library",
            lib_s,
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!bad_smart_add.status.success());

    let col_search = run_mud(&[
        "lib",
        "query",
        "",
        "--in-collection",
        "Workflow Selects",
        "--library",
        lib_s,
        "--json",
    ]);
    assert_eq!(col_search["total"], 2);

    // Export unedited baseline PNG before applying edits
    let base_out = tmp.path().join("export_baseline");
    let base_exp = run_mud(&[
        "lib",
        "export",
        "--to",
        base_out.to_str().unwrap(),
        "--library",
        lib_s,
        "--assets",
        &a1_hash.to_hex(),
        "--format",
        "png",
        "--json",
    ]);
    assert_eq!(base_exp["published"], 1);
    let base_png_path = fs::read_dir(&base_out)
        .unwrap()
        .filter_map(|e| e.ok().map(|d| d.path()))
        .find(|p| p.extension().is_some_and(|e| e == "png"))
        .expect("baseline exported PNG");

    // -------------------------------------------------------------------------
    // Step 4: Edit (`mud edit apply`) exposure, highlights, shadows, WB, levels, and tone_curve
    // -------------------------------------------------------------------------
    let edit_v = run_mud(&[
        "edit",
        "apply",
        "--catalog",
        lib_s,
        "--collection",
        "Workflow Selects",
        "--ev",
        "0.85",
        "--highlights",
        "-30",
        "--shadows",
        "35",
        "--wb-temp",
        "6800",
        "--wb-tint",
        "14",
        "--whites",
        "22",
        "--blacks",
        "-16",
        "--tone-curve",
        "0:0,0.25:0.38,0.75:0.84,1:1",
        "--json",
    ]);
    assert_eq!(edit_v["updated"], 2);

    let vars_v = run_mud(&[
        "edit",
        "variants",
        "list",
        "--catalog",
        lib_s,
        "--assets",
        &a1_hash.to_hex(),
        "--json",
    ]);
    let delta = &vars_v[0]["variants"][0]["edit_delta"];
    assert!((delta["ev_delta"].as_f64().unwrap() - 0.85).abs() < 1e-6);
    assert!((delta["highlights"].as_f64().unwrap() - (-30.0)).abs() < 1e-6);
    assert!((delta["shadows"].as_f64().unwrap() - 35.0).abs() < 1e-6);
    assert!((delta["wb_temp_k"].as_f64().unwrap() - 6800.0).abs() < 1e-6);
    assert!((delta["wb_tint"].as_f64().unwrap() - 14.0).abs() < 1e-6);
    assert!((delta["whites"].as_f64().unwrap() - 22.0).abs() < 1e-6);
    assert!((delta["blacks"].as_f64().unwrap() - (-16.0)).abs() < 1e-6);
    assert_eq!(delta["tone_curve"].as_array().unwrap().len(), 4);

    // -------------------------------------------------------------------------
    // Step 5: Export edited files (`mud lib export`) in PNG, JPEG, and TIFF + decoded pixel diff
    // -------------------------------------------------------------------------
    let out_png = tmp.path().join("export_png");
    let out_jpg = tmp.path().join("export_jpg");
    let out_tif = tmp.path().join("export_tif");

    let exp_png = run_mud(&[
        "lib",
        "export",
        "--to",
        out_png.to_str().unwrap(),
        "--library",
        lib_s,
        "--collection",
        "Workflow Selects",
        "--format",
        "png",
        "--force",
        "--json",
    ]);
    assert_eq!(exp_png["published"], 2);

    let exp_jpg = run_mud(&[
        "lib",
        "export",
        "--to",
        out_jpg.to_str().unwrap(),
        "--library",
        lib_s,
        "--collection",
        "Workflow Selects",
        "--format",
        "jpeg",
        "--quality",
        "92",
        "--force",
        "--json",
    ]);
    assert_eq!(exp_jpg["published"], 2);

    let exp_tif = run_mud(&[
        "lib",
        "export",
        "--to",
        out_tif.to_str().unwrap(),
        "--library",
        lib_s,
        "--collection",
        "Workflow Selects",
        "--format",
        "tiff",
        "--force",
        "--json",
    ]);
    assert_eq!(exp_tif["published"], 2);

    let jpg_file = fs::read_dir(&out_jpg)
        .unwrap()
        .filter_map(|e| e.ok().map(|d| d.path()))
        .find(|p| p.extension().is_some_and(|e| e == "jpg" || e == "jpeg"))
        .expect("exported JPEG");
    assert!(fs::read(&jpg_file).unwrap().starts_with(b"\xFF\xD8\xFF"));

    let tif_file = fs::read_dir(&out_tif)
        .unwrap()
        .filter_map(|e| e.ok().map(|d| d.path()))
        .find(|p| p.extension().is_some_and(|e| e == "tif" || e == "tiff"))
        .expect("exported TIFF");
    let tif_bytes = fs::read(&tif_file).unwrap();
    assert!(
        tif_bytes.starts_with(b"II*\x00") || tif_bytes.starts_with(b"MM\x00*"),
        "invalid TIFF magic bytes"
    );

    let edited_png_path = fs::read_dir(&out_png)
        .unwrap()
        .filter_map(|e| e.ok().map(|d| d.path()))
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains("PHOTO_A1") && n.ends_with(".png"))
        })
        .expect("edited PHOTO_A1 PNG");
    assert!(
        fs::read(&edited_png_path)
            .unwrap()
            .starts_with(b"\x89PNG\r\n\x1a\n")
    );

    let base_dec =
        decode_path_to_linear(&base_png_path, &ResourceBudget::default(), false).unwrap();
    let edit_dec =
        decode_path_to_linear(&edited_png_path, &ResourceBudget::default(), false).unwrap();
    assert_eq!(
        (base_dec.width, base_dec.height),
        (edit_dec.width, edit_dec.height)
    );
    let mut sum_delta = 0.0f64;
    let mut changed_px = 0usize;
    for (a, b) in base_dec.rgba_f32.iter().zip(&edit_dec.rgba_f32) {
        let d = (f64::from(a[0]) - f64::from(b[0])).abs()
            + (f64::from(a[1]) - f64::from(b[1])).abs()
            + (f64::from(a[2]) - f64::from(b[2])).abs();
        if d > 0.02 {
            changed_px += 1;
        }
        sum_delta += d;
    }
    let mean_delta = sum_delta / base_dec.rgba_f32.len() as f64;
    assert!(
        changed_px > 500 && mean_delta > 0.05,
        "exported edited PNG pixels did not shift meaningfully from baseline (changed={changed_px}, mean_delta={mean_delta:.4})"
    );
}
