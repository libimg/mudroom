use std::path::Path;

use libimg_core::{MetadataPolicy, ResourceBudget};
use mudroom_catalog::{
    ActorId, ApplePhotosBundlePublisher, CatalogEvent, CatalogOp, CatalogState, EditSelector,
    ExportImageFormat, GpsCoords, HlcClock, LocalDirectoryPublisher, LocationBinding, LocationRole,
    PublishOffline, PublishRecord, PublishRenderPreset, PublishSourceTier, PublishStatus,
    PublishTargetConfig, PublishTargetKind, Variant, VariantId, build_policy_xmp_sidecar,
    compute_publish_fingerprint, encode_linear_frame, execute_publish_plan, get_publish_record,
    open_builtin_publish_destination, plan_publish, resolve_existing_location_uri,
};
use mudroom_core::{AssetId, EndpointUri, RelPath};
use tempfile::TempDir;

fn write_test_png(path: &Path, width: u32, height: u32, rgb: [f32; 3]) {
    let px_count = (width * height) as usize;
    let frame = mudroom_catalog::DecodedLinearFrame::new(
        width,
        height,
        vec![[rgb[0], rgb[1], rgb[2], 1.0]; px_count],
    )
    .unwrap();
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

fn seed_asset_events(
    clock: &mut HlcClock,
    now_ms: i64,
    id: AssetId,
    dir: &Path,
    filename: &str,
    loc: (LocationRole, bool),
    capture_time: Option<&str>,
) -> Vec<CatalogEvent> {
    let (role, present) = loc;
    let uri = EndpointUri::parse(&format!("file://{}", dir.display())).unwrap();
    let rel = RelPath::parse(filename).unwrap();
    let mut evs = vec![
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::UpsertAsset {
                asset_id: id,
                byte_len: None,
                format: Some("png".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::UpsertLocation {
                asset_id: id,
                binding: LocationBinding {
                    endpoint_uri: uri,
                    rel_path: rel,
                    role,
                    present,
                    byte_len: None,
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
    ];
    if let Some(ct) = capture_time {
        evs.push(
            CatalogEvent::new(
                clock.tick(now_ms),
                CatalogOp::SetCaptureInfo {
                    asset_id: id,
                    capture_time: Some(ct.to_owned()),
                    camera_make: None,
                    camera_model: None,
                    lens: None,
                    orientation: None,
                    gps: None,
                },
            )
            .unwrap(),
        );
    }
    evs
}

#[test]
fn publish_incremental_idempotency_offline_guard_and_retract() {
    let tmp = TempDir::new().unwrap();
    let media_dir = tmp.path().join("media");
    let proxy_dir = tmp.path().join("proxies");
    let out_dir = tmp.path().join("published");
    let apple_dir = tmp.path().join("apple_bundle");
    std::fs::create_dir_all(&media_dir).unwrap();
    std::fs::create_dir_all(&proxy_dir).unwrap();

    let img_1 = media_dir.join("one.png");
    let img_2_proxy = proxy_dir.join("two_proxy.jpg");
    write_test_png(&img_1, 32, 32, [0.3, 0.4, 0.5]);
    write_test_png(&img_2_proxy, 32, 32, [0.5, 0.3, 0.2]);

    let actor = ActorId::parse("publisher").unwrap();
    let mut clock = HlcClock::new(actor, 20_000);
    let mut state = CatalogState::new("publish-test").unwrap();

    let id1 = AssetId(blake3::hash(b"pub-1"));
    let id2 = AssetId(blake3::hash(b"pub-2"));

    let mut evs1 = seed_asset_events(
        &mut clock,
        20_000,
        id1,
        &media_dir,
        "one.png",
        (LocationRole::Original, true),
        Some("2026-06-02T09:00:00Z"),
    );
    evs1.push(
        CatalogEvent::new(
            clock.tick(20_000),
            CatalogOp::SetRating {
                asset_id: id1,
                rating: mudroom_catalog::Rating::new(5).unwrap(),
            },
        )
        .unwrap(),
    );
    state.apply_events(&evs1).unwrap();

    // Asset 2 has offline original (`missing.png`) + local SmartPreview (`two_proxy.jpg`).
    let mut evs2 = seed_asset_events(
        &mut clock,
        20_001,
        id2,
        Path::new("/nonexistent_nas_mount"),
        "missing.png",
        (LocationRole::Original, false),
        None,
    );
    evs2.push(
        CatalogEvent::new(
            clock.tick(20_001),
            CatalogOp::UpsertLocation {
                asset_id: id2,
                binding: LocationBinding {
                    endpoint_uri: EndpointUri::parse(&format!("file://{}", proxy_dir.display()))
                        .unwrap(),
                    rel_path: RelPath::parse("two_proxy.jpg").unwrap(),
                    role: LocationRole::SmartPreview,
                    present: true,
                    byte_len: None,
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
    );
    evs2.push(
        CatalogEvent::new(
            clock.tick(20_001),
            CatalogOp::SetRating {
                asset_id: id2,
                rating: mudroom_catalog::Rating::new(5).unwrap(),
            },
        )
        .unwrap(),
    );
    state.apply_events(&evs2).unwrap();

    // Verify fingerprint length-prefix separation between variant IDs.
    let a1_obj = state.get_asset(id1).unwrap();
    let v_master = Variant::master();
    let mut v_alt = Variant::master();
    v_alt.id = VariantId::parse("alt").unwrap();
    let preset = PublishRenderPreset {
        format: ExportImageFormat::Png,
        write_sidecar_xmp: true,
        ..Default::default()
    };
    let target_cfg = PublishTargetConfig {
        target_id: "portfolio".to_owned(),
        destination_uri: format!("file://{}", out_dir.display()),
        target_kind: PublishTargetKind::LocalDir,
        scope_id: Some("best-of".to_owned()),
        offline_policy: PublishOffline::SkipOffline,
        retract_removed: true,
        force: false,
    };
    assert_ne!(
        compute_publish_fingerprint(&a1_obj, &v_master, &preset, &target_cfg).unwrap(),
        compute_publish_fingerprint(&a1_obj, &v_alt, &preset, &target_cfg).unwrap()
    );

    // 1. Strict offline preflight blocks Asset 2 and publishes Asset 1.
    let plan1 = plan_publish(
        &state,
        &EditSelector::Query("rating:>=5".to_owned()),
        "master",
        target_cfg.clone(),
        preset.clone(),
        &[],
    )
    .unwrap();
    assert_eq!(plan1.summary.new_count, 1);
    assert_eq!(plan1.summary.offline_blocked_count, 1);

    let mut dest = LocalDirectoryPublisher::new(out_dir.clone());
    let (_, rep1) = execute_publish_plan(
        &mut state,
        &mut clock,
        21_000,
        &plan1,
        &mut dest,
        &ResourceBudget::default(),
    )
    .unwrap();
    assert_eq!(rep1.published, 1);
    assert_eq!(rep1.skipped_offline, 1);
    assert!(out_dir.join("one.png").is_file());
    assert!(out_dir.join("one.xmp").is_file());

    // 2. Immediate re-publish is 100% idempotent (0 uploads, 1 Unchanged).
    let plan2 = plan_publish(
        &state,
        &EditSelector::Query("rating:>=5".to_owned()),
        "master",
        target_cfg.clone(),
        preset.clone(),
        &[],
    )
    .unwrap();
    assert_eq!(plan2.summary.unchanged_count, 1);
    assert_eq!(plan2.summary.new_count, 0);

    // 3. Opt-in proxy fallback publishes Asset 2 at SmartProxy2048 tier.
    let mut proxy_cfg = target_cfg.clone();
    proxy_cfg.offline_policy = PublishOffline::UseProxyIfAvailable;
    let plan3 = plan_publish(
        &state,
        &EditSelector::Query("rating:>=5".to_owned()),
        "master",
        proxy_cfg.clone(),
        preset.clone(),
        &[],
    )
    .unwrap();
    assert_eq!(plan3.summary.new_count, 1);
    assert_eq!(plan3.summary.unchanged_count, 1);
    let (_, rep3) = execute_publish_plan(
        &mut state,
        &mut clock,
        22_000,
        &plan3,
        &mut dest,
        &ResourceBudget::default(),
    )
    .unwrap();
    assert_eq!(rep3.published, 1);
    assert_eq!(
        get_publish_record(
            &state,
            "portfolio",
            Some("best-of"),
            id2,
            &VariantId::master()
        )
        .unwrap()
        .source_tier,
        PublishSourceTier::SmartProxy2048
    );

    // 4. Lowering Asset 2's rating removes it from `rating:>=5` -> retract_removed deletes file & records Retracted.
    state
        .apply_event(
            &CatalogEvent::new(
                clock.tick(23_000),
                CatalogOp::SetRating {
                    asset_id: id2,
                    rating: mudroom_catalog::Rating::new(2).unwrap(),
                },
            )
            .unwrap(),
        )
        .unwrap();
    let plan4 = plan_publish(
        &state,
        &EditSelector::Query("rating:>=5".to_owned()),
        "master",
        proxy_cfg,
        preset.clone(),
        &[],
    )
    .unwrap();
    assert_eq!(plan4.summary.removed_count, 1);
    let (_, rep4) = execute_publish_plan(
        &mut state,
        &mut clock,
        24_000,
        &plan4,
        &mut dest,
        &ResourceBudget::default(),
    )
    .unwrap();
    assert_eq!(rep4.retracted, 1);
    assert!(!out_dir.join("two_proxy.png").is_file());
    assert_eq!(
        get_publish_record(
            &state,
            "portfolio",
            Some("best-of"),
            id2,
            &VariantId::master()
        )
        .unwrap()
        .status,
        PublishStatus::Retracted
    );

    // 5. ApplePhotosBundlePublisher writes portable apple_photos_manifest.json + media/*.
    let apple_cfg = PublishTargetConfig {
        target_id: "apple-album".to_owned(),
        destination_uri: "applephotos://Summer".to_owned(),
        target_kind: PublishTargetKind::ApplePhotos,
        scope_id: None,
        offline_policy: PublishOffline::SkipOffline,
        retract_removed: false,
        force: false,
    };
    let apple_plan = plan_publish(
        &state,
        &EditSelector::Assets(vec![id1]),
        "master",
        apple_cfg,
        preset,
        &[],
    )
    .unwrap();
    let mut apple_dest = ApplePhotosBundlePublisher::new(apple_dir.clone(), "Summer");
    let (_, apple_rep) = execute_publish_plan(
        &mut state,
        &mut clock,
        25_000,
        &apple_plan,
        &mut apple_dest,
        &ResourceBudget::default(),
    )
    .unwrap();
    assert_eq!(apple_rep.published, 1);
    assert!(apple_dir.join("apple_photos_manifest.json").is_file());
    assert!(apple_dir.join("media").join("one.png").is_file());
}

#[test]
fn r1_regressions_secrets_sidecar_policy_fail_offline_collisions_and_apple_merge() {
    let tmp = TempDir::new().unwrap();
    let r1 = tmp.path().join("roll1");
    let r2 = tmp.path().join("roll2");
    let out_dir = tmp.path().join("out");
    let apple_dir = tmp.path().join("Summer.applephotos");
    std::fs::create_dir_all(&r1).unwrap();
    std::fs::create_dir_all(&r2).unwrap();
    write_test_png(&r1.join("IMG_0001.png"), 16, 16, [0.8, 0.2, 0.2]);
    write_test_png(&r2.join("IMG_0001.png"), 16, 16, [0.2, 0.8, 0.2]);

    let actor = ActorId::parse("r1-pub").unwrap();
    let mut clock = HlcClock::new(actor, 30_000);
    let mut state = CatalogState::new("pub-r1").unwrap();

    let id1 = AssetId(blake3::hash(b"roll1-img1"));
    let id2 = AssetId(blake3::hash(b"roll2-img1"));
    let id_offline = AssetId(blake3::hash(b"offline-img"));

    let mut evs1 = seed_asset_events(
        &mut clock,
        30_000,
        id1,
        &r1,
        "IMG_0001.png",
        (LocationRole::Original, true),
        Some("2026-07-01T10:00:00Z"),
    );
    evs1.push(
        CatalogEvent::new(
            clock.tick(30_000),
            CatalogOp::SetCaptureInfo {
                asset_id: id1,
                capture_time: Some("2026-07-01T10:00:00Z".into()),
                camera_make: None,
                camera_model: None,
                lens: None,
                orientation: None,
                gps: Some(GpsCoords {
                    latitude: 37.422,
                    longitude: -122.084,
                    altitude_m: Some(12.0),
                }),
            },
        )
        .unwrap(),
    );
    state.apply_events(&evs1).unwrap();
    state
        .apply_events(&seed_asset_events(
            &mut clock,
            30_001,
            id2,
            &r2,
            "IMG_0001.png",
            (LocationRole::Original, true),
            Some("2026-07-01T10:01:00Z"),
        ))
        .unwrap();
    state
        .apply_events(&seed_asset_events(
            &mut clock,
            30_002,
            id_offline,
            Path::new("/nonexistent_volume"),
            "missing.png",
            (LocationRole::Original, false),
            None,
        ))
        .unwrap();

    // 1. Credential scrubbing in PublishPlan & PublishRecord::validate.
    let dirty_uri = "https://alice:supersecret@dav.example.com/photos?token=tok123&album=1";
    let plan_dirty = plan_publish(
        &state,
        &EditSelector::Assets(vec![id1]),
        "master",
        PublishTargetConfig {
            target_id: dirty_uri.to_owned(),
            destination_uri: dirty_uri.to_owned(),
            ..Default::default()
        },
        PublishRenderPreset::default(),
        &[],
    )
    .unwrap();
    assert!(!plan_dirty.target.target_id.contains("supersecret"));
    assert!(!plan_dirty.target.target_id.contains("tok123"));
    assert!(!plan_dirty.target.destination_uri.contains("supersecret"));
    assert!(!plan_dirty.target.destination_uri.contains("tok123"));
    assert!(plan_dirty.target.destination_uri.contains("album=1"));

    let bad_rec = PublishRecord {
        target_id: "https://alice:secret@dav.example.com/photos".to_owned(),
        scope_id: None,
        asset_id: id1,
        variant_id: VariantId::master(),
        publish_fingerprint: [1u8; 32],
        source_tier: PublishSourceTier::FullOriginal,
        remote_item_id: None,
        remote_url: None,
        published_at_ms: 1,
        status: PublishStatus::Published,
    };
    assert!(bad_rec.validate().is_err());

    // 2. Sidecar XMP respects MetadataPolicy::StripAllExceptColor and MetadataPolicy::WebSafe.
    let a1 = state.get_asset(id1).unwrap();
    let budget = ResourceBudget::default();
    assert!(
        build_policy_xmp_sidecar(&a1, MetadataPolicy::StripAllExceptColor, &budget)
            .unwrap()
            .is_none()
    );
    let web_xmp = build_policy_xmp_sidecar(&a1, MetadataPolicy::web_safe(), &budget)
        .unwrap()
        .expect("WebSafe emits scrubbed XMP");
    assert!(!web_xmp.contains("GPSLatitude"));
    assert!(!web_xmp.contains("37.422"));

    // 3. applephotos:// traversal rejected.
    assert!(open_builtin_publish_destination("applephotos://../../escape", None).is_err());

    // 4. FailIfAnyOffline aborts execute_publish_plan with 0 uploads and 0 events.
    let fail_plan = plan_publish(
        &state,
        &EditSelector::Assets(vec![id1, id_offline]),
        "master",
        PublishTargetConfig {
            target_id: "fail-test".to_owned(),
            destination_uri: format!("file://{}", out_dir.display()),
            offline_policy: PublishOffline::FailIfAnyOffline,
            ..Default::default()
        },
        PublishRenderPreset::default(),
        &[],
    )
    .unwrap();
    let mut out_dest = LocalDirectoryPublisher::new(out_dir.clone());
    assert!(
        execute_publish_plan(
            &mut state,
            &mut clock,
            31_000,
            &fail_plan,
            &mut out_dest,
            &ResourceBudget::default(),
        )
        .is_err()
    );
    assert!(!out_dir.exists() || std::fs::read_dir(&out_dir).unwrap().next().is_none());

    // 5. Same-basename collision disambiguation & retract isolation.
    let col_cfg = PublishTargetConfig {
        target_id: "col-test".to_owned(),
        destination_uri: format!("file://{}", out_dir.display()),
        scope_id: Some("roll".to_owned()),
        retract_removed: true,
        ..Default::default()
    };
    let col_preset = PublishRenderPreset {
        format: ExportImageFormat::Png,
        ..Default::default()
    };
    let col_plan = plan_publish(
        &state,
        &EditSelector::Assets(vec![id1, id2]),
        "master",
        col_cfg.clone(),
        col_preset.clone(),
        &[],
    )
    .unwrap();
    let names: Vec<&str> = col_plan
        .items
        .iter()
        .map(|i| i.rel_filename.as_str())
        .collect();
    assert_eq!(names.len(), 2);
    assert_ne!(names[0], names[1]);
    let (_, rep_col) = execute_publish_plan(
        &mut state,
        &mut clock,
        32_000,
        &col_plan,
        &mut out_dest,
        &ResourceBudget::default(),
    )
    .unwrap();
    assert_eq!(rep_col.published, 2);
    assert!(out_dir.join(names[0]).is_file());
    assert!(out_dir.join(names[1]).is_file());

    // Retract id1 only -> id2's file must remain intact.
    let keep_only = if col_plan.items[0].asset_id == id1 {
        (
            id2,
            col_plan.items[1].rel_filename.clone(),
            col_plan.items[0].rel_filename.clone(),
        )
    } else {
        (
            id1,
            col_plan.items[0].rel_filename.clone(),
            col_plan.items[1].rel_filename.clone(),
        )
    };
    let retract_plan = plan_publish(
        &state,
        &EditSelector::Assets(vec![keep_only.0]),
        "master",
        col_cfg,
        col_preset.clone(),
        &[],
    )
    .unwrap();
    assert_eq!(retract_plan.summary.unchanged_count, 1);
    assert_eq!(retract_plan.summary.removed_count, 1);
    execute_publish_plan(
        &mut state,
        &mut clock,
        33_000,
        &retract_plan,
        &mut out_dest,
        &ResourceBudget::default(),
    )
    .unwrap();
    assert!(out_dir.join(&keep_only.1).is_file());
    assert!(!out_dir.join(&keep_only.2).is_file());

    // 6. Incremental ApplePhotosBundlePublisher::finalize retains previously published items.
    let ap_cfg = PublishTargetConfig {
        target_id: "ap-inc".to_owned(),
        destination_uri: "applephotos://Summer".to_owned(),
        scope_id: Some("ap".to_owned()),
        ..Default::default()
    };
    let ap_plan1 = plan_publish(
        &state,
        &EditSelector::Assets(vec![id1]),
        "master",
        ap_cfg.clone(),
        col_preset.clone(),
        &[],
    )
    .unwrap();
    let mut ap_dest1 = ApplePhotosBundlePublisher::new(apple_dir.clone(), "Summer");
    execute_publish_plan(
        &mut state,
        &mut clock,
        34_000,
        &ap_plan1,
        &mut ap_dest1,
        &ResourceBudget::default(),
    )
    .unwrap();

    let ap_plan2 = plan_publish(
        &state,
        &EditSelector::Assets(vec![id1, id2]),
        "master",
        ap_cfg,
        col_preset,
        &[],
    )
    .unwrap();
    assert_eq!(ap_plan2.summary.unchanged_count, 1);
    assert_eq!(ap_plan2.summary.new_count, 1);
    let mut ap_dest2 = ApplePhotosBundlePublisher::new(apple_dir.clone(), "Summer");
    execute_publish_plan(
        &mut state,
        &mut clock,
        35_000,
        &ap_plan2,
        &mut ap_dest2,
        &ResourceBudget::default(),
    )
    .unwrap();
    let manifest_raw =
        std::fs::read_to_string(apple_dir.join("apple_photos_manifest.json")).unwrap();
    let manifest: mudroom_catalog::ApplePhotosManifest =
        serde_json::from_str(&manifest_raw).unwrap();
    assert_eq!(manifest.assets.len(), 2);
    assert_eq!(manifest.albums[0].asset_refs.len(), 2);

    // 7. ExistingLocation resolution against catalog state.
    let loc_uri = resolve_existing_location_uri(&state, "roll1", &[]).unwrap();
    assert!(loc_uri.ends_with("roll1"));
}
