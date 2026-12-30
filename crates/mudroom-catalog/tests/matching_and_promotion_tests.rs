use std::fs;

use libimg_codec::{encode_png, encode_tiff};
use libimg_core::{BitDepth, ChannelLayout, ImageSpec, PixelFormat, SampleType};
use mudroom_catalog::CatalogImporter;
use mudroom_catalog::{
    ActorId, CanonicalCatalogSnapshot, CatalogEvent, CatalogOp, CatalogState, CatalogStore,
    CollectionId, CollectionKind, CollectionRole, Flag, HlcClock, ImportOptions, ImportSource,
    IngestActionKind, IngestOptions, LightroomAdapter, LinkActionKind, LinkSuggestionStatus,
    LocationBinding, LocationRole, MatchOptions, MatchOutcome, Rating, RelinkOptions,
    SqliteCatalogStore, TagPath, VariantId, VariantRef, ingest_paths_into_state,
    match_fingerprint_against_state, probe_media_file, promote_asset_in_state,
    relink_catalog_paths, resolve_link_suggestion,
};
use mudroom_core::{AssetId, CaptureFingerprint, EndpointUri, RelPath};
use rusqlite::Connection;
use tempfile::TempDir;

fn actor(s: &str) -> ActorId {
    ActorId::parse(s).unwrap()
}

fn aid(label: &str) -> AssetId {
    AssetId(blake3::hash(label.as_bytes()))
}

fn make_gradient_rgb8(w: usize, h: usize, offset: u8, invert: bool) -> Vec<u8> {
    let mut buf = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        for x in 0..w {
            let mut v = (((x * 5) + (y * 3)) % 190) as u8;
            if invert {
                v = 255 - v;
            }
            let r = v.saturating_add(offset);
            let g = (v / 2).saturating_add(offset / 2);
            let b = ((200 - (v % 200)) / 3).saturating_add(offset / 3);
            buf.extend_from_slice(&[r, g, b]);
        }
    }
    buf
}

fn encode_test_png(w: u32, h: u32, rgb: &[u8]) -> Vec<u8> {
    let fmt = PixelFormat::new(ChannelLayout::Rgb, SampleType::U8, BitDepth::B8, false).unwrap();
    let spec = ImageSpec::new(w, h, fmt).unwrap();
    encode_png(&spec, rgb).unwrap()
}

fn encode_test_tiff(w: u32, h: u32, rgb: &[u8]) -> Vec<u8> {
    let fmt = PixelFormat::new(ChannelLayout::Rgb, SampleType::U8, BitDepth::B8, false).unwrap();
    let spec = ImageSpec::new(w, h, fmt).unwrap();
    encode_tiff(&spec, rgb).unwrap()
}

#[test]
fn promote_asset_crdt_commutativity_associativity_and_no_duplicates() {
    let surr_id = aid("surrogate-lr-1");
    let canon_id = aid("canonical-raw-1");
    let col_id = CollectionId::parse("selects").unwrap();

    let mut clk_a = HlcClock::new(actor("macbook"), 1_700_000_000_000);
    let mut clk_b = HlcClock::new(actor("nas-worker"), 1_700_000_000_000);

    let ev_create = CatalogEvent::new(
        clk_a.tick(1_700_000_000_100),
        CatalogOp::UpsertAsset {
            asset_id: surr_id,
            byte_len: None,
            format: Some("CR3".to_owned()),
            pair_key: None,
        },
    )
    .unwrap();
    let ev_surr = CatalogEvent::new(
        clk_a.tick(1_700_000_000_101),
        CatalogOp::SetAssetSurrogate {
            asset_id: surr_id,
            is_surrogate: true,
        },
    )
    .unwrap();
    let ev_col = CatalogEvent::new(
        clk_a.tick(1_700_000_000_102),
        CatalogOp::UpsertCollection {
            id: col_id.clone(),
            name: "Selects".to_owned(),
            parent_id: None,
            role: CollectionRole::Album,
            sort_order: 1,
            smart_query: None,
        },
    )
    .unwrap();
    let ev_col_item = CatalogEvent::new(
        clk_a.tick(1_700_000_000_103),
        CatalogOp::AddCollectionItem {
            collection_id: col_id.clone(),
            item: VariantRef {
                asset_id: surr_id,
                variant_id: VariantId::master(),
            },
            order_key: 1.0,
        },
    )
    .unwrap();
    let ev_promote = CatalogEvent::new(
        clk_a.tick(1_700_000_000_200),
        CatalogOp::PromoteAsset {
            from_id: surr_id,
            to_id: canon_id,
            reason: Some("matched raw on NAS".to_owned()),
        },
    )
    .unwrap();

    // Concurrent replica B rates and tags the surrogate ID *after* promotion timestamp!
    let ev_rate = CatalogEvent::new(
        clk_b.tick(1_700_000_000_300),
        CatalogOp::SetRating {
            asset_id: surr_id,
            rating: Rating::new(5).unwrap(),
        },
    )
    .unwrap();
    let ev_tag = CatalogEvent::new(
        clk_b.tick(1_700_000_000_301),
        CatalogOp::AddTag {
            asset_id: surr_id,
            tag: TagPath::parse("Trip|Kyoto").unwrap(),
        },
    )
    .unwrap();

    // Order 1: promote before B's edits.
    let mut s1 = CatalogState::new("shoot").unwrap();
    s1.apply_events(&[
        ev_create.clone(),
        ev_surr.clone(),
        ev_col.clone(),
        ev_col_item.clone(),
        ev_promote.clone(),
        ev_rate.clone(),
        ev_tag.clone(),
    ])
    .unwrap();

    // Order 2: B's edits before promote (via two separate replicas merged).
    let mut s2_a = CatalogState::new("shoot").unwrap();
    s2_a.apply_events(&[
        ev_create.clone(),
        ev_surr.clone(),
        ev_col.clone(),
        ev_col_item.clone(),
        ev_promote.clone(),
    ])
    .unwrap();
    let mut s2_b = CatalogState::new("shoot").unwrap();
    s2_b.apply_events(&[ev_create, ev_surr, ev_rate, ev_tag])
        .unwrap();

    let mut merged_ab = s2_a.merged(&s2_b);
    let merged_ba = s2_b.merged(&s2_a);
    assert_eq!(merged_ab.active_assets(), s1.active_assets());
    assert_eq!(merged_ba.active_assets(), s1.active_assets());
    assert_eq!(merged_ab.active_collections(), s1.active_collections());
    assert_eq!(merged_ba.active_collections(), s1.active_collections());

    // Idempotency
    merged_ab.merge(&s2_b);
    assert_eq!(merged_ab, merged_ba);

    // Zero duplicate assets; surrogate is retired; collection item moved to canon_id.
    let active = merged_ab.active_assets();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, canon_id);
    assert!(!active[0].is_surrogate);
    assert_eq!(active[0].metadata.rating, Rating::new(5).unwrap());
    assert!(
        active[0]
            .metadata
            .tags
            .contains(&TagPath::parse("Trip|Kyoto").unwrap())
    );
    assert_eq!(merged_ab.resolve_alias_id(surr_id), canon_id);
    assert_eq!(merged_ab.get_asset(surr_id).unwrap().id, canon_id);

    let col = merged_ab.get_collection(&col_id).unwrap();
    assert_eq!(
        col.kind,
        CollectionKind::Static {
            items: vec![VariantRef {
                asset_id: canon_id,
                variant_id: VariantId::master(),
            }]
        }
    );
}

#[test]
fn ingest_tier1_tier2_perceptual_and_tier3_confirm_reject_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let orig_dir = tmp.path().join("originals");
    let preview_dir = tmp.path().join("previews");
    let backup_dir = tmp.path().join("backup");
    fs::create_dir_all(&orig_dir).unwrap();
    fs::create_dir_all(&preview_dir).unwrap();
    fs::create_dir_all(&backup_dir).unwrap();

    // 1. Original PNG (64x48)
    let img_a_rgb = make_gradient_rgb8(64, 48, 0, false);
    let img_a_png = encode_test_png(64, 48, &img_a_rgb);
    let orig_path = orig_dir.join("DSC_0001.png");
    fs::write(&orig_path, &img_a_png).unwrap();

    // 2. Backup copy (identical bytes)
    let backup_path = backup_dir.join("DSC_0001_copy.png");
    fs::write(&backup_path, &img_a_png).unwrap();

    // 3. Visually identical TIFF preview (different container & blake3, slightly brightness-shifted)
    let preview_rgb = make_gradient_rgb8(64, 48, 12, false);
    let preview_tiff = encode_test_tiff(64, 48, &preview_rgb);
    let preview_path = preview_dir.join("DSC_0001_preview.tif");
    fs::write(&preview_path, &preview_tiff).unwrap();

    let mut state = CatalogState::new("ingest-test").unwrap();
    let act = actor("ingest-worker");

    // Ingest original
    let (_, rep1) = ingest_paths_into_state(
        &mut state,
        &act,
        std::slice::from_ref(&orig_path),
        &IngestOptions {
            role: LocationRole::Original,
            root_dir: Some(orig_dir.clone()),
            ..IngestOptions::default()
        },
    )
    .unwrap();
    assert_eq!(rep1.assets_created, 1);
    assert_eq!(state.active_assets().len(), 1);
    let canon_id = state.active_assets()[0].id;
    assert!(!state.active_assets()[0].is_surrogate);
    assert!(state.active_assets()[0].fingerprint.has_perceptual_hash());

    // Ingest backup copy -> Tier 1 exact blake3
    let (_, rep2) = ingest_paths_into_state(
        &mut state,
        &act,
        &[backup_path],
        &IngestOptions {
            role: LocationRole::BackupCopy,
            root_dir: Some(backup_dir),
            ..IngestOptions::default()
        },
    )
    .unwrap();
    assert_eq!(rep2.exact_matches, 1);
    assert_eq!(rep2.items[0].action, IngestActionKind::AttachedExact);
    assert_eq!(state.active_assets().len(), 1);
    assert_eq!(state.active_assets()[0].locations.len(), 2);

    // Ingest TIFF smart preview -> Tier 2 perceptual match -> attaches LocationRole::SmartPreview onto canon_id!
    let (_, rep3) = ingest_paths_into_state(
        &mut state,
        &act,
        &[preview_path],
        &IngestOptions {
            role: LocationRole::SmartPreview,
            root_dir: Some(preview_dir),
            ..IngestOptions::default()
        },
    )
    .unwrap();
    assert_eq!(rep3.auto_linked, 1);
    assert_eq!(rep3.items[0].action, IngestActionKind::AutoLinkedLocation);
    assert_eq!(rep3.items[0].target_asset_id, canon_id);
    assert_eq!(state.active_assets().len(), 1);
    let asset = state.get_asset(canon_id).unwrap();
    assert_eq!(asset.locations.len(), 3);
    assert!(
        asset
            .locations
            .iter()
            .any(|l| l.role == LocationRole::SmartPreview && l.present)
    );

    // Conflict guard: visually inverted image with same filename "DSC_0001.png" in another folder must NOT match!
    let other_dir = tmp.path().join("other_shoot");
    fs::create_dir_all(&other_dir).unwrap();
    let distinct_rgb = make_gradient_rgb8(64, 48, 0, true);
    let distinct_png = encode_test_png(64, 48, &distinct_rgb);
    let distinct_path = other_dir.join("DSC_0001.png");
    fs::write(&distinct_path, &distinct_png).unwrap();
    let probed_distinct = probe_media_file(&distinct_path, Some(&other_dir)).unwrap();
    let outcome_distinct = match_fingerprint_against_state(
        &state,
        probed_distinct.asset_id,
        &probed_distinct.fingerprint,
        MatchOptions::default(),
    );
    assert_eq!(outcome_distinct, MatchOutcome::NoMatch);
}

#[test]
fn tier3_suggestion_tie_confirm_and_reject_suppression() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("tie");
    fs::create_dir_all(&dir).unwrap();

    // Two existing identical-scene assets with different byte_len/IDs (e.g. slight crop/tone duplicate)
    let rgb1 = make_gradient_rgb8(64, 48, 0, false);
    let rgb2 = make_gradient_rgb8(64, 48, 5, false);
    let p1 = dir.join("shot_a.png");
    let p2 = dir.join("shot_b.png");
    fs::write(&p1, encode_test_png(64, 48, &rgb1)).unwrap();
    fs::write(&p2, encode_test_png(64, 48, &rgb2)).unwrap();

    let mut state = CatalogState::new("tie-test").unwrap();
    let act = actor("worker");
    let mut clk = HlcClock::new(act.clone(), 1_700_000_000_000);

    let pr1 = probe_media_file(&p1, Some(&dir)).unwrap();
    let pr2 = probe_media_file(&p2, Some(&dir)).unwrap();
    for (pr, rel_str) in [(&pr1, "shot_a.png"), (&pr2, "shot_b.png")] {
        state
            .apply_events(&[
                CatalogEvent::new(
                    clk.tick(1_700_000_000_010),
                    CatalogOp::UpsertAsset {
                        asset_id: pr.asset_id,
                        byte_len: Some(pr.byte_len),
                        format: pr.format.clone(),
                        pair_key: None,
                    },
                )
                .unwrap(),
                CatalogEvent::new(
                    clk.tick(1_700_000_000_011),
                    CatalogOp::SetCaptureFingerprint {
                        asset_id: pr.asset_id,
                        fingerprint: pr.fingerprint.clone(),
                    },
                )
                .unwrap(),
                CatalogEvent::new(
                    clk.tick(1_700_000_000_012),
                    CatalogOp::UpsertLocation {
                        asset_id: pr.asset_id,
                        binding: LocationBinding {
                            endpoint_uri: EndpointUri::parse("file:///archive").unwrap(),
                            rel_path: RelPath::parse(rel_str).unwrap(),
                            role: LocationRole::Original,
                            present: true,
                            byte_len: Some(pr.byte_len),
                            mtime_ns: None,
                            sidecar_path: None,
                            sidecar_blake3: None,
                        },
                    },
                )
                .unwrap(),
            ])
            .unwrap();
    }

    // Incoming file visually identical to both -> close tie -> Tier 3 Suggested!
    let rgb3 = make_gradient_rgb8(64, 48, 2, false);
    let p3 = dir.join("shot_copy.png");
    fs::write(&p3, encode_test_png(64, 48, &rgb3)).unwrap();

    let (_, rep) = ingest_paths_into_state(
        &mut state,
        &act,
        std::slice::from_ref(&p3),
        &IngestOptions {
            role: LocationRole::BackupCopy,
            root_dir: Some(dir.clone()),
            ..IngestOptions::default()
        },
    )
    .unwrap();
    assert_eq!(rep.suggestions_created, 2);
    assert_eq!(rep.items[0].action, IngestActionKind::SuggestedLink);
    let sids = &rep.items[0].suggestion_ids;
    assert_eq!(sids.len(), 2);

    // Reject first suggestion -> re-ingesting must NOT recreate it.
    resolve_link_suggestion(&mut state, &act, &sids[0], false).unwrap();
    assert_eq!(
        state.get_link_suggestion(&sids[0]).unwrap().status,
        LinkSuggestionStatus::Rejected
    );
    let (_, re_rep) = ingest_paths_into_state(
        &mut state,
        &act,
        std::slice::from_ref(&p3),
        &IngestOptions {
            role: LocationRole::BackupCopy,
            root_dir: Some(dir.clone()),
            create_new_on_ambiguous: false,
            ..IngestOptions::default()
        },
    )
    .unwrap();
    assert_eq!(re_rep.suggestions_created, 0);
    // Rejecting a rejected suggestion is idempotent; confirming a rejected suggestion must error.
    resolve_link_suggestion(&mut state, &act, &sids[0], false).unwrap();
    assert!(resolve_link_suggestion(&mut state, &act, &sids[0], true).is_err());

    // Confirm second suggestion -> merges duplicate standalone asset into target and attaches location!
    resolve_link_suggestion(&mut state, &act, &sids[1], true).unwrap();
    assert_eq!(
        state.get_link_suggestion(&sids[1]).unwrap().status,
        LinkSuggestionStatus::Confirmed
    );
    assert_eq!(state.active_assets().len(), 2);
}

#[test]
fn offline_lrcat_surrogate_relinks_and_promotes_preserving_metadata_and_sqlite_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let lrcat_path = tmp.path().join("field.lrcat");
    let media_root = tmp.path().join("restored_nas");
    fs::create_dir_all(media_root.join("2026")).unwrap();

    // Build minimal offline .lrcat SQLite DB where original file is missing from expected root.
    {
        let conn = Connection::open(&lrcat_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE AgLibraryRootFolder (id_local INTEGER PRIMARY KEY, absolutePath TEXT, relativePathFromCatalog TEXT, name TEXT);
             CREATE TABLE AgLibraryFolder (id_local INTEGER PRIMARY KEY, rootFolder INTEGER, pathFromRoot TEXT);
             CREATE TABLE AgLibraryFile (id_local INTEGER PRIMARY KEY, id_global TEXT, folder INTEGER, baseName TEXT, extension TEXT, idx_filename TEXT);
             CREATE TABLE Adobe_images (id_local INTEGER PRIMARY KEY, rootFile INTEGER, masterImage INTEGER, copyName TEXT, rating REAL, pick REAL, colorLabels TEXT, orientation TEXT, captureTime TEXT);
             CREATE TABLE AgHarvestedExifMetadata (id_local INTEGER PRIMARY KEY, image INTEGER, cameraModelRef INTEGER, lensRef INTEGER, gpsLatitude REAL, gpsLongitude REAL);
             CREATE TABLE AgInternedExifCameraModel (id_local INTEGER PRIMARY KEY, value TEXT);
             CREATE TABLE AgInternedExifLens (id_local INTEGER PRIMARY KEY, value TEXT);
             CREATE TABLE AgLibraryKeyword (id_local INTEGER PRIMARY KEY, parent INTEGER, name TEXT);
             CREATE TABLE AgLibraryKeywordImage (id_local INTEGER PRIMARY KEY, image INTEGER, tag INTEGER);
             CREATE TABLE AgLibraryCollection (id_local INTEGER PRIMARY KEY, name TEXT, parent INTEGER, creationId TEXT);
             CREATE TABLE AgLibraryCollectionImage (id_local INTEGER PRIMARY KEY, collection INTEGER, image INTEGER, positionInCollection REAL);
             INSERT INTO AgLibraryRootFolder VALUES (1, '/missing_drive/Photos', NULL, 'Photos');
             INSERT INTO AgLibraryFolder VALUES (10, 1, '2026/');
             INSERT INTO AgLibraryFile VALUES (100, 'lr-uuid-100', 10, 'IMG_0777', 'png', 'IMG_0777.png');
             INSERT INTO Adobe_images VALUES (200, 100, NULL, NULL, 5.0, 1.0, 'Blue', 'AB', '2026-07-14T10:30:00Z');
             INSERT INTO AgLibraryKeyword VALUES (1, NULL, 'Favorites');
             INSERT INTO AgLibraryKeywordImage VALUES (1, 200, 1);
             INSERT INTO AgLibraryCollection VALUES (300, 'BestOf', NULL, 'com.adobe.ag.library.collection');
             INSERT INTO AgLibraryCollectionImage VALUES (1, 300, 200, 1.0);",
        )
        .unwrap();
    }

    let import_out = LightroomAdapter
        .import(
            &ImportSource::Path(lrcat_path),
            &ImportOptions::new(actor("lr-imp"), "field"),
        )
        .unwrap();
    let mut state = import_out.state;
    assert_eq!(state.active_assets().len(), 1);
    let surr_asset = &state.active_assets()[0];
    let surr_id = surr_asset.id;
    assert!(surr_asset.is_surrogate);
    assert!(!surr_asset.locations[0].present);
    assert_eq!(surr_asset.metadata.rating, Rating::new(5).unwrap());
    assert_eq!(surr_asset.metadata.flag, Flag::Pick);

    // Materialize a real PNG file at the restored NAS location with matching filename + paired XMP captureTime.
    let real_png_path = media_root.join("2026/IMG_0777.png");
    let png_bytes = encode_test_png(32, 24, &make_gradient_rgb8(32, 24, 0, false));
    fs::write(&real_png_path, &png_bytes).unwrap();
    let real_id = AssetId(blake3::hash(&png_bytes));
    let xmp_sidecar = "<?xmp packet=\"\"?>
<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">
  <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">
    <rdf:Description rdf:about=\"\" xmlns:exif=\"http://ns.adobe.com/exif/1.0/\">
      <exif:DateTimeOriginal>2026-07-14T10:30:00Z</exif:DateTimeOriginal>
    </rdf:Description>
  </rdf:RDF>
</x:xmpmeta>";
    fs::write(media_root.join("2026/IMG_0777.png.xmp"), xmp_sidecar).unwrap();

    let act = actor("relinker");
    let (_, relink_rep) = relink_catalog_paths(
        &mut state,
        &act,
        &[media_root],
        &RelinkOptions {
            role: LocationRole::Original,
            replace_missing: true,
            ..RelinkOptions::default()
        },
    )
    .unwrap();
    assert_eq!(relink_rep.surrogates_promoted, 1);
    assert_eq!(relink_rep.relinked_locations, 1);
    assert_eq!(state.active_assets().len(), 1);
    let promoted = state.get_asset(real_id).unwrap();
    assert!(!promoted.is_surrogate);
    assert_eq!(promoted.metadata.rating, Rating::new(5).unwrap());
    assert_eq!(promoted.metadata.flag, Flag::Pick);
    assert_eq!(
        promoted.metadata.color_label,
        Some(mudroom_catalog::ColorLabel::parse("Blue").unwrap())
    );
    assert!(
        promoted
            .metadata
            .tags
            .contains(&TagPath::parse("Favorites").unwrap())
    );
    assert_eq!(promoted.locations.len(), 1);
    assert!(promoted.locations[0].present);
    assert!(promoted.has_present_original());
    assert!(!promoted.is_offline());
    assert_eq!(state.resolve_alias_id(surr_id), real_id);

    // Collection membership migrated cleanly to `real_id`.
    let cols = state.active_collections();
    let best = cols.iter().find(|c| c.name == "BestOf").unwrap();
    assert_eq!(
        best.kind,
        CollectionKind::Static {
            items: vec![VariantRef {
                asset_id: real_id,
                variant_id: VariantId::master(),
            }]
        }
    );

    // Canonical JSON snapshot & SqliteCatalogStore roundtrip preserve aliases + fingerprint + role.
    let snap = CanonicalCatalogSnapshot::new(state.clone(), None).unwrap();
    let snap_round = CanonicalCatalogSnapshot::from_json(&snap.to_json().unwrap()).unwrap();
    assert_eq!(snap_round.state.aliases, state.aliases);
    assert_eq!(snap_round.state.active_assets(), state.active_assets());

    let db_path = tmp.path().join("cache.sqlite");
    let store = SqliteCatalogStore::open(&db_path).unwrap();
    let seed = state.to_seed_events(&act, 1_700_000_010_000).unwrap();
    store.append_events(&seed).unwrap();
    let loaded = store.load_state().unwrap();
    assert_eq!(loaded.aliases.len(), 1);
    assert_eq!(loaded.resolve_alias_id(surr_id), real_id);
    assert_eq!(
        loaded.get_asset(real_id).unwrap().locations[0].role,
        LocationRole::Original
    );

    // Manual promote API smoke check.
    let mut manual_state = CatalogState::new("manual").unwrap();
    let mut clk = HlcClock::new(act.clone(), 1_700_000_000_000);
    let old_id = aid("old-preview");
    let new_id = aid("new-raw");
    manual_state
        .apply_events(&[CatalogEvent::new(
            clk.tick(1_700_000_000_001),
            CatalogOp::UpsertAsset {
                asset_id: old_id,
                byte_len: None,
                format: None,
                pair_key: None,
            },
        )
        .unwrap()])
        .unwrap();
    promote_asset_in_state(
        &mut manual_state,
        &act,
        old_id,
        new_id,
        Some("manual".to_owned()),
    )
    .unwrap();
    assert_eq!(manual_state.resolve_alias_id(old_id), new_id);
    assert_eq!(manual_state.active_assets().len(), 1);
}

#[test]
fn r2_regression_matching_guards_and_crdt_convergence() {
    use mudroom_core::{compute_perceptual_hashes_rgb8, parse_timestamp_utc_ms};

    let act = actor("r2-worker");
    let remote_act = actor("lr-imp");

    // 1. P1.1(1): Tied offline surrogates (score 0.50 < 0.55) must yield Suggested, NOT AutoMatch.
    let mut tie_state = CatalogState::new("tie-surr").unwrap();
    let mut clk = HlcClock::new(remote_act.clone(), 1_700_000_000_000);
    let s1 = aid("tie-s1");
    let s2 = aid("tie-s2");
    let t_utc = parse_timestamp_utc_ms("2026-07-14T10:30:00Z").unwrap();
    for sid in [s1, s2] {
        let fp = CaptureFingerprint {
            original_filename: Some("IMG_0001.CR3".to_owned()),
            capture_time_utc: Some(t_utc),
            ..CaptureFingerprint::default()
        };
        tie_state
            .apply_events(&[
                CatalogEvent::new(
                    clk.tick(1_700_000_000_001),
                    CatalogOp::UpsertAsset {
                        asset_id: sid,
                        byte_len: None,
                        format: Some("CR3".to_owned()),
                        pair_key: None,
                    },
                )
                .unwrap(),
                CatalogEvent::new(
                    clk.tick(1_700_000_000_002),
                    CatalogOp::SetAssetSurrogate {
                        asset_id: sid,
                        is_surrogate: true,
                    },
                )
                .unwrap(),
                CatalogEvent::new(
                    clk.tick(1_700_000_000_003),
                    CatalogOp::SetCaptureFingerprint {
                        asset_id: sid,
                        fingerprint: fp,
                    },
                )
                .unwrap(),
            ])
            .unwrap();
    }
    let inc_tie = CaptureFingerprint {
        original_filename: Some("IMG_0001.CR3".to_owned()),
        capture_time_utc: Some(t_utc),
        ..CaptureFingerprint::default()
    };
    assert!(matches!(
        match_fingerprint_against_state(
            &tie_state,
            aid("inc-raw"),
            &inc_tie,
            MatchOptions::default()
        ),
        MatchOutcome::Suggested { candidates } if candidates.len() == 2
    ));

    // 2. P1.1(2): Surrogate recovery must NOT auto-match when both have conflicting pixel hashes.
    let mut conflict_state = CatalogState::new("conf-surr").unwrap();
    let s_px = aid("s-px");
    let fp_s_px = CaptureFingerprint {
        original_filename: Some("IMG_0001.png".to_owned()),
        capture_time_utc: Some(t_utc),
        dhash_64: Some(0x0F0F_0F0F_0F0F_0F0F),
        phash_64: Some(0x0F0F_0F0F_0F0F_0F0F),
        ..CaptureFingerprint::default()
    };
    conflict_state
        .apply_events(&[
            CatalogEvent::new(
                clk.tick(1_700_000_000_010),
                CatalogOp::UpsertAsset {
                    asset_id: s_px,
                    byte_len: None,
                    format: None,
                    pair_key: None,
                },
            )
            .unwrap(),
            CatalogEvent::new(
                clk.tick(1_700_000_000_011),
                CatalogOp::SetAssetSurrogate {
                    asset_id: s_px,
                    is_surrogate: true,
                },
            )
            .unwrap(),
            CatalogEvent::new(
                clk.tick(1_700_000_000_012),
                CatalogOp::SetCaptureFingerprint {
                    asset_id: s_px,
                    fingerprint: fp_s_px,
                },
            )
            .unwrap(),
        ])
        .unwrap();
    let fp_inc_px = CaptureFingerprint {
        original_filename: Some("IMG_0001.png".to_owned()),
        capture_time_utc: Some(t_utc),
        dhash_64: Some(0xF0F0_F0F0_F0F0_F0F0),
        phash_64: Some(0xF0F0_F0F0_F0F0_F0F0),
        ..CaptureFingerprint::default()
    };
    assert!(!matches!(
        match_fingerprint_against_state(
            &conflict_state,
            aid("inc-px"),
            &fp_inc_px,
            MatchOptions::default()
        ),
        MatchOutcome::AutoMatch { .. }
    ));

    // 3. P1.1(3): Burst shots (IMG_0001 vs IMG_0002) & flat solid frames must NOT auto-merge;
    //    `--max-hamming 0` must block dist=2; time_conflict / camera_conflict must block Tier 2.
    let mut burst_state = CatalogState::new("burst").unwrap();
    let b1 = aid("burst-1");
    let fp_b1 = CaptureFingerprint {
        original_filename: Some("IMG_0001.JPG".to_owned()),
        capture_time_utc: Some(t_utc),
        camera_model: Some("Canon EOS R5".to_owned()),
        dhash_64: Some(0x1234_5678_9ABC_DEF0),
        phash_64: Some(0x1234_5678_9ABC_DEF0),
        ..CaptureFingerprint::default()
    };
    burst_state
        .apply_events(&[
            CatalogEvent::new(
                clk.tick(1_700_000_000_020),
                CatalogOp::UpsertAsset {
                    asset_id: b1,
                    byte_len: Some(1000),
                    format: Some("JPG".to_owned()),
                    pair_key: None,
                },
            )
            .unwrap(),
            CatalogEvent::new(
                clk.tick(1_700_000_000_021),
                CatalogOp::SetCaptureFingerprint {
                    asset_id: b1,
                    fingerprint: fp_b1,
                },
            )
            .unwrap(),
        ])
        .unwrap();
    let fp_b2 = CaptureFingerprint {
        original_filename: Some("IMG_0002.JPG".to_owned()),
        capture_time_utc: Some(t_utc),
        camera_model: Some("Canon EOS R5".to_owned()),
        dhash_64: Some(0x1234_5678_9ABC_DEF1),
        phash_64: Some(0x1234_5678_9ABC_DEF1),
        ..CaptureFingerprint::default()
    };
    assert!(matches!(
        match_fingerprint_against_state(
            &burst_state,
            aid("burst-2"),
            &fp_b2,
            MatchOptions::default()
        ),
        MatchOutcome::Suggested { .. }
    ));

    // `--max-hamming 0` blocks dist=2 even with same stem.
    let fp_b1_mod = CaptureFingerprint {
        original_filename: Some("IMG_0001_preview.tif".to_owned()),
        capture_time_utc: Some(t_utc),
        camera_model: Some("Canon EOS R5".to_owned()),
        dhash_64: Some(0x1234_5678_9ABC_DEF3), // dist=2
        phash_64: Some(0x1234_5678_9ABC_DEF3),
        ..CaptureFingerprint::default()
    };
    assert!(!matches!(
        match_fingerprint_against_state(
            &burst_state,
            aid("burst-1-h0"),
            &fp_b1_mod,
            MatchOptions {
                max_hamming: 0,
                capture_time_tolerance_ms: 2_000,
            }
        ),
        MatchOutcome::AutoMatch { .. }
    ));

    // Flat solid images (black vs white) both yield (0, 0) and must NOT match each other.
    let black = vec![0u8; 32 * 32 * 3];
    let white = vec![255u8; 32 * 32 * 3];
    let (dh_b, ph_b) = compute_perceptual_hashes_rgb8(&black, 32, 32).unwrap();
    let (dh_w, ph_w) = compute_perceptual_hashes_rgb8(&white, 32, 32).unwrap();
    assert_eq!((dh_b, ph_b), (0, 0));
    assert_eq!((dh_w, ph_w), (0, 0));
    let mut flat_state = CatalogState::new("flat").unwrap();
    let flat_id = aid("flat-black");
    flat_state
        .apply_events(&[
            CatalogEvent::new(
                clk.tick(1_700_000_000_030),
                CatalogOp::UpsertAsset {
                    asset_id: flat_id,
                    byte_len: Some(100),
                    format: Some("PNG".to_owned()),
                    pair_key: None,
                },
            )
            .unwrap(),
            CatalogEvent::new(
                clk.tick(1_700_000_000_031),
                CatalogOp::SetCaptureFingerprint {
                    asset_id: flat_id,
                    fingerprint: CaptureFingerprint {
                        dhash_64: Some(dh_b),
                        phash_64: Some(ph_b),
                        ..CaptureFingerprint::default()
                    },
                },
            )
            .unwrap(),
        ])
        .unwrap();
    assert_eq!(
        match_fingerprint_against_state(
            &flat_state,
            aid("flat-white"),
            &CaptureFingerprint {
                dhash_64: Some(dh_w),
                phash_64: Some(ph_w),
                ..CaptureFingerprint::default()
            },
            MatchOptions::default()
        ),
        MatchOutcome::NoMatch
    );

    // 4. P1.2 & P1.3: Out-of-order ResolveLinkSuggestion, PromoteAsset before UpsertAsset,
    //    and high remote HLC counter on Promote/SetAssetSurrogate.
    let mut clk_hi = HlcClock::new(remote_act.clone(), 9_999_000_000_000);
    for _ in 0..25 {
        clk_hi.tick(9_999_000_000_000);
    }
    let ts_up = clk_hi.tick(9_999_000_000_000);
    let ts_sur = clk_hi.tick(9_999_000_000_000);
    let ts_prom = clk_hi.tick(9_999_000_000_001);
    let s_early = aid("s-early");
    let c_early = aid("c-early");
    let ev_up = CatalogEvent::new(
        ts_up,
        CatalogOp::UpsertAsset {
            asset_id: s_early,
            byte_len: None,
            format: None,
            pair_key: None,
        },
    )
    .unwrap();
    let ev_sur = CatalogEvent::new(
        ts_sur,
        CatalogOp::SetAssetSurrogate {
            asset_id: s_early,
            is_surrogate: true,
        },
    )
    .unwrap();
    let ev_prom = CatalogEvent::new(
        ts_prom,
        CatalogOp::PromoteAsset {
            from_id: s_early,
            to_id: c_early,
            reason: Some("relinked".to_owned()),
        },
    )
    .unwrap();

    let mut st_fwd = CatalogState::new("commute").unwrap();
    st_fwd
        .apply_events(&[ev_up.clone(), ev_sur.clone(), ev_prom.clone()])
        .unwrap();
    let mut st_rev = CatalogState::new("commute").unwrap();
    st_rev.apply_events(&[ev_prom, ev_sur, ev_up]).unwrap();
    assert!(!st_fwd.get_asset(c_early).unwrap().is_surrogate);
    assert!(!st_rev.get_asset(c_early).unwrap().is_surrogate);
    assert_eq!(st_fwd.active_assets(), st_rev.active_assets());

    // ResolveLinkSuggestion before ProposeLinkSuggestion commutes!
    let dummy_loc = LocationBinding {
        endpoint_uri: EndpointUri::parse("file:///photos").unwrap(),
        rel_path: RelPath::parse("a.jpg").unwrap(),
        role: LocationRole::BackupCopy,
        present: true,
        byte_len: Some(123),
        mtime_ns: None,
        sidecar_path: None,
        sidecar_blake3: None,
    };
    let sug = mudroom_catalog::LinkSuggestion {
        id: "ls-order-test".to_owned(),
        action: LinkActionKind::AttachLocation,
        target_asset_id: c_early,
        incoming_asset_id: aid("inc-o"),
        incoming_location: dummy_loc,
        incoming_fingerprint: CaptureFingerprint::default(),
        confidence: 0.7,
        rationale: "test".to_owned(),
        status: LinkSuggestionStatus::Pending,
    };
    let ev_prop = CatalogEvent::new(
        clk_hi.tick(9_999_000_000_002),
        CatalogOp::ProposeLinkSuggestion { suggestion: sug },
    )
    .unwrap();
    let ev_res = CatalogEvent::new(
        clk_hi.tick(9_999_000_000_003),
        CatalogOp::ResolveLinkSuggestion {
            suggestion_id: "ls-order-test".to_owned(),
            status: LinkSuggestionStatus::Confirmed,
        },
    )
    .unwrap();
    let mut ls_a = CatalogState::new("ls-comm").unwrap();
    ls_a.apply_events(&[ev_prop.clone(), ev_res.clone()])
        .unwrap();
    let mut ls_b = CatalogState::new("ls-comm").unwrap();
    ls_b.apply_events(&[ev_res, ev_prop]).unwrap();
    assert_eq!(
        ls_a.get_link_suggestion("ls-order-test").unwrap().status,
        LinkSuggestionStatus::Confirmed
    );
    assert_eq!(ls_a.link_suggestions(), ls_b.link_suggestions());

    // Cyclic PromoteAsset merge converges deterministically.
    let cyc_a = aid("cyc-a");
    let cyc_b = aid("cyc-b");
    let mut cyc1 = CatalogState::new("cyc").unwrap();
    cyc1.apply_events(&[
        CatalogEvent::new(
            clk.tick(1_700_000_000_100),
            CatalogOp::UpsertAsset {
                asset_id: cyc_a,
                byte_len: None,
                format: None,
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clk.tick(1_700_000_000_101),
            CatalogOp::PromoteAsset {
                from_id: cyc_a,
                to_id: cyc_b,
                reason: None,
            },
        )
        .unwrap(),
    ])
    .unwrap();
    let mut cyc2 = CatalogState::new("cyc").unwrap();
    cyc2.apply_events(&[
        CatalogEvent::new(
            clk_hi.tick(9_999_000_000_200),
            CatalogOp::UpsertAsset {
                asset_id: cyc_b,
                byte_len: None,
                format: None,
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clk_hi.tick(9_999_000_000_201),
            CatalogOp::PromoteAsset {
                from_id: cyc_b,
                to_id: cyc_a,
                reason: None,
            },
        )
        .unwrap(),
    ])
    .unwrap();
    let m_12 = cyc1.merged(&cyc2);
    let m_21 = cyc2.merged(&cyc1);
    assert_eq!(m_12.resolve_alias_id(cyc_a), m_12.resolve_alias_id(cyc_b));
    assert_eq!(m_12.resolve_alias_id(cyc_a), m_21.resolve_alias_id(cyc_a));

    // 5. P1.4 & P1.5: Double-confirm guard + preview-only asset offline check + fingerprint preservation.
    let tmp = TempDir::new().unwrap();
    let preview_dir = tmp.path().join("prev");
    fs::create_dir_all(&preview_dir).unwrap();
    let p_only = preview_dir.join("P_ONLY.png");
    fs::write(
        &p_only,
        encode_test_png(32, 24, &make_gradient_rgb8(32, 24, 5, false)),
    )
    .unwrap();
    let mut prev_state = CatalogState::new("prev-offline").unwrap();
    ingest_paths_into_state(
        &mut prev_state,
        &act,
        std::slice::from_ref(&p_only),
        &IngestOptions {
            role: LocationRole::SmartPreview,
            root_dir: Some(preview_dir),
            ..IngestOptions::default()
        },
    )
    .unwrap();
    let p_asset = &prev_state.active_assets()[0];
    assert!(!p_asset.has_present_original());
    assert!(p_asset.is_offline());

    // Double-confirm guard (P1.4 & P1.5): confirming s1(P->A) preserves A's size/format/is_surrogate,
    // auto-rejects s2(P->B), and rejects subsequent confirm(s2) so A is never merged into B!
    let mut dc_state = CatalogState::new("double-confirm").unwrap();
    let dc_a = aid("dc-canon-a");
    let dc_b = aid("dc-canon-b");
    let dc_p = aid("dc-prev-p");
    let dc_loc = LocationBinding {
        endpoint_uri: EndpointUri::parse("file:///prev").unwrap(),
        rel_path: RelPath::parse("dc_p.jpg").unwrap(),
        role: LocationRole::SmartPreview,
        present: true,
        byte_len: Some(42),
        mtime_ns: None,
        sidecar_path: None,
        sidecar_blake3: None,
    };
    let s1_id = mudroom_catalog::LinkSuggestion::deterministic_id(
        LinkActionKind::AttachLocation,
        dc_a,
        dc_p,
        &dc_loc,
    );
    let s2_id = mudroom_catalog::LinkSuggestion::deterministic_id(
        LinkActionKind::AttachLocation,
        dc_b,
        dc_p,
        &dc_loc,
    );
    dc_state
        .apply_events(&[
            CatalogEvent::new(
                clk.tick(1_700_000_000_300),
                CatalogOp::UpsertAsset {
                    asset_id: dc_a,
                    byte_len: Some(50_000_000),
                    format: Some("CR3".to_owned()),
                    pair_key: None,
                },
            )
            .unwrap(),
            CatalogEvent::new(
                clk.tick(1_700_000_000_301),
                CatalogOp::UpsertAsset {
                    asset_id: dc_b,
                    byte_len: Some(50_000_000),
                    format: Some("CR3".to_owned()),
                    pair_key: None,
                },
            )
            .unwrap(),
            CatalogEvent::new(
                clk.tick(1_700_000_000_302),
                CatalogOp::UpsertAsset {
                    asset_id: dc_p,
                    byte_len: Some(42),
                    format: Some("JPG".to_owned()),
                    pair_key: None,
                },
            )
            .unwrap(),
            CatalogEvent::new(
                clk.tick(1_700_000_000_303),
                CatalogOp::ProposeLinkSuggestion {
                    suggestion: mudroom_catalog::LinkSuggestion {
                        id: s1_id.clone(),
                        action: LinkActionKind::AttachLocation,
                        target_asset_id: dc_a,
                        incoming_asset_id: dc_p,
                        incoming_location: dc_loc.clone(),
                        incoming_fingerprint: CaptureFingerprint {
                            original_filename: Some("dc_p.jpg".to_owned()),
                            ..CaptureFingerprint::default()
                        },
                        confidence: 0.72,
                        rationale: "tie 1".to_owned(),
                        status: LinkSuggestionStatus::Pending,
                    },
                },
            )
            .unwrap(),
            CatalogEvent::new(
                clk.tick(1_700_000_000_304),
                CatalogOp::ProposeLinkSuggestion {
                    suggestion: mudroom_catalog::LinkSuggestion {
                        id: s2_id.clone(),
                        action: LinkActionKind::AttachLocation,
                        target_asset_id: dc_b,
                        incoming_asset_id: dc_p,
                        incoming_location: dc_loc,
                        incoming_fingerprint: CaptureFingerprint::default(),
                        confidence: 0.70,
                        rationale: "tie 2".to_owned(),
                        status: LinkSuggestionStatus::Pending,
                    },
                },
            )
            .unwrap(),
        ])
        .unwrap();
    resolve_link_suggestion(&mut dc_state, &act, &s1_id, true).unwrap();
    assert_eq!(
        dc_state.get_link_suggestion(&s2_id).unwrap().status,
        LinkSuggestionStatus::Rejected
    );
    assert!(resolve_link_suggestion(&mut dc_state, &act, &s2_id, true).is_err());
    assert!(dc_state.get_asset(dc_a).is_some());
    assert!(dc_state.get_asset(dc_b).is_some());
    assert_eq!(dc_state.get_asset(dc_a).unwrap().byte_len, Some(50_000_000));
    assert_eq!(
        dc_state.get_asset(dc_a).unwrap().format.as_deref(),
        Some("CR3")
    );

    // SQLite LinkSuggestion roundtrip + cache rebuild check.
    let dc_db = tmp.path().join("dc_cache.sqlite");
    let dc_store = SqliteCatalogStore::open(&dc_db).unwrap();
    let dc_seed = dc_state.to_seed_events(&act, 1_700_000_020_000).unwrap();
    dc_store.append_events(&dc_seed).unwrap();
    let dc_loaded = dc_store.load_state().unwrap();
    assert_eq!(dc_loaded.link_suggestions().len(), 2);
    assert_eq!(
        dc_loaded.get_link_suggestion(&s1_id).unwrap().status,
        LinkSuggestionStatus::Confirmed
    );

    // 6. P1.6 & P1.8: Paired XMP sidecar enrichment & overlong/control string sanitization.
    let rel_dir = tmp.path().join("rel_ingest");
    fs::create_dir_all(&rel_dir).unwrap();
    let rel_img = rel_dir.join("IMG_REL.png");
    fs::write(
        &rel_img,
        encode_test_png(32, 24, &make_gradient_rgb8(32, 24, 1, false)),
    )
    .unwrap();
    let overlong_model = format!("Model\t_{}", "X".repeat(400));
    let dirty_xmp = format!(
        "<?xmp packet=\"\"?>
<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">
  <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">
    <rdf:Description rdf:about=\"\" xmlns:exif=\"http://ns.adobe.com/exif/1.0/\" xmlns:tiff=\"http://ns.adobe.com/tiff/1.0/\" xmlns:xmpMM=\"http://ns.adobe.com/xap/1.0/mm/\">
      <tiff:Model>{overlong_model}</tiff:Model>
      <exif:DateTimeOriginal>2026-07-14T10:30:00Z</exif:DateTimeOriginal>
      <xmpMM:DocumentID>uuid:rel-doc-123</xmpMM:DocumentID>
    </rdf:Description>
  </rdf:RDF>
</x:xmpmeta>"
    );
    fs::write(rel_dir.join("IMG_REL.png.xmp"), dirty_xmp).unwrap();
    let probed_abs = probe_media_file(&rel_img, Some(&rel_dir)).unwrap();
    assert!(probed_abs.sidecar_rel_path.is_some() && probed_abs.sidecar_blake3.is_some());
    assert_eq!(
        probed_abs.fingerprint.xmp_document_id.as_deref(),
        Some("uuid:rel-doc-123")
    );
    assert!(probed_abs.fingerprint.validate().is_ok());

    let mut dirty_fp = CaptureFingerprint {
        camera_model: Some(format!("  Cam\x07_{}  ", "📷".repeat(100))),
        original_filename: Some("   ".to_owned()),
        ..CaptureFingerprint::default()
    };
    dirty_fp.sanitize();
    assert!(dirty_fp.original_filename.is_none());
    assert!(dirty_fp.validate().is_ok());
}
