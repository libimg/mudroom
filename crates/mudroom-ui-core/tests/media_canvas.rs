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
    PreviewOutputFormat, PreviewTier, ZoomMode, decode_preview_from_file, encode_preview_entry_as,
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

fn synthetic_utf16be_display_p3_icc() -> Vec<u8> {
    let mut icc = vec![0u8; 180];
    icc[0..4].copy_from_slice(&(180u32).to_be_bytes());
    icc[36..40].copy_from_slice(b"acsp");
    let utf16: Vec<u8> = "Display P3"
        .encode_utf16()
        .flat_map(|u| u.to_be_bytes())
        .collect();
    icc[128..128 + utf16.len()].copy_from_slice(&utf16);
    icc
}

fn build_jpeg_with_exif_app1(
    base_jpg: &[u8],
    ifd1_thumb: Option<&[u8]>,
    orientation: Option<u16>,
) -> Vec<u8> {
    assert!(base_jpg.starts_with(&[0xFF, 0xD8]));
    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"II");
    tiff.extend_from_slice(&42u16.to_le_bytes());
    tiff.extend_from_slice(&8u32.to_le_bytes());

    // IFD0: 1 entry (Orientation 0x0112) if requested, else 1 dummy Software tag
    let ifd0_count = 1u16;
    tiff.extend_from_slice(&ifd0_count.to_le_bytes());
    if let Some(ori) = orientation {
        tiff.extend_from_slice(&0x0112u16.to_le_bytes());
        tiff.extend_from_slice(&3u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&(ori as u32).to_le_bytes());
    } else {
        tiff.extend_from_slice(&0x010Fu16.to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes());
        tiff.extend_from_slice(&4u32.to_le_bytes());
        tiff.extend_from_slice(b"MUD\0");
    }
    let next_ifd_off_pos = tiff.len();
    tiff.extend_from_slice(&0u32.to_le_bytes());

    if let Some(thumb) = ifd1_thumb {
        let ifd1_off = tiff.len() as u32;
        tiff[next_ifd_off_pos..next_ifd_off_pos + 4].copy_from_slice(&ifd1_off.to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes());
        let data_off = (ifd1_off as usize) + 2 + 2 * 12 + 4;
        // 0x0201 JpegInterchangeFormat
        tiff.extend_from_slice(&0x0201u16.to_le_bytes());
        tiff.extend_from_slice(&4u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&(data_off as u32).to_le_bytes());
        // 0x0202 JpegInterchangeFormatLength
        tiff.extend_from_slice(&0x0202u16.to_le_bytes());
        tiff.extend_from_slice(&4u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&(thumb.len() as u32).to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());
        tiff.extend_from_slice(thumb);
    }

    let mut app1 = Vec::new();
    app1.extend_from_slice(b"Exif\0\0");
    app1.extend_from_slice(&tiff);
    let len = (app1.len() + 2) as u16;

    let mut out = Vec::with_capacity(base_jpg.len() + app1.len() + 4);
    out.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE1]);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&app1);
    out.extend_from_slice(&base_jpg[2..]);
    out
}

#[test]
fn r1_regressions_stream_epochs_cache_invalidation_icc_scaling_and_embedded_jpegs() {
    // 1. P1.7 UTF-16BE Display-P3 ICC v4 detection
    let utf16_icc = synthetic_utf16be_display_p3_icc();
    assert!(icc_looks_like_display_p3(&utf16_icc));

    // 2. P2.8 handle_key ignores ctrl/cmd shortcuts and KeyU sets "none"
    let mut grid = ContactSheetGridState::default();
    let hits = vec!["01".repeat(32)];
    grid.sync_items(&hits);
    grid.select_click(0, &hits, false, false);
    assert_eq!(
        grid.handle_key(
            GridKeyEvent {
                kind: GridKeyKind::KeyC,
                shift: false,
                ctrl_cmd: true,
            },
            1,
            &hits,
        ),
        GridCommand::None
    );
    assert_eq!(
        grid.handle_key(
            GridKeyEvent {
                kind: GridKeyKind::KeyU,
                shift: false,
                ctrl_cmd: false,
            },
            1,
            &hits,
        ),
        GridCommand::SetFlag {
            asset_ids: vec![hits[0].clone()],
            flag: "none",
        }
    );

    // 3. P2.7 & P3.4 MediaPreviewCache byte-only eviction, ICC accounting, oversize overwrite
    let mut cache = MediaPreviewCache::new(10, 120);
    let make_icc_entry = |sz: usize, icc_sz: usize, tag: &str| CachedPreviewEntry {
        encoded_bytes: vec![1u8; sz],
        content_type: "image/jpeg",
        etag: format!("W/\"{tag}\""),
        width: 10,
        height: 10,
        from_surrogate: false,
        source_label: None,
        color_space: "sRGB".to_owned(),
        icc_profile: (icc_sz > 0).then(|| vec![2u8; icc_sz]),
    };
    cache.insert(
        "k1".to_owned(),
        PreviewTier::EmbeddedThumb,
        make_icc_entry(30, 20, "1"),
    );
    cache.insert(
        "k2".to_owned(),
        PreviewTier::EmbeddedThumb,
        make_icc_entry(30, 20, "2"),
    );
    assert_eq!(cache.current_bytes(), 100);
    cache.insert(
        "k3".to_owned(),
        PreviewTier::EmbeddedThumb,
        make_icc_entry(30, 0, "3"),
    );
    assert!(cache.get("k1", PreviewTier::EmbeddedThumb).is_none());
    assert_eq!(cache.current_bytes(), 80);
    // Oversize overwrite of "k2" must evict the stale "k2" entry rather than leaving it cached.
    cache.insert(
        "k2".to_owned(),
        PreviewTier::EmbeddedThumb,
        make_icc_entry(200, 0, "2big"),
    );
    assert!(cache.get("k2", PreviewTier::EmbeddedThumb).is_none());

    // 4. P1.8 nested EXIF IFD1 EOI inside embedded JPEG of RAW container (Fuji RAF / CR3)
    let inner_thumb = make_test_jpeg(32, 24, None);
    let outer_base = make_test_jpeg(640, 480, None);
    let outer_with_nested = build_jpeg_with_exif_app1(&outer_base, Some(&inner_thumb), None);
    let mut raf = vec![0u8; 160];
    raf[..16].copy_from_slice(b"FUJIFILMCCD-RAW ");
    let jpg_off = raf.len() as u32;
    let jpg_len = outer_with_nested.len() as u32;
    raf[84..88].copy_from_slice(&jpg_off.to_be_bytes());
    raf[88..92].copy_from_slice(&jpg_len.to_be_bytes());
    raf.extend_from_slice(&outer_with_nested);
    let extracted = extract_embedded_jpeg_from_bytes(&raf, true).unwrap();
    assert_eq!(extracted.len(), outer_with_nested.len());
    let (_, dec_ext) = decode_auto(extracted, &ResourceBudget::default()).unwrap();
    assert_eq!((dec_ext.spec.width, dec_ext.spec.height), (640, 480));

    // Also verify fallback scanner (ISOBMFF/CR3 header) skips nested APP1 EOI
    let mut cr3_like = b"\x00\x00\x00\x18ftypcrx ".to_vec();
    cr3_like.extend_from_slice(&outer_with_nested);
    cr3_like.extend_from_slice(b"TRAILER_BYTES");
    let scanned = extract_embedded_jpeg_from_bytes(&cr3_like, true).unwrap();
    assert_eq!(scanned.len(), outer_with_nested.len());

    // 5. P2.5 Orientation=6 rotated JPEG transcodes with oriented dimensions (40x80 from 80x40)
    let base_rot = make_test_jpeg(80, 40, Some(utf16_icc.as_slice()));
    let rot_jpg = build_jpeg_with_exif_app1(&base_rot, None, Some(6));
    let rot_entry = CachedPreviewEntry {
        encoded_bytes: rot_jpg.clone(),
        content_type: "image/jpeg",
        etag: "W/\"rot\"".to_owned(),
        width: 40,
        height: 80,
        from_surrogate: false,
        source_label: None,
        color_space: "Display P3".to_owned(),
        icc_profile: Some(utf16_icc.clone()),
    };
    let (png_bytes, _) = encode_preview_entry_as(&rot_entry, PreviewOutputFormat::Png).unwrap();
    let (_, dec_png) = decode_auto(&png_bytes, &ResourceBudget::default()).unwrap();
    assert_eq!((dec_png.spec.width, dec_png.spec.height), (40, 80));

    // 6. P1.1, P1.3, P1.4, P1.5, P1.6, P1.7 end-to-end against LocalBackend CatalogEngineHandle
    let tmp = TempDir::new().unwrap();
    let media_dir = tmp.path().join("media");
    fs::create_dir_all(&media_dir).unwrap();

    // (a) 1280x853 plain JPEG with >32 KiB EXIF IFD1 thumbnail
    let mut padded_thumb = make_test_jpeg(160, 120, None);
    padded_thumb.splice(2..2, [0xFF, 0xFE, 0x80, 0x04]); // COM marker ~32772 bytes
    padded_thumb.splice(6..6, vec![0x41u8; 32768]);
    let main_1280 = make_test_jpeg(1280, 853, Some(utf16_icc.as_slice()));
    let jpg_with_big_ifd1 = build_jpeg_with_exif_app1(&main_1280, Some(&padded_thumb), None);
    fs::write(media_dir.join("big_ifd1.jpg"), &jpg_with_big_ifd1).unwrap();

    // (b) > 4 MiB plain JPEG with NO IFD1 thumb (tests P1.5 Tier-0 re-read above TIER0_PREFIX_BYTES)
    let mut over_4mib = make_test_jpeg(640, 480, None);
    let pad_len = 4 * 1024 * 1024 + 8192;
    let mut app_pad = Vec::with_capacity(pad_len);
    // Split into valid 64 KiB COM markers so preflight/decode stay 100% valid JPEG
    let mut remaining = pad_len;
    while remaining > 0 {
        let chunk = remaining.min(60_000);
        app_pad.extend_from_slice(&[0xFF, 0xFE]);
        app_pad.extend_from_slice(&((chunk + 2) as u16).to_be_bytes());
        app_pad.resize(app_pad.len() + chunk, 0x20);
        remaining -= chunk;
    }
    over_4mib.splice(2..2, app_pad);
    assert!(over_4mib.len() > 4 * 1024 * 1024);
    fs::write(media_dir.join("over4mib.jpg"), &over_4mib).unwrap();

    let actor = ActorId::parse("test-actor").unwrap();
    let mut clock = HlcClock::new(actor.clone(), 1_700_000_000_000);
    let mut state_a = CatalogState::new("cat-a").unwrap();
    let id_main = AssetId::from_hex(&"41".repeat(32)).unwrap();
    let id_over = AssetId::from_hex(&"42".repeat(32)).unwrap();
    let uri = EndpointUri::parse(&format!("file://{}", media_dir.display())).unwrap();
    let events_a = vec![
        CatalogEvent::new(
            clock.tick(1_700_000_000_000),
            CatalogOp::UpsertAsset {
                asset_id: id_main,
                byte_len: Some(jpg_with_big_ifd1.len() as u64),
                format: Some("JPG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_010),
            CatalogOp::UpsertLocation {
                asset_id: id_main,
                binding: LocationBinding {
                    endpoint_uri: uri.clone(),
                    rel_path: RelPath::parse("big_ifd1.jpg").unwrap(),
                    role: LocationRole::Original,
                    present: true,
                    byte_len: Some(jpg_with_big_ifd1.len() as u64),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_020),
            CatalogOp::UpsertAsset {
                asset_id: id_over,
                byte_len: Some(over_4mib.len() as u64),
                format: Some("JPG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_030),
            CatalogOp::UpsertLocation {
                asset_id: id_over,
                binding: LocationBinding {
                    endpoint_uri: uri.clone(),
                    rel_path: RelPath::parse("over4mib.jpg").unwrap(),
                    role: LocationRole::Original,
                    present: true,
                    byte_len: Some(over_4mib.len() as u64),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
    ];
    state_a.apply_events(&events_a).unwrap();
    let cat_a = tmp.path().join("cat_a");
    CatalogCheckout::init(
        &cat_a,
        CheckoutInitOptions {
            cache_db_path: None,
            catalog_id: state_a.catalog_id.clone(),
            actor_id: actor.clone(),
            mode: CheckoutMode::Offline,
            hub_uri: None,
            pg_password_env: None,
            seeded_from_hub: false,
            force: false,
        },
        &state_a,
        &events_a,
    )
    .unwrap();

    // Catalog B only contains `id_over` (not `id_main`)
    let mut state_b = CatalogState::new("cat-b").unwrap();
    let events_b = vec![events_a[2].clone(), events_a[3].clone()];
    state_b.apply_events(&events_b).unwrap();
    let cat_b = tmp.path().join("cat_b");
    CatalogCheckout::init(
        &cat_b,
        CheckoutInitOptions {
            cache_db_path: None,
            catalog_id: state_b.catalog_id.clone(),
            actor_id: actor,
            mode: CheckoutMode::Offline,
            hub_uri: None,
            pg_password_env: None,
            seeded_from_hub: false,
            force: false,
        },
        &state_b,
        &events_b,
    )
    .unwrap();

    let backend = LocalBackend::new();
    let handle = backend.catalog_handle();
    handle
        .open(&CatalogOpenRequest {
            catalog_path: cat_a.display().to_string(),
            catalog_id: None,
            hub_uri: None,
            pg_password_env: None,
            ignore_locks: false,
            rebuild_cache: false,
        })
        .unwrap();

    let main_hex = id_main.to_hex();
    let over_hex = id_over.to_hex();

    // P1.4 & P1.6: 1280x853 plain JPEG with >32 KiB IFD1 thumb MUST return 1280x853 at ScreenPreview1280
    let MediaEncodedOutcome::Hit(preview_hit) = handle
        .render_encoded_preview_for_stream(
            &main_hex,
            PreviewTier::ScreenPreview1280,
            5,
            Some("tab-a"),
        )
        .unwrap()
    else {
        panic!("expected hit for main_1280");
    };
    assert_eq!((preview_hit.width, preview_hit.height), (1280, 853));
    assert_eq!(preview_hit.color_space, "Display P3");

    // P1.7: asset_detail detects UTF-16BE Display P3
    let detail_main = handle.asset_detail(&main_hex).unwrap();
    assert_eq!(detail_main.exif.color_space.as_deref(), Some("Display P3"));
    assert_eq!(detail_main.exif.dimensions, Some((1280, 853)));

    // P1.5: Tier-0 EmbeddedThumb on >4 MiB JPEG succeeds without truncation error
    let MediaEncodedOutcome::Hit(over_hit) = handle
        .render_encoded_preview_for_stream(&over_hex, PreviewTier::EmbeddedThumb, 6, Some("tab-a"))
        .unwrap()
    else {
        panic!("expected hit for >4 MiB JPEG at Tier 0");
    };
    assert!(over_hit.width >= 320);

    // P1.1: stream_id isolation (epoch 1 on tab-a is superseded, epoch 1 on tab-b succeeds) & invalid asset_id with u64::MAX must NOT poison stream
    assert!(matches!(
        handle
            .render_encoded_preview_for_stream(
                &over_hex,
                PreviewTier::EmbeddedThumb,
                1,
                Some("tab-a"),
            )
            .unwrap(),
        MediaEncodedOutcome::Superseded
    ));
    assert!(
        handle
            .render_encoded_preview_for_stream(
                "not-a-valid-id",
                PreviewTier::ScreenPreview1280,
                u64::MAX,
                Some("tab-b"),
            )
            .is_err()
    );
    let MediaEncodedOutcome::Hit(_) = handle
        .render_encoded_preview_for_stream(
            &main_hex,
            PreviewTier::ScreenPreview1280,
            1,
            Some("tab-b"),
        )
        .unwrap()
    else {
        panic!("stream tab-b at epoch 1 must not be superseded by tab-a epoch 5 or bad asset");
    };

    // P1.3: switching to catalog B invalidates preview_cache; id_main now returns not found
    handle
        .open(&CatalogOpenRequest {
            catalog_path: cat_b.display().to_string(),
            catalog_id: None,
            hub_uri: None,
            pg_password_env: None,
            ignore_locks: false,
            rebuild_cache: false,
        })
        .unwrap();
    assert!(
        handle
            .render_encoded_preview_for_stream(&main_hex, PreviewTier::ScreenPreview1280, 0, None)
            .is_err()
    );
}

#[test]
fn r2_regressions_26mp_jpeg_preflight_scale_and_dos_scan_bounds() {
    // 1. P2.5: Repeated FF D8 FF DA without FF D9 terminates immediately without O(n^2) scan
    let mut dos_buf = b"\x00\x00\x00\x18ftypcrx ".to_vec();
    for _ in 0..256 {
        dos_buf.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02, 0x11, 0x22]);
    }
    dos_buf.resize(512 * 1024, 0xAA);
    assert!(extract_embedded_jpeg_from_bytes(&dos_buf, true).is_none());

    // 2. P1.1: 26 MP (6240x4160 > 25 MP & > 32 MiB full-frame estimated_live) baseline JPEG
    // without an EXIF IFD1 thumb renders at EmbeddedThumb via IDCT Eighth scaling and reports exif.dimensions.
    let tmp = TempDir::new().unwrap();
    let media_dir = tmp.path().join("media");
    fs::create_dir_all(&media_dir).unwrap();

    let fmt = PixelFormat::new(ChannelLayout::Rgba, SampleType::U8, BitDepth::B8, false).unwrap();
    let spec = ImageSpec::new(6240, 4160, fmt).unwrap();
    let solid_rgba = vec![90u8; 6240 * 4160 * 4];
    let jpg_26mp = encode_jpeg_with_options(
        &spec,
        &solid_rgba,
        JpegEncodeOptions {
            quality: 50,
            ..JpegEncodeOptions::default()
        },
    )
    .unwrap();
    fs::write(media_dir.join("26mp.jpg"), &jpg_26mp).unwrap();

    let actor = ActorId::parse("r2-actor").unwrap();
    let mut clock = HlcClock::new(actor.clone(), 1_700_000_000_000);
    let mut state = CatalogState::new("r2-26mp").unwrap();
    let id_26mp = AssetId::from_hex(&"66".repeat(32)).unwrap();
    let uri = EndpointUri::parse(&format!("file://{}", media_dir.display())).unwrap();
    let events = vec![
        CatalogEvent::new(
            clock.tick(1_700_000_000_000),
            CatalogOp::UpsertAsset {
                asset_id: id_26mp,
                byte_len: Some(jpg_26mp.len() as u64),
                format: Some("JPG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_010),
            CatalogOp::UpsertLocation {
                asset_id: id_26mp,
                binding: LocationBinding {
                    endpoint_uri: uri,
                    rel_path: RelPath::parse("26mp.jpg").unwrap(),
                    role: LocationRole::Original,
                    present: true,
                    byte_len: Some(jpg_26mp.len() as u64),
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

    let hex_26mp = id_26mp.to_hex();
    let MediaEncodedOutcome::Hit(thumb_hit) = handle
        .render_encoded_preview_for_stream(&hex_26mp, PreviewTier::EmbeddedThumb, 1, Some("r2"))
        .unwrap()
    else {
        panic!("expected 26 MP EmbeddedThumb hit");
    };
    let max_edge = PreviewTier::EmbeddedThumb.max_edge().unwrap();
    assert!(thumb_hit.width <= max_edge);
    assert!(thumb_hit.height <= max_edge);

    let detail_26mp = handle.asset_detail(&hex_26mp).unwrap();
    assert_eq!(detail_26mp.exif.dimensions, Some((6240, 4160)));

    // 8. Lightroom `.lrprev` pyramid envelope (`AgHg` header + multi-level embedded JPEGs)
    let small_lrprev_jpg = make_test_jpeg(32, 24, None);
    let large_lrprev_jpg = make_test_jpeg(96, 64, None);
    let mut lrprev = b"AgHg\x00\x01\x00\x00meta".to_vec();
    lrprev.extend_from_slice(&small_lrprev_jpg);
    lrprev.extend_from_slice(b"\x00\x00next");
    lrprev.extend_from_slice(&large_lrprev_jpg);
    let lrprev_path = media_dir.join("test_preview.lrprev");
    fs::write(&lrprev_path, &lrprev).unwrap();

    let thumb_lrprev = decode_preview_from_file(
        &lrprev_path,
        "lrprev-1",
        PreviewTier::EmbeddedThumb,
        1,
        true,
        Some("PreviewCache".to_owned()),
    )
    .unwrap();
    assert_eq!((thumb_lrprev.width, thumb_lrprev.height), (32, 24));
    let screen_lrprev = decode_preview_from_file(
        &lrprev_path,
        "lrprev-1",
        PreviewTier::ScreenPreview1280,
        2,
        true,
        Some("PreviewCache".to_owned()),
    )
    .unwrap();
    assert_eq!((screen_lrprev.width, screen_lrprev.height), (96, 64));
}
