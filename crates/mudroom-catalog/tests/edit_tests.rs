use std::{collections::BTreeMap, path::Path};

use libimg_core::{MetadataPolicy, ResourceBudget};
use mudroom_catalog::{
    ActorId, AutoOp, BatchExecOptions, CatalogEvent, CatalogOp, CatalogState, ConflictPolicy,
    CropRect, EditDelta, EditPatch, EditSelector, ExportImageFormat, HlcClock, LocationBinding,
    LocationRole, MatchLookOptions, PatchValue, ScalarOp, Variant, VariantId,
    apply_mudroom_edit_to_frame, cluster_targets, commit_edit_plan, decode_path_to_linear,
    encode_linear_frame, extract_look_profile_from_path, fit_style_from_file_pairs,
    plan_edit_patch, plan_match_look, render_contact_sheet_png, resolve_edit_patch, undo_batch,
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
    capture: (Option<&str>, Option<&str>),
) -> Vec<CatalogEvent> {
    let (capture_time, camera_model) = capture;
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
    if capture_time.is_some() || camera_model.is_some() {
        evs.push(
            CatalogEvent::new(
                clock.tick(now_ms),
                CatalogOp::SetCaptureInfo {
                    asset_id: id,
                    capture_time: capture_time.map(ToOwned::to_owned),
                    camera_make: None,
                    camera_model: camera_model.map(ToOwned::to_owned),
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
fn edit_patch_algebra_clamping_auto_ops_and_undo_conflict_policies() {
    let tmp = TempDir::new().unwrap();
    let img_a = tmp.path().join("a.png");
    let img_b = tmp.path().join("b.png");
    write_test_png(&img_a, 32, 32, [0.05, 0.05, 0.06]);
    write_test_png(&img_b, 32, 32, [0.22, 0.18, 0.16]);

    let actor = ActorId::parse("tester").unwrap();
    let mut clock = HlcClock::new(actor, 1_000);
    let mut state = CatalogState::new("edit-test").unwrap();

    let a_id = AssetId(blake3::hash(b"asset-a"));
    let b_id = AssetId(blake3::hash(b"asset-b"));
    state
        .apply_events(&seed_asset_events(
            &mut clock,
            1_000,
            a_id,
            tmp.path(),
            "a.png",
            (Some("2026-06-01T10:00:00Z"), Some("Z9")),
        ))
        .unwrap();
    state
        .apply_events(&seed_asset_events(
            &mut clock,
            1_001,
            b_id,
            tmp.path(),
            "b.png",
            (Some("2026-06-01T10:00:05Z"), Some("Z9")),
        ))
        .unwrap();

    // Preserved foreign_passthrough must survive edit batches.
    let mut fp_map = BTreeMap::new();
    fp_map.insert("crs:GrainAmount".to_owned(), "25".to_owned());
    let mut master_a = Variant::master();
    master_a.foreign_passthrough = fp_map;
    state
        .apply_event(
            &CatalogEvent::new(
                clock.tick(1_002),
                CatalogOp::UpsertVariant {
                    asset_id: a_id,
                    variant: master_a,
                    base_revs: state.winning_variant_base_revs(a_id, &VariantId::master()),
                },
            )
            .unwrap(),
        )
        .unwrap();

    // 1. Resolve patch with clamping + auto_level + auto_wb + auto_crop.
    let patch = EditPatch {
        ev: Some(ScalarOp::Add(20.0)), // clamps to +8.0
        contrast: Some(ScalarOp::Set(15.0)),
        auto_ops: vec![
            AutoOp::AutoLevel {
                target_clip_pct: Some(0.5),
            },
            AutoOp::AutoWb,
            AutoOp::AutoCrop {
                aspect: Some((3, 2)),
            },
        ],
        ..Default::default()
    };
    let exec_opts = BatchExecOptions {
        search_roots: vec![tmp.path().to_path_buf()],
        ..Default::default()
    };
    let plan = plan_edit_patch(
        &state,
        &EditSelector::All,
        "master",
        None,
        &patch,
        "mud edit apply --ev-rel 20",
        &exec_opts,
    )
    .unwrap();
    assert_eq!(plan.matched_assets, 2);
    assert_eq!(plan.clusters.len(), 1);
    assert_eq!(plan.summary.would_update, 2);
    assert_eq!(plan.summary.predicted_clamped, 2);
    assert_eq!(plan.items[0].after.ev_delta, Some(8.0));
    assert!(plan.items[0].after.crop.is_some());

    let (batch_events, report) =
        commit_edit_plan(&mut state, &mut clock, 2_000, &plan, None).unwrap();
    assert_eq!(report.updated, 2);
    let mut events_log = batch_events.clone();
    // Verify foreign_passthrough on asset A was NOT clobbered.
    assert_eq!(
        state
            .get_asset(a_id)
            .unwrap()
            .variants
            .get(&VariantId::master())
            .unwrap()
            .foreign_passthrough
            .get("crs:GrainAmount")
            .map(String::as_str),
        Some("25")
    );

    // 2. Render contact sheet PNG from edited linear frames.
    let mut frames = Vec::new();
    for item in &plan.items {
        let p = tmp.path().join(if item.asset_id == a_id {
            "a.png"
        } else {
            "b.png"
        });
        let mut f = decode_path_to_linear(&p, &ResourceBudget::default(), false).unwrap();
        apply_mudroom_edit_to_frame(&mut f, &item.after, None, None, &ResourceBudget::default())
            .unwrap();
        frames.push(f);
    }
    let sheet_png = render_contact_sheet_png(&frames, 2, 64, &ResourceBudget::default()).unwrap();
    assert!(sheet_png.starts_with(b"\x89PNG"));

    // 3. Simulate post-batch edit on asset B only -> Abort must fail without mutating A.
    let b_edit = EditDelta {
        ev_delta: Some(-1.5),
        ..Default::default()
    };
    let b_post_ev = CatalogEvent::new(
        clock.tick(3_000),
        CatalogOp::UpsertVariant {
            asset_id: b_id,
            variant: Variant {
                id: VariantId::master(),
                name: None,
                is_master: true,
                look_profile_id: None,
                edit_delta: b_edit,
                foreign_passthrough: BTreeMap::new(),
            },
            base_revs: state.winning_variant_base_revs(b_id, &VariantId::master()),
        },
    )
    .unwrap();
    state.apply_event(&b_post_ev).unwrap();
    events_log.push(b_post_ev);

    assert!(
        undo_batch(
            &mut state,
            &events_log,
            &mut clock,
            4_000,
            &report.batch_id,
            ConflictPolicy::Abort
        )
        .is_err()
    );
    // Asset A still has post-batch ev_delta = 8.0.
    assert_eq!(
        state
            .get_asset(a_id)
            .unwrap()
            .variants
            .get(&VariantId::master())
            .unwrap()
            .edit_delta
            .ev_delta,
        Some(8.0)
    );

    // 4. Undo with ConflictPolicy::Skip reverts A cleanly while leaving B's later edit intact!
    let (undo_evs, undo_rep) = undo_batch(
        &mut state,
        &events_log,
        &mut clock,
        5_000,
        &report.batch_id,
        ConflictPolicy::Skip,
    )
    .unwrap();
    events_log.extend(undo_evs);
    assert_eq!(undo_rep.restored_variants, 1);
    assert_eq!(undo_rep.skipped.len(), 1);
    assert_eq!(
        state
            .get_asset(a_id)
            .unwrap()
            .variants
            .get(&VariantId::master())
            .unwrap()
            .edit_delta
            .ev_delta,
        None
    );
    assert_eq!(
        state
            .get_asset(b_id)
            .unwrap()
            .variants
            .get(&VariantId::master())
            .unwrap()
            .edit_delta
            .ev_delta,
        Some(-1.5)
    );

    // 5. Undo the undo_batch (redo) restores A's batch edit cleanly!
    let (_, redo_rep) = undo_batch(
        &mut state,
        &events_log,
        &mut clock,
        6_000,
        &undo_rep.undo_batch_id,
        ConflictPolicy::Abort,
    )
    .unwrap();
    assert_eq!(redo_rep.restored_variants, 1);
    assert_eq!(
        state
            .get_asset(a_id)
            .unwrap()
            .variants
            .get(&VariantId::master())
            .unwrap()
            .edit_delta
            .ev_delta,
        Some(8.0)
    );

    // Also validate pure patch algebra: relative WB scale + clear.
    let base = EditDelta {
        wb_temp_k: Some(5000.0),
        ..Default::default()
    };
    let scaled = resolve_edit_patch(
        &base,
        &EditPatch {
            wb_temp_k: Some(ScalarOp::Scale(1.1)),
            crop: Some(PatchValue::Set(CropRect {
                left: 0.1,
                top: 0.1,
                right: 0.9,
                bottom: 0.9,
                angle_deg: 0.0,
            })),
            ..Default::default()
        },
        None,
        false,
    )
    .unwrap();
    assert!((scaled.after.wb_temp_k.unwrap() - 5500.0).abs() < 1e-6);
}

#[test]
fn look_profile_matching_burst_smoothing_and_style_fitting() {
    let tmp = TempDir::new().unwrap();
    let hero = tmp.path().join("hero.png");
    let burst_1 = tmp.path().join("burst_1.png");
    let burst_2 = tmp.path().join("burst_2.png");
    let styled = tmp.path().join("styled.png");
    write_test_png(&hero, 48, 48, [0.25, 0.22, 0.18]);
    write_test_png(&burst_1, 48, 48, [0.12, 0.11, 0.10]);
    write_test_png(&burst_2, 48, 48, [0.14, 0.12, 0.11]);
    write_test_png(&styled, 48, 48, [0.30, 0.24, 0.16]);

    let profile = extract_look_profile_from_path(&hero, &ResourceBudget::default()).unwrap();
    let actor = ActorId::parse("matcher").unwrap();
    let mut clock = HlcClock::new(actor, 10_000);
    let mut state = CatalogState::new("look-test").unwrap();

    let id1 = AssetId(blake3::hash(b"burst-1"));
    let id2 = AssetId(blake3::hash(b"burst-2"));
    state
        .apply_events(&seed_asset_events(
            &mut clock,
            10_000,
            id1,
            tmp.path(),
            "burst_1.png",
            (Some("2026-06-01T12:00:00Z"), Some("Leica M11")),
        ))
        .unwrap();
    state
        .apply_events(&seed_asset_events(
            &mut clock,
            10_001,
            id2,
            tmp.path(),
            "burst_2.png",
            (Some("2026-06-01T12:00:02Z"), Some("Leica M11")),
        ))
        .unwrap();

    let exec_opts = BatchExecOptions {
        search_roots: vec![tmp.path().to_path_buf()],
        ..Default::default()
    };
    let plan = plan_match_look(
        &state,
        &EditSelector::All,
        "master",
        None,
        &MatchLookOptions {
            profile,
            look_profile_id: "hero-warm".to_owned(),
            creative_lut: None,
            smooth_bursts: true,
            smooth_options: libimg_ops::TemporalSmoothOptions::default(),
        },
        "mud edit match-look --smooth-bursts",
        &exec_opts,
    )
    .unwrap();
    assert_eq!(plan.clusters.len(), 1);
    assert_eq!(plan.matched_assets, 2);
    assert!(
        plan.items
            .iter()
            .all(|it| it.after.ev_delta.unwrap_or(0.0) > 0.2)
    );

    let (_, rep) = commit_edit_plan(&mut state, &mut clock, 11_000, &plan, None).unwrap();
    assert_eq!(rep.updated, 2);

    // Fit 6-stage StyleProfile + residual LUT from aligned pair and apply to frame.
    let (style, residual_lut) = fit_style_from_file_pairs(
        &[(burst_1.clone(), styled)],
        "warm-film",
        &ResourceBudget::default(),
    )
    .unwrap();
    let mut f = decode_path_to_linear(&burst_2, &ResourceBudget::default(), false).unwrap();
    apply_mudroom_edit_to_frame(
        &mut f,
        &EditDelta::default(),
        None,
        Some((&style, Some(&residual_lut))),
        &ResourceBudget::default(),
    )
    .unwrap();
    assert_eq!(f.width, 48);

    // Verify cluster_targets splits on camera change or time gap > 120s.
    let targets =
        mudroom_catalog::select_edit_targets(&state, &EditSelector::All, "master", None).unwrap();
    let (labels, summaries) = cluster_targets(&targets, 120);
    assert_eq!(labels, vec!["cl_01", "cl_01"]);
    assert_eq!(summaries.len(), 1);
}

#[test]
fn r1_regressions_same_ms_batches_compacted_undo_errors_and_jpeg_quality() {
    let tmp = TempDir::new().unwrap();
    let img_ok = tmp.path().join("ok.png");
    let img_bad = tmp.path().join("corrupt.png");
    write_test_png(&img_ok, 48, 48, [0.35, 0.55, 0.25]);
    std::fs::write(&img_bad, b"not-a-valid-png").unwrap();

    let actor = ActorId::parse("edit-r1").unwrap();
    let mut clock = HlcClock::new(actor, 60_000);
    let mut state = CatalogState::new("edit-r1").unwrap();

    let id_ok = AssetId(blake3::hash(b"ok-asset"));
    let id_bad = AssetId(blake3::hash(b"bad-asset"));
    state
        .apply_events(&seed_asset_events(
            &mut clock,
            60_000,
            id_ok,
            tmp.path(),
            "ok.png",
            (None, None),
        ))
        .unwrap();
    state
        .apply_events(&seed_asset_events(
            &mut clock,
            60_001,
            id_bad,
            tmp.path(),
            "corrupt.png",
            (None, None),
        ))
        .unwrap();

    let opts = BatchExecOptions {
        search_roots: vec![tmp.path().to_path_buf()],
        ..Default::default()
    };

    // 1. Two batches in the SAME millisecond get distinct BatchIds.
    let plan1 = plan_edit_patch(
        &state,
        &EditSelector::Assets(vec![id_ok]),
        "master",
        None,
        &EditPatch {
            ev: Some(ScalarOp::Set(0.5)),
            ..Default::default()
        },
        "mud edit apply",
        &opts,
    )
    .unwrap();
    let (_, rep1) = commit_edit_plan(&mut state, &mut clock, 61_000, &plan1, None).unwrap();

    let plan2 = plan_edit_patch(
        &state,
        &EditSelector::Assets(vec![id_ok]),
        "master",
        None,
        &EditPatch {
            ev: Some(ScalarOp::Set(1.2)),
            ..Default::default()
        },
        "mud edit apply",
        &opts,
    )
    .unwrap();
    let (_, rep2) = commit_edit_plan(&mut state, &mut clock, 61_000, &plan2, None).unwrap();
    assert_ne!(rep1.batch_id, rep2.batch_id);
    assert!(state.get_batch(&rep1.batch_id).is_some());
    assert!(state.get_batch(&rep2.batch_id).is_some());

    // 2. Compacted-log undo_batch(&state, &[], ...) still detects post-batch conflict on batch #1.
    let err = undo_batch(
        &mut state,
        &[],
        &mut clock,
        61_005,
        &rep1.batch_id,
        ConflictPolicy::Abort,
    )
    .unwrap_err();
    assert!(err.to_string().contains("conflicted"));

    // Undo batch #2 cleanly even with compacted (empty) events_log.
    let (_, undo2) = undo_batch(
        &mut state,
        &[],
        &mut clock,
        61_010,
        &rep2.batch_id,
        ConflictPolicy::Abort,
    )
    .unwrap();
    assert_eq!(undo2.restored_variants, 1);
    assert_eq!(
        state
            .get_asset(id_ok)
            .unwrap()
            .variants
            .get(&VariantId::master())
            .unwrap()
            .edit_delta
            .ev_delta,
        Some(0.5)
    );

    // 3. plan_edit_patch surfaces corrupt image decode errors rather than "missing edit plan slot".
    let bad_err = plan_edit_patch(
        &state,
        &EditSelector::Assets(vec![id_bad]),
        "master",
        None,
        &EditPatch {
            auto_ops: vec![AutoOp::AutoLevel {
                target_clip_pct: Some(0.01),
            }],
            ..Default::default()
        },
        "mud edit auto-level",
        &opts,
    )
    .unwrap_err();
    assert!(!bad_err.to_string().contains("missing edit plan slot"));

    // 4. JPEG quality is honored even when embed_xmp is present.
    let mut grad = Vec::with_capacity(64 * 64);
    for y in 0..64u32 {
        for x in 0..64u32 {
            let fx = (x as f32 / 63.0) * 0.8 + ((x * 7 + y * 13) % 11) as f32 * 0.02;
            let fy = y as f32 / 63.0;
            grad.push([fx.clamp(0.0, 1.0), fy, 0.4, 1.0]);
        }
    }
    let frame = mudroom_catalog::DecodedLinearFrame::new(64, 64, grad).unwrap();
    let sample_xmp = b"<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"/></x:xmpmeta>";
    let q20 = encode_linear_frame(
        &frame,
        ExportImageFormat::Jpeg { quality: 20 },
        MetadataPolicy::KeepAll,
        Some(sample_xmp),
        &ResourceBudget::default(),
    )
    .unwrap();
    let q98 = encode_linear_frame(
        &frame,
        ExportImageFormat::Jpeg { quality: 98 },
        MetadataPolicy::KeepAll,
        Some(sample_xmp),
        &ResourceBudget::default(),
    )
    .unwrap();
    assert!(q98.len() > q20.len());
    assert!(q20.windows(sample_xmp.len()).any(|w| w == sample_xmp));
    assert!(q98.windows(sample_xmp.len()).any(|w| w == sample_xmp));
}
