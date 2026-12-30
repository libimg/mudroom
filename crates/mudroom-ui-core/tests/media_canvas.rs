use std::fs;
use std::sync::Arc;

use libimg_codec::{
    JpegEncodeOptions, decode_auto, embed_jpeg_icc, encode_jpeg_with_options, encode_png,
};
use libimg_core::{
    BitDepth, ChannelLayout, ColorInfo, ImageSpec, PixelFormat, Primaries, ResourceBudget,
    SampleType,
};
use mudroom_catalog::{
    ActorId, CatalogCheckout, CatalogEvent, CatalogOp, CatalogState, CheckoutInitOptions,
    CheckoutMode, HlcClock, LocationBinding, LocationRole,
};
use mudroom_core::{AssetId, EndpointUri, RelPath};
use mudroom_ui_core::{
    CachedPreviewEntry, CatalogOpenRequest, CompareMode, CompareSide, CompareViewState,
    ContactSheetGridState, CullMode, GridCommand, GridKeyEvent, GridKeyKind, LocalBackend,
    LoupeViewState, MediaEncodedOutcome, MediaPreviewCache, MediaPreviewStatus, NavDirection,
    PreviewOutputFormat, PreviewTier, ZoomMode, encode_preview_entry_as,
    extract_embedded_jpeg_from_bytes, icc_looks_like_display_p3,
};
use tempfile::TempDir;

fn synthetic_display_p3_icc() -> Vec<u8> {
    let mut icc = vec![0u8; 160];
    icc[0..4].copy_from_slice(&(160u32).to_be_bytes());
    icc[36..40].copy_from_slice(b"acsp");
    let tag = b"Display P3";
    icc[128..128 + tag.len()].copy_from_slice(tag);
    icc
}

fn make_rgba_bytes(w: u32, h: u32, r: u8, g: u8, b: u8) -> Vec<u8> {
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for i in 0..(w * h) {
        rgba.push(r.wrapping_add((i % 17) as u8));
        rgba.push(g);
        rgba.push(b);
        rgba.push(255);
    }
    rgba
}

fn make_test_png(w: u32, h: u32, icc: Option<Vec<u8>>) -> Vec<u8> {
    let fmt = PixelFormat::new(ChannelLayout::Rgba, SampleType::U8, BitDepth::B8, false).unwrap();
    let mut spec = ImageSpec::new(w, h, fmt).unwrap();
    if let Some(profile) = icc {
        spec.color = ColorInfo::srgb();
        spec.color.primaries = Primaries::DisplayP3;
        spec.color.icc_profile = Some(Arc::from(profile));
    }
    encode_png(&spec, &make_rgba_bytes(w, h, 200, 90, 40)).unwrap()
}

fn make_test_jpeg(w: u32, h: u32, icc: Option<&[u8]>) -> Vec<u8> {
    let fmt = PixelFormat::new(ChannelLayout::Rgba, SampleType::U8, BitDepth::B8, false).unwrap();
    let spec = ImageSpec::new(w, h, fmt).unwrap();
    let jpg = encode_jpeg_with_options(
        &spec,
        &make_rgba_bytes(w, h, 60, 140, 210),
        JpegEncodeOptions {
            quality: 88,
            ..JpegEncodeOptions::default()
        },
    )
    .unwrap();
    match icc {
        Some(p) => embed_jpeg_icc(&jpg, p, &ResourceBudget::default()).unwrap(),
        None => jpg,
    }
}

#[test]
fn contact_sheet_grid_range_multi_select_and_photo_mechanic_nav() {
    let items: Vec<String> = (0..10).map(|i| format!("{i:064x}")).collect();
    let mut grid = ContactSheetGridState {
        cull_mode: CullMode::AutoAdvance,
        ..Default::default()
    };
    grid.sync_items(&items);
    assert_eq!(grid.active_idx, None);

    // Shift+Click range selection 1..=4
    grid.select_click(1, &items, false, false);
    grid.select_click(4, &items, true, false);
    assert_eq!(grid.selected_ids.len(), 4);
    assert!(grid.selected_ids.contains(&items[1]));
    assert!(grid.selected_ids.contains(&items[4]));

    // Ctrl/Cmd+Click toggles item 2 off and item 7 on
    grid.select_click(2, &items, false, true);
    assert!(!grid.selected_ids.contains(&items[2]));
    grid.select_click(7, &items, false, true);
    assert!(grid.selected_ids.contains(&items[7]));

    // Single click resets selection & moves active_idx
    grid.select_click(3, &items, false, false);
    assert_eq!(grid.selected_ids.len(), 1);
    assert_eq!(grid.active_idx, Some(3));

    // Arrow navigation across a 4-column grid
    let cmd = grid.handle_key(
        GridKeyEvent {
            kind: GridKeyKind::Nav(NavDirection::Down),
            shift: false,
            ctrl_cmd: false,
        },
        4,
        &items,
    );
    assert_eq!(cmd, GridCommand::SelectionChanged);
    assert_eq!(grid.active_idx, Some(7));

    // Photo-Mechanic AutoAdvance on rating 5 (`5` key)
    let cmd = grid.handle_key(
        GridKeyEvent {
            kind: GridKeyKind::Digit(5),
            shift: false,
            ctrl_cmd: false,
        },
        4,
        &items,
    );
    assert_eq!(
        cmd,
        GridCommand::SetRating {
            asset_ids: vec![items[7].clone()],
            rating: 5,
        }
    );
    assert_eq!(grid.active_idx, Some(8));

    // AutoAdvance on Pick (`P`), Unflag (`U`), Reject (`X`), and color labels (`6..=9`, `0` clears)
    let cmd = grid.handle_key(
        GridKeyEvent {
            kind: GridKeyKind::KeyP,
            shift: false,
            ctrl_cmd: false,
        },
        4,
        &items,
    );
    assert_eq!(
        cmd,
        GridCommand::SetFlag {
            asset_ids: vec![items[8].clone()],
            flag: "pick",
        }
    );
    assert_eq!(grid.active_idx, Some(9));

    // Color label `6` -> "red" on item 9 (already at end so stays 9)
    let cmd = grid.handle_key(
        GridKeyEvent {
            kind: GridKeyKind::Digit(6),
            shift: false,
            ctrl_cmd: false,
        },
        4,
        &items,
    );
    assert_eq!(
        cmd,
        GridCommand::SetColorLabel {
            asset_ids: vec![items[9].clone()],
            color_label: Some("red"),
        }
    );

    // Space toggles Loupe
    let cmd = grid.handle_key(
        GridKeyEvent {
            kind: GridKeyKind::Space,
            shift: false,
            ctrl_cmd: false,
        },
        4,
        &items,
    );
    assert_eq!(
        cmd,
        GridCommand::ToggleLoupe {
            asset_id: items[9].clone(),
        }
    );
    assert!(grid.loupe_open);

    // Escape closes Loupe back to grid
    grid.handle_key(
        GridKeyEvent {
            kind: GridKeyKind::Escape,
            shift: false,
            ctrl_cmd: false,
        },
        4,
        &items,
    );
    assert!(!grid.loupe_open);

    // Ctrl/Cmd+A selects all, then `C` opens Compare with first two items
    grid.handle_key(
        GridKeyEvent {
            kind: GridKeyKind::KeyA,
            shift: false,
            ctrl_cmd: true,
        },
        4,
        &items,
    );
    assert_eq!(grid.selected_ids.len(), 10);
    let cmd = grid.handle_key(
        GridKeyEvent {
            kind: GridKeyKind::KeyC,
            shift: false,
            ctrl_cmd: false,
        },
        4,
        &items,
    );
    assert!(matches!(cmd, GridCommand::OpenCompare { .. }));
    assert!(grid.compare_open);
}

#[test]
fn loupe_and_compare_frame_epoch_invalidation_and_sync() {
    let mut loupe = LoupeViewState::default();
    let e0 = loupe.frame_epoch;
    let e1 = loupe.switch_asset(Some("asset-1".to_owned()));
    let e2 = loupe.switch_asset(Some("asset-2".to_owned()));
    assert!(e1 > e0 && e2 > e1);

    assert_eq!(loupe.desired_preview_tier(0), PreviewTier::EmbeddedThumb);
    assert_eq!(
        loupe.desired_preview_tier(120),
        PreviewTier::ScreenPreview1280
    );
    loupe.toggle_fit_one_to_one();
    assert_eq!(loupe.zoom_mode, ZoomMode::OneToOne);
    assert_eq!(loupe.desired_preview_tier(0), PreviewTier::HighRes2560);
    assert_eq!(loupe.desired_preview_tier(120), PreviewTier::FullDecode);
    loupe.set_pan_norm([1.5, -0.5]);
    assert_eq!(loupe.pan_norm, [1.0, 0.0]);

    let mut cmp = CompareViewState::default();
    cmp.set_left(Some("a".to_owned()));
    cmp.set_right(Some("b".to_owned()));
    cmp.active_side = CompareSide::Left;
    cmp.left_viewport.set_zoom_mode(ZoomMode::OneToOne);
    cmp.left_viewport.set_pan_norm([0.25, 0.75]);
    cmp.sync_from_active();
    assert_eq!(cmp.right_viewport.zoom_mode, ZoomMode::OneToOne);
    assert_eq!(cmp.right_viewport.pan_norm, [0.25, 0.75]);

    cmp.swap_sides();
    assert_eq!(cmp.left_asset_id.as_deref(), Some("b"));
    assert_eq!(cmp.right_asset_id.as_deref(), Some("a"));

    cmp.mode = CompareMode::SplitWipe(0.5);
    cmp.set_wipe_fraction(0.0);
    assert_eq!(cmp.mode, CompareMode::SplitWipe(0.05));
}

#[test]
fn media_preview_cache_bounded_lru_evicts_by_count_and_bytes() {
    let mut cache = MediaPreviewCache::new(2, 100);
    let make_entry = |sz: usize, tag: &str| CachedPreviewEntry {
        encoded_bytes: vec![1u8; sz],
        content_type: "image/jpeg",
        etag: format!("W/\"{tag}\""),
        width: 10,
        height: 10,
        from_surrogate: false,
        source_label: None,
        color_space: "sRGB".to_owned(),
        icc_profile: None,
    };

    cache.insert(
        "a".to_owned(),
        PreviewTier::EmbeddedThumb,
        make_entry(40, "a"),
    );
    cache.insert(
        "b".to_owned(),
        PreviewTier::EmbeddedThumb,
        make_entry(40, "b"),
    );
    assert_eq!(cache.len(), 2);
    assert_eq!(cache.current_bytes(), 80);

    // Touch "a" so "b" becomes LRU, then insert "c" (40 bytes) -> evicts "b"
    assert!(cache.get("a", PreviewTier::EmbeddedThumb).is_some());
    cache.insert(
        "c".to_owned(),
        PreviewTier::EmbeddedThumb,
        make_entry(40, "c"),
    );
    assert_eq!(cache.len(), 2);
    assert!(cache.get("b", PreviewTier::EmbeddedThumb).is_none());
    assert!(cache.get("a", PreviewTier::EmbeddedThumb).is_some());
    assert!(cache.get("c", PreviewTier::EmbeddedThumb).is_some());
}

#[test]
fn tier0_embedded_jpeg_extraction_isobmff_and_tiff() {
    let thumb_jpg = make_test_jpeg(64, 48, None);
    let mut isobmff = Vec::new();
    isobmff.extend_from_slice(&20u32.to_be_bytes());
    isobmff.extend_from_slice(b"ftypcrx ");
    isobmff.extend_from_slice(&[0u8; 12]);
    isobmff.extend_from_slice(b"uuidprvw");
    isobmff.extend_from_slice(&thumb_jpg);
    isobmff.extend_from_slice(b"mdat");

    let extracted = extract_embedded_jpeg_from_bytes(&isobmff, false).unwrap();
    assert_eq!(extracted, thumb_jpg.as_slice());

    // Synthetic TIFF IFD0 pointing to embedded JPEG via JPEGInterchangeFormat (0x0201) + Length (0x0202)
    let jpg_offset = 8u32 + 2 + 2 * 12 + 4;
    let jpg_len = thumb_jpg.len() as u32;
    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"II");
    tiff.extend_from_slice(&42u16.to_le_bytes());
    tiff.extend_from_slice(&8u32.to_le_bytes());
    tiff.extend_from_slice(&2u16.to_le_bytes());
    // Entry 0x0201 (SHORT=3 or LONG=4)
    tiff.extend_from_slice(&0x0201u16.to_le_bytes());
    tiff.extend_from_slice(&4u16.to_le_bytes());
    tiff.extend_from_slice(&1u32.to_le_bytes());
    tiff.extend_from_slice(&jpg_offset.to_le_bytes());
    // Entry 0x0202
    tiff.extend_from_slice(&0x0202u16.to_le_bytes());
    tiff.extend_from_slice(&4u16.to_le_bytes());
    tiff.extend_from_slice(&1u32.to_le_bytes());
    tiff.extend_from_slice(&jpg_len.to_le_bytes());
    tiff.extend_from_slice(&0u32.to_le_bytes());
    tiff.extend_from_slice(&thumb_jpg);

    let extracted_tiff = extract_embedded_jpeg_from_bytes(&tiff, false).unwrap();
    assert_eq!(extracted_tiff, thumb_jpg.as_slice());
}

#[test]
fn local_catalog_media_pipeline_preserves_display_p3_handles_surrogates_and_epoch_cancel() {
    let tmp = TempDir::new().unwrap();
    let media_dir = tmp.path().join("media");
    let proxy_dir = tmp.path().join("proxies");
    let offline_dir = tmp.path().join("offline_drive");
    fs::create_dir_all(&media_dir).unwrap();
    fs::create_dir_all(&proxy_dir).unwrap();

    let p3_icc = synthetic_display_p3_icc();
    let p3_png = make_test_png(320, 240, Some(p3_icc.clone()));
    let proxy_jpg = make_test_jpeg(160, 120, None);
    let p3_path = media_dir.join("p3_sample.png");
    let proxy_path = proxy_dir.join("surrogate_proxy.jpg");
    fs::write(&p3_path, &p3_png).unwrap();
    fs::write(&proxy_path, &proxy_jpg).unwrap();

    let id_p3 = AssetId::from_hex(&"11".repeat(32)).unwrap();
    let id_surr = AssetId::from_hex(&"22".repeat(32)).unwrap();
    let id_off = AssetId::from_hex(&"33".repeat(32)).unwrap();

    let actor = ActorId::parse("media-test-actor").unwrap();
    let mut clock = HlcClock::new(actor.clone(), 1_700_000_000_000);
    let mut state = CatalogState::new("media-test").unwrap();

    let media_uri = EndpointUri::parse(&format!("file://{}", media_dir.display())).unwrap();
    let proxy_uri = EndpointUri::parse(&format!("file://{}", proxy_dir.display())).unwrap();
    let offline_uri = EndpointUri::parse(&format!("file://{}", offline_dir.display())).unwrap();

    let events = vec![
        CatalogEvent::new(
            clock.tick(1_700_000_000_010),
            CatalogOp::UpsertAsset {
                asset_id: id_p3,
                byte_len: Some(p3_png.len() as u64),
                format: Some("PNG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_020),
            CatalogOp::UpsertLocation {
                asset_id: id_p3,
                binding: LocationBinding {
                    endpoint_uri: media_uri,
                    rel_path: RelPath::parse("p3_sample.png").unwrap(),
                    role: LocationRole::Original,
                    present: true,
                    byte_len: Some(p3_png.len() as u64),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_030),
            CatalogOp::UpsertAsset {
                asset_id: id_surr,
                byte_len: Some(9_000_000),
                format: Some("CR3".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_040),
            CatalogOp::UpsertLocation {
                asset_id: id_surr,
                binding: LocationBinding {
                    endpoint_uri: offline_uri.clone(),
                    rel_path: RelPath::parse("missing_raw.cr3").unwrap(),
                    role: LocationRole::Original,
                    present: false,
                    byte_len: Some(9_000_000),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_050),
            CatalogOp::UpsertLocation {
                asset_id: id_surr,
                binding: LocationBinding {
                    endpoint_uri: proxy_uri,
                    rel_path: RelPath::parse("surrogate_proxy.jpg").unwrap(),
                    role: LocationRole::SmartPreview,
                    present: true,
                    byte_len: Some(proxy_jpg.len() as u64),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_060),
            CatalogOp::UpsertAsset {
                asset_id: id_off,
                byte_len: Some(5_000_000),
                format: Some("NEF".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_070),
            CatalogOp::UpsertLocation {
                asset_id: id_off,
                binding: LocationBinding {
                    endpoint_uri: offline_uri,
                    rel_path: RelPath::parse("unreachable.nef").unwrap(),
                    role: LocationRole::Original,
                    present: false,
                    byte_len: Some(5_000_000),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
    ];
    state.apply_events(&events).unwrap();

    let cat_dir = tmp.path().join("checkout");
    CatalogCheckout::init(
        &cat_dir,
        CheckoutInitOptions {
            cache_db_path: None,
            catalog_id: state.catalog_id.clone(),
            actor_id: actor,
            mode: CheckoutMode::Offline,
            hub_uri: None,
            pg_password_env: None,
            seeded_from_hub: false,
            force: false,
        },
        &state,
        &events,
    )
    .unwrap();

    let backend = LocalBackend::new();
    let handle = backend.catalog_handle();
    handle
        .open(&CatalogOpenRequest {
            catalog_path: cat_dir.display().to_string(),
            catalog_id: None,
            hub_uri: None,
            pg_password_env: None,
            ignore_locks: false,
            rebuild_cache: false,
        })
        .unwrap();

    // 1. Display-P3 ICC preservation on encoded cache + JPEG/WebP/PNG transcoding + decoded MediaPreviewImage
    let p3_hex = id_p3.to_hex();
    let MediaEncodedOutcome::Hit(entry) = handle
        .render_encoded_preview(&p3_hex, PreviewTier::ScreenPreview1280, 1)
        .unwrap()
    else {
        panic!("expected hit for p3 asset");
    };
    assert_eq!(entry.color_space, "Display P3");
    assert!(
        entry
            .icc_profile
            .as_deref()
            .is_some_and(icc_looks_like_display_p3)
    );
    for fmt in [
        PreviewOutputFormat::Jpeg,
        PreviewOutputFormat::Webp,
        PreviewOutputFormat::Png,
    ] {
        let (bytes, ct) = encode_preview_entry_as(&entry, fmt).unwrap();
        assert_eq!(ct, fmt.content_type());
        let (_, redecoded) = decode_auto(&bytes, &ResourceBudget::default()).unwrap();
        assert!(
            redecoded
                .spec
                .color
                .icc_profile
                .as_deref()
                .is_some_and(icc_looks_like_display_p3),
            "expected Display-P3 ICC profile preserved in {ct}"
        );
    }

    let MediaPreviewStatus::Ready(img) = handle
        .render_media_preview_image(&p3_hex, PreviewTier::EmbeddedThumb, 1)
        .unwrap()
    else {
        panic!("expected Ready MediaPreviewImage");
    };
    assert_eq!(img.color_space.as_deref(), Some("Display P3"));
    assert!(img.histogram.sample_count > 0);

    // 2. Surrogate SmartPreview fallback
    let surr_hex = id_surr.to_hex();
    let MediaPreviewStatus::Ready(surr_img) = handle
        .render_media_preview_image(&surr_hex, PreviewTier::EmbeddedThumb, 2)
        .unwrap()
    else {
        panic!("expected surrogate Ready image");
    };
    assert!(surr_img.from_surrogate);
    assert_eq!(surr_img.source_label.as_deref(), Some("SmartPreview"));
    let detail = handle.asset_detail(&surr_hex).unwrap();
    assert!(!detail.has_online_original);
    assert!(detail.has_surrogate_preview);
    assert_eq!(detail.available_tiers.len(), 2);

    // 3. Offline placeholder without panic/error
    let off_hex = id_off.to_hex();
    let status = handle
        .render_media_preview_image(&off_hex, PreviewTier::EmbeddedThumb, 2)
        .unwrap();
    assert!(matches!(
        status,
        MediaPreviewStatus::OfflinePlaceholder { .. }
    ));

    // 4. Epoch cancellation
    handle.cancel_media_before_epoch(10);
    let sup = handle
        .render_media_preview_image(&p3_hex, PreviewTier::HighRes2560, 5)
        .unwrap();
    assert!(matches!(sup, MediaPreviewStatus::Superseded { .. }));
}
