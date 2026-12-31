use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use mudroom_catalog::library::{LocationIndexQuery, RebindLocationOptions, ScanLocationOptions};
use mudroom_catalog::{
    ActorId, CatalogError, CatalogEvent, CatalogOp, CollectionId, CollectionKind, CollectionRole,
    EditConflictPolicy, HlcClock, LibraryInitOptions, LibraryMergeOptions, LibraryMigrateOptions,
    LibrarySplitOptions, LibraryStore, MigrateTarget, MirrorDirection, ReconcileIngestOptions,
    SplitMode, Variant, VariantId, deterministic_conflict_variant_id, load_remote_store_state,
};
use mudroom_core::{
    AssetId, EndpointUri, IndexedFileRecord, LocationId, LocationKind, LocationPresence,
    LocationRecord, LocationRole, LocationUsageRole, MudroomConfig, PathTransform,
    PathTransformConfig, ReachabilityState, RelPath, RepoBackendKind, RepoRemote, RepoRole,
    SyncHealth, TransferMode, WatcherId, WatcherSource, WatcherSpec, resolve_library_path_pure,
};
use mudroom_io::{
    BatchTransferRequest, FileEndpoint, MultiSourceInput, MultiSourceTransferRequest,
    TransportEngine,
};
use tempfile::TempDir;

fn ev(clock: &mut HlcClock, wall_ms: i64, op: CatalogOp) -> CatalogEvent {
    CatalogEvent::new(clock.tick(wall_ms), op).unwrap()
}

#[test]
fn library_path_precedence_and_defaults() {
    let cwd = std::path::Path::new("/work/shoot");
    let cfg_path = std::path::Path::new("/cfg/custom.sqlite");

    // 1. CLI override wins over everything.
    let p = resolve_library_path_pure(
        Some(std::path::Path::new("/cli/lib.sqlite")),
        cwd,
        true,
        Some(cfg_path),
        &|k| match k {
            "MUDROOM_LIBRARY" => Some("/env/lib.sqlite".to_owned()),
            "XDG_DATA_HOME" => Some("/xdg/data".to_owned()),
            _ => None,
        },
    );
    assert_eq!(p, std::path::PathBuf::from("/cli/lib.sqlite"));

    // 2. MUDROOM_LIBRARY wins over workspace .mudroom, config, and XDG.
    let p = resolve_library_path_pure(None, cwd, true, Some(cfg_path), &|k| match k {
        "MUDROOM_LIBRARY" => Some("/env/lib.sqlite".to_owned()),
        "XDG_DATA_HOME" => Some("/xdg/data".to_owned()),
        _ => None,
    });
    assert_eq!(p, std::path::PathBuf::from("/env/lib.sqlite"));

    // 3. Workspace ./.mudroom/library.sqlite wins over config and XDG.
    let p = resolve_library_path_pure(None, cwd, true, Some(cfg_path), &|k| {
        (k == "XDG_DATA_HOME").then(|| "/xdg/data".to_owned())
    });
    assert_eq!(p, cwd.join(".mudroom/library.sqlite"));

    // 4. [library].library_path wins over XDG.
    let p = resolve_library_path_pure(None, cwd, false, Some(cfg_path), &|k| {
        (k == "XDG_DATA_HOME").then(|| "/xdg/data".to_owned())
    });
    assert_eq!(p, cfg_path);

    // 5. $XDG_DATA_HOME/mudroom/library.sqlite wins over $HOME/.local/share.
    let p = resolve_library_path_pure(None, cwd, false, None, &|k| match k {
        "XDG_DATA_HOME" => Some("/xdg/data".to_owned()),
        "HOME" => Some("/home/alice".to_owned()),
        _ => None,
    });
    assert_eq!(
        p,
        std::path::PathBuf::from("/xdg/data/mudroom/library.sqlite")
    );

    // 6. Fallback to $HOME/.local/share/mudroom/library.sqlite.
    let p = resolve_library_path_pure(None, cwd, false, None, &|k| {
        (k == "HOME").then(|| "/home/alice".to_owned())
    });
    assert_eq!(
        p,
        std::path::PathBuf::from("/home/alice/.local/share/mudroom/library.sqlite")
    );
}

#[test]
fn library_io_state_tables_crud_and_secret_scrubbing() {
    let lib = LibraryStore::open_in_memory().unwrap();
    let loc_id = LocationId::parse("loc-nas").unwrap();
    let loc = LocationRecord {
        id: loc_id.clone(),
        name: "Home NAS".to_owned(),
        kind: LocationKind::Nas,
        redacted_uri: "smb://alice:SuperSecret99@nas.local/photos".to_owned(),
        volume_identity: Some("vol-uuid-123".to_owned()),
        role: LocationUsageRole::Archive,
        auth_binding: Some("MUDROOM_SMB_PW".to_owned()),
        reachability: ReachabilityState::Offline {
            last_seen_ms: Some(1_700_000_000_000),
            reason: "NAS sleeping".to_owned(),
        },
        last_online_ms: Some(1_700_000_000_000),
        indexed_file_count: 0,
        indexed_total_bytes: 0,
    };
    lib.upsert_location(&loc).unwrap();
    let stored = lib.get_location(&loc_id).unwrap().unwrap();
    assert!(!stored.redacted_uri.contains("SuperSecret99"));
    assert!(stored.redacted_uri.contains("[REDACTED]"));

    let idx = IndexedFileRecord {
        location_id: loc_id.clone(),
        rel_path: RelPath::parse("2026/IMG_0001.CR3").unwrap(),
        byte_len: Some(42_000),
        mtime_ns: Some(123_456),
        etag: Some("\"v1\"".to_owned()),
        asset_id: None,
        sidecar_path: None,
        sidecar_blake3: None,
        presence: LocationPresence::PresentLastScan,
        last_seen_ms: 1_700_000_000_500,
    };
    assert_eq!(lib.upsert_indexed_files(&[idx]).unwrap(), 1);
    let listed_idx = lib.list_indexed_files(&loc_id).unwrap();
    assert_eq!(listed_idx.len(), 1);
    assert_eq!(listed_idx[0].rel_path.as_str(), "2026/IMG_0001.CR3");
    let updated_loc = lib.get_location(&loc_id).unwrap().unwrap();
    assert_eq!(updated_loc.indexed_file_count, 1);
    assert_eq!(updated_loc.indexed_total_bytes, 42_000);

    let dest_id = LocationId::parse("loc-nvme").unwrap();
    let watcher = WatcherSpec {
        id: WatcherId::parse("w-card").unwrap(),
        name: "CFexpress Card".to_owned(),
        enabled: true,
        sources: vec![WatcherSource {
            location_id: loc_id.clone(),
            subpath: None,
        }],
        trigger_mode: Default::default(),
        filter_mode: Default::default(),
        quiescence_ms: 500,
        poll_interval_ms: 2000,
        emit_initial: true,
        mode: TransferMode::Copy,
        dest_location_ids: vec![dest_id],
        path_transform: PathTransformConfig::default(),
        stamp_ingest_tags: true,
        resource_preset: Default::default(),
    };
    lib.upsert_watcher(&watcher).unwrap();
    assert_eq!(lib.list_watchers().unwrap().len(), 1);

    let remote = RepoRemote {
        name: "origin".to_owned(),
        catalog_id: "mudroom".to_owned(),
        kind: RepoBackendKind::TransportBundle,
        redacted_uri: "https://user:RemoteSecret@hub.internal/mudroom".to_owned(),
        auth_env: Some("MUDROOM_HUB_TOKEN".to_owned()),
        role: RepoRole::PrimaryHub,
        auto_sync: true,
        priority: 10,
    };
    lib.upsert_repo_remote(&remote).unwrap();
    let remotes = lib.list_repo_remotes().unwrap();
    assert_eq!(remotes.len(), 1);
    assert!(!remotes[0].remote.redacted_uri.contains("RemoteSecret"));
    assert!(remotes[0].remote.redacted_uri.contains("[REDACTED]"));
    assert_eq!(
        remotes[0].remote.redacted_uri,
        "https://user:[REDACTED]@hub.internal/mudroom"
    );

    let st = lib.status().unwrap();
    assert_eq!(st.locations_registered, 1);
    assert_eq!(st.location_index_entries, 1);
    assert_eq!(st.watchers, 1);
    assert_eq!(st.repo_remotes, 1);
}

#[test]
fn io_catalog_bridge_copy_move_and_surrogate_promotion() {
    let dir = TempDir::new().unwrap();
    let lib_path = dir.path().join("library.sqlite");
    let src_dir = dir.path().join("card");
    let dst1_dir = dir.path().join("nvme");
    let dst2_dir = dir.path().join("nas");
    fs::create_dir_all(&src_dir).unwrap();
    let payload = b"RAW-CANON-CR3-TEST-BYTES-001";
    fs::write(src_dir.join("IMG_1001.CR3"), payload).unwrap();
    let expected_aid = AssetId(blake3::hash(payload));

    let lib = LibraryStore::init(
        &lib_path,
        LibraryInitOptions {
            catalog_id: Some("studio".to_owned()),
            actor_id: Some(ActorId::parse("ws-1").unwrap()),
            ..Default::default()
        },
    )
    .unwrap();

    // 1. Copy 1 -> 2 via TransportEngine with LibraryIngestObserver.
    let observer = lib.ingest_bridge_observer(ReconcileIngestOptions {
        batch_id: "batch-card-01".to_owned(),
        ..Default::default()
    });
    let eng = TransportEngine::new(Default::default(), Some(lib.seen_store().clone()))
        .unwrap()
        .with_commit_observer(observer.clone());
    let src_ep = Arc::new(FileEndpoint::from_path(&src_dir).unwrap());
    let dst1_ep = Arc::new(FileEndpoint::from_path(&dst1_dir).unwrap());
    let dst2_ep = Arc::new(FileEndpoint::from_path(&dst2_dir).unwrap());
    let tx = Arc::new(PathTransform::compile(PathTransformConfig::default()).unwrap());

    let rep = eng
        .transfer_batch(BatchTransferRequest {
            source: src_ep.clone(),
            destinations: vec![dst1_ep.clone(), dst2_ep.clone()],
            entries: None,
            transform: tx.clone(),
            mode: TransferMode::Copy,
            resume: false,
        })
        .unwrap();
    assert_eq!(rep.files_succeeded, 1);
    assert!(observer.errors().is_empty());

    let state = lib.load_state().unwrap();
    let asset = state.get_asset(expected_aid).unwrap();
    assert_eq!(asset.locations.len(), 2);
    assert!(
        asset
            .locations
            .iter()
            .any(|l| l.role == LocationRole::Original)
    );
    assert!(
        asset
            .locations
            .iter()
            .any(|l| l.role == LocationRole::BackupCopy)
    );
    assert!(
        asset
            .metadata
            .typed_tags
            .contains_key(&mudroom_catalog::TagKey::new("ingest", "batch").unwrap())
    );
    assert!(
        asset
            .metadata
            .typed_tags
            .contains_key(&mudroom_catalog::TagKey::new("ingest", "source").unwrap())
    );
    assert!(
        asset
            .metadata
            .typed_tags
            .contains_key(&mudroom_catalog::TagKey::new("ingest", "at").unwrap())
    );
    assert_eq!(lib.list_all_indexed_files().unwrap().len(), 2);

    // 2. Move mode from dst1 -> dst3 retires dst1 LocationBinding cleanly after dst3 commits.
    let dst3_dir = dir.path().join("archive");
    let dst3_ep = Arc::new(FileEndpoint::from_path(&dst3_dir).unwrap());
    let eng_mv = TransportEngine::new(Default::default(), Some(lib.seen_store().clone()))
        .unwrap()
        .with_commit_observer(lib.ingest_bridge_observer(ReconcileIngestOptions::default()));
    let dst1_src_ep = Arc::new(FileEndpoint::from_path(&dst1_dir).unwrap());
    let mv_rep = eng_mv
        .transfer_batch(BatchTransferRequest {
            source: dst1_src_ep,
            destinations: vec![dst3_ep],
            entries: None,
            transform: tx,
            mode: TransferMode::Move,
            resume: false,
        })
        .unwrap();
    assert_eq!(mv_rep.files_succeeded, 1);
    assert!(!dst1_dir.join("IMG_1001.CR3").exists());
    assert!(dst3_dir.join("IMG_1001.CR3").is_file());

    let state_after_mv = lib.load_state().unwrap();
    let asset_after_mv = state_after_mv.get_asset(expected_aid).unwrap();
    let dst1_uri = EndpointUri::parse(&format!("file://{}", dst1_dir.display())).unwrap();
    let dst3_uri = EndpointUri::parse(&format!("file://{}", dst3_dir.display())).unwrap();
    assert!(
        !asset_after_mv
            .locations
            .iter()
            .any(|l| l.endpoint_uri == dst1_uri),
        "source LocationBinding at dst1 should be retired after Move commits"
    );
    assert!(
        asset_after_mv
            .locations
            .iter()
            .any(|l| l.endpoint_uri == dst3_uri)
    );
}

#[test]
fn split_checkout_slice_edits_and_merge_roundtrip_without_clobber() {
    let dir = TempDir::new().unwrap();
    let parent_path = dir.path().join("parent.sqlite");
    let slice_path = dir.path().join("field.sqlite");

    let parent_actor = ActorId::parse("studio-main").unwrap();
    let parent = LibraryStore::init(
        &parent_path,
        LibraryInitOptions {
            catalog_id: Some("studio".to_owned()),
            actor_id: Some(parent_actor.clone()),
            ..Default::default()
        },
    )
    .unwrap();

    let aid_a = AssetId::from_bytes([1u8; 32]);
    let aid_b = AssetId::from_bytes([2u8; 32]);
    let aid_c = AssetId::from_bytes([3u8; 32]);
    let col_all = CollectionId::parse("col-all").unwrap();
    let col_bc = CollectionId::parse("col-bc").unwrap();
    let master_vid = mudroom_catalog::VariantId::master();

    let mut clk = HlcClock::new(parent_actor, 1_700_000_000_000);
    let seed = vec![
        ev(
            &mut clk,
            1_700_000_000_010,
            CatalogOp::UpsertAsset {
                asset_id: aid_a,
                byte_len: Some(100),
                format: Some("CR3".to_owned()),
                pair_key: None,
            },
        ),
        ev(
            &mut clk,
            1_700_000_000_020,
            CatalogOp::SetRating {
                asset_id: aid_a,
                rating: mudroom_catalog::Rating::new(5).unwrap(),
            },
        ),
        ev(
            &mut clk,
            1_700_000_000_030,
            CatalogOp::UpsertVariant {
                asset_id: aid_a,
                variant: mudroom_catalog::Variant {
                    id: master_vid.clone(),
                    name: Some("Master".to_owned()),
                    is_master: true,
                    look_profile_id: None,
                    edit_delta: mudroom_catalog::EditDelta {
                        ev_delta: Some(0.25),
                        ..Default::default()
                    },
                    foreign_passthrough: BTreeMap::new(),
                },
                base_revs: Vec::new(),
            },
        ),
        ev(
            &mut clk,
            1_700_000_000_040,
            CatalogOp::UpsertAsset {
                asset_id: aid_b,
                byte_len: Some(200),
                format: Some("CR3".to_owned()),
                pair_key: None,
            },
        ),
        ev(
            &mut clk,
            1_700_000_000_050,
            CatalogOp::SetRating {
                asset_id: aid_b,
                rating: mudroom_catalog::Rating::new(2).unwrap(),
            },
        ),
        ev(
            &mut clk,
            1_700_000_000_060,
            CatalogOp::UpsertAsset {
                asset_id: aid_c,
                byte_len: Some(300),
                format: Some("CR3".to_owned()),
                pair_key: None,
            },
        ),
        ev(
            &mut clk,
            1_700_000_000_070,
            CatalogOp::UpsertCollection {
                id: col_all.clone(),
                name: "All Shoot".to_owned(),
                parent_id: None,
                role: CollectionRole::Album,
                sort_order: 1,
                smart_query: None,
            },
        ),
        ev(
            &mut clk,
            1_700_000_000_080,
            CatalogOp::AddCollectionItem {
                collection_id: col_all.clone(),
                item: mudroom_catalog::VariantRef::master(aid_a),
                order_key: 1.0,
            },
        ),
        ev(
            &mut clk,
            1_700_000_000_090,
            CatalogOp::AddCollectionItem {
                collection_id: col_all.clone(),
                item: mudroom_catalog::VariantRef::master(aid_b),
                order_key: 2.0,
            },
        ),
        ev(
            &mut clk,
            1_700_000_000_100,
            CatalogOp::UpsertCollection {
                id: col_bc.clone(),
                name: "Parent Only".to_owned(),
                parent_id: None,
                role: CollectionRole::Album,
                sort_order: 2,
                smart_query: None,
            },
        ),
        ev(
            &mut clk,
            1_700_000_000_110,
            CatalogOp::AddCollectionItem {
                collection_id: col_bc.clone(),
                item: mudroom_catalog::VariantRef::master(aid_b),
                order_key: 1.0,
            },
        ),
    ];
    parent.append_events(&seed).unwrap();

    // Split CheckoutSlice for `rating:>=4` (only asset A).
    let split_rep = parent
        .split_to(
            &slice_path,
            &LibrarySplitOptions {
                query: Some("rating:>=4".to_owned()),
                mode: SplitMode::CheckoutSlice,
                new_actor_id: Some(ActorId::parse("laptop-field").unwrap()),
                prune_source: false,
                force: false,
                dry_run: false,
            },
        )
        .unwrap();
    assert_eq!(split_rep.matched_assets, 1);

    let slice = LibraryStore::open_existing(&slice_path).unwrap();
    assert_eq!(
        slice.split_parent_library_id().unwrap().as_deref(),
        Some(parent.library_id().unwrap().as_str())
    );
    let slice_state = slice.load_state().unwrap();
    assert_eq!(slice_state.active_assets().len(), 1);
    assert!(slice_state.actor_watermarks.is_empty());
    // `col_all` in slice contains only A without RemoveCollectionItem tombstones on B.
    let slice_col_all = slice_state.get_collection(&col_all).unwrap();
    match slice_col_all.kind {
        CollectionKind::Static { items } => assert_eq!(items.len(), 1),
        _ => panic!("expected static collection"),
    }

    // Field edits on `slice`: add tag + concurrent master edit on A, plus new asset D.
    let field_actor = slice.actor_id().unwrap();
    let mut fclk = HlcClock::new(field_actor, 1_800_000_000_000);
    let aid_d = AssetId::from_bytes([4u8; 32]);
    let field_displaced_ts = fclk.tick(1_800_000_000_020);
    let field_evs = vec![
        CatalogEvent::new(
            fclk.tick(1_800_000_000_010),
            CatalogOp::AddTag {
                asset_id: aid_a,
                tag: mudroom_catalog::TagPath::parse("Field|Select").unwrap(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            field_displaced_ts.clone(),
            CatalogOp::UpsertVariant {
                asset_id: aid_a,
                variant: mudroom_catalog::Variant {
                    id: master_vid.clone(),
                    name: Some("Master".to_owned()),
                    is_master: true,
                    look_profile_id: None,
                    edit_delta: mudroom_catalog::EditDelta {
                        ev_delta: Some(1.25),
                        ..Default::default()
                    },
                    foreign_passthrough: BTreeMap::new(),
                },
                base_revs: Vec::new(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            fclk.tick(1_800_000_000_030),
            CatalogOp::UpsertAsset {
                asset_id: aid_d,
                byte_len: Some(400),
                format: Some("DNG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
    ];
    slice.append_events(&field_evs).unwrap();

    // Concurrent studio edit on `parent` (newer HLC so studio wins master, field edit becomes virtual copy).
    let parent_evs = vec![
        ev(
            &mut clk,
            1_900_000_000_010,
            CatalogOp::UpsertVariant {
                asset_id: aid_a,
                variant: mudroom_catalog::Variant {
                    id: master_vid.clone(),
                    name: Some("Master".to_owned()),
                    is_master: true,
                    look_profile_id: None,
                    edit_delta: mudroom_catalog::EditDelta {
                        ev_delta: Some(-0.75),
                        ..Default::default()
                    },
                    foreign_passthrough: BTreeMap::new(),
                },
                base_revs: Vec::new(),
            },
        ),
        ev(
            &mut clk,
            1_900_000_000_020,
            CatalogOp::SetFlag {
                asset_id: aid_b,
                flag: mudroom_catalog::Flag::Pick,
            },
        ),
    ];
    parent.append_events(&parent_evs).unwrap();

    // Merge `slice` back into `parent`.
    let merge_rep = parent
        .merge_from(
            &[&slice],
            &LibraryMergeOptions {
                policy: EditConflictPolicy::PreserveAsVirtualCopy,
                merge_collections_by_name: false,
                dry_run: false,
            },
        )
        .unwrap();
    assert_eq!(merge_rep.assets_after, 4);
    assert_eq!(merge_rep.virtual_copies_preserved, 1);

    let merged = parent.load_state().unwrap();
    // Unrelated assets B & C and collections remain completely intact.
    assert!(merged.get_asset(aid_b).is_some());
    assert_eq!(
        merged.get_asset(aid_b).unwrap().metadata.flag,
        mudroom_catalog::Flag::Pick
    );
    assert!(merged.get_asset(aid_c).is_some());
    assert!(merged.get_asset(aid_d).is_some());
    assert!(merged.get_collection(&col_bc).is_some());
    match merged.get_collection(&col_all).unwrap().kind {
        CollectionKind::Static { items } => assert_eq!(items.len(), 2),
        _ => panic!("expected static"),
    }

    // Asset A kept Field|Select tag AND preserved displaced field edit as deterministic virtual copy.
    let merged_a = merged.get_asset(aid_a).unwrap();
    assert!(
        merged_a
            .metadata
            .tags
            .contains(&mudroom_catalog::TagPath::parse("Field|Select").unwrap())
    );
    assert_eq!(
        merged_a
            .variants
            .get(&master_vid)
            .unwrap()
            .edit_delta
            .ev_delta,
        Some(-0.75)
    );
    let expected_vc = deterministic_conflict_variant_id(&master_vid, &field_displaced_ts);
    let preserved_vc = merged_a.variants.get(&expected_vc).unwrap();
    assert!(!preserved_vc.is_master);
    assert_eq!(preserved_vc.edit_delta.ev_delta, Some(1.25));

    // Re-merging is strictly idempotent (zero duplicate virtual copies).
    let merge_rep2 = parent
        .merge_from(
            &[&slice],
            &LibraryMergeOptions {
                policy: EditConflictPolicy::PreserveAsVirtualCopy,
                merge_collections_by_name: false,
                dry_run: false,
            },
        )
        .unwrap();
    assert_eq!(merge_rep2.virtual_copies_preserved, 0);
}

#[test]
fn migrate_rebind_prefix_and_mirror_sync_converge_across_sqlite_replicas() {
    let dir = TempDir::new().unwrap();
    let lib1_path = dir.path().join("lib1.sqlite");
    let lib2_path = dir.path().join("lib2.sqlite");
    let new_root = dir.path().join("mnt_new");
    fs::create_dir_all(&new_root).unwrap();
    let sample_bytes = b"sample-rebind-raw-bytes";
    fs::write(new_root.join("shot.dng"), sample_bytes).unwrap();
    let aid = AssetId(blake3::hash(sample_bytes));

    let actor1 = ActorId::parse("mac-1").unwrap();
    let actor2 = ActorId::parse("ws-2").unwrap();
    let lib1 = LibraryStore::init(
        &lib1_path,
        LibraryInitOptions {
            catalog_id: Some("shared".to_owned()),
            actor_id: Some(actor1.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let lib2 = LibraryStore::init(
        &lib2_path,
        LibraryInitOptions {
            catalog_id: Some("shared".to_owned()),
            actor_id: Some(actor2.clone()),
            ..Default::default()
        },
    )
    .unwrap();

    let old_uri = EndpointUri::parse("file:///Volumes/OldCard").unwrap();
    let rel = RelPath::parse("shot.dng").unwrap();
    let mut c1 = HlcClock::new(actor1, 1_700_000_000_000);
    lib1.append_events(&[
        ev(
            &mut c1,
            1_700_000_000_010,
            CatalogOp::UpsertAsset {
                asset_id: aid,
                byte_len: Some(sample_bytes.len() as u64),
                format: Some("DNG".to_owned()),
                pair_key: None,
            },
        ),
        ev(
            &mut c1,
            1_700_000_000_020,
            CatalogOp::UpsertLocation {
                asset_id: aid,
                binding: mudroom_catalog::LocationBinding {
                    endpoint_uri: old_uri.clone(),
                    rel_path: rel.clone(),
                    role: LocationRole::Original,
                    present: true,
                    byte_len: Some(sample_bytes.len() as u64),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        ),
    ])
    .unwrap();

    // Concurrent edit on replica 2.
    let aid_other = AssetId::from_bytes([9u8; 32]);
    let mut c2 = HlcClock::new(actor2, 1_700_000_000_050);
    lib2.append_events(&[ev(
        &mut c2,
        1_700_000_000_060,
        CatalogOp::UpsertAsset {
            asset_id: aid_other,
            byte_len: Some(50),
            format: Some("JPG".to_owned()),
            pair_key: None,
        },
    )])
    .unwrap();

    // Dry-run migrate --rebind-prefix does not mutate lib1.
    let new_uri_str = format!("file://{}", new_root.display());
    let dry_rep = lib1
        .migrate(&LibraryMigrateOptions {
            target: MigrateTarget::InPlace,
            rebind_prefixes: vec![("file:///Volumes/OldCard".to_owned(), new_uri_str.clone())],
            verify: true,
            force: false,
            dry_run: true,
        })
        .unwrap();
    assert!(dry_rep.dry_run);
    assert_eq!(dry_rep.assets_rebound, 1);
    assert_eq!(
        lib1.load_state().unwrap().get_asset(aid).unwrap().locations[0]
            .endpoint_uri
            .as_str(),
        "file:///Volumes/OldCard"
    );

    // Live migrate --rebind-prefix --verify rewrites binding cleanly.
    let live_rep = lib1
        .migrate(&LibraryMigrateOptions {
            target: MigrateTarget::InPlace,
            rebind_prefixes: vec![("file:///Volumes/OldCard".to_owned(), new_uri_str.clone())],
            verify: true,
            force: false,
            dry_run: false,
        })
        .unwrap();
    assert!(!live_rep.dry_run);
    assert_eq!(live_rep.locations_rebound, 1);
    assert_eq!(
        lib1.load_state().unwrap().get_asset(aid).unwrap().locations[0]
            .endpoint_uri
            .as_str(),
        new_uri_str
    );

    // Register replica 2 as a mirror remote on lib1 and sync.
    lib1.upsert_repo_remote(&RepoRemote {
        name: "peer".to_owned(),
        catalog_id: "shared".to_owned(),
        kind: RepoBackendKind::SqliteReplica,
        redacted_uri: format!("file://{}", lib2_path.display()),
        auth_env: None,
        role: RepoRole::ReadWriteMirror,
        auto_sync: true,
        priority: 10,
    })
    .unwrap();

    let reports = lib1
        .mirror(
            Some("peer"),
            MirrorDirection::Sync,
            &MudroomConfig::default(),
        )
        .unwrap();
    assert_eq!(reports.len(), 1);
    assert!(reports[0].converged);
    assert_eq!(reports[0].local_assets, 2);
    assert_eq!(reports[0].remote_assets, 2);

    // Both SQLite replicas converged identically.
    assert_eq!(
        lib1.load_state().unwrap().active_assets(),
        lib2.load_state().unwrap().active_assets()
    );
    let rebound_loc = lib2.load_state().unwrap().get_asset(aid).unwrap().locations;
    assert_eq!(rebound_loc[0].endpoint_uri.as_str(), new_uri_str);

    // Second sync is an idempotent no-op.
    let reports2 = lib1
        .mirror(None, MirrorDirection::Sync, &MudroomConfig::default())
        .unwrap();
    assert_eq!(reports2[0].pushed_events, 0);
    assert_eq!(reports2[0].pulled_events, 0);
    assert!(reports2[0].converged);

    // ArchiveExtract split with --prune-source removes matched assets from source only after parity check.
    let archive_path = dir.path().join("archive_extract.sqlite");
    let arch_rep = lib1
        .split_to(
            &archive_path,
            &LibrarySplitOptions {
                query: Some("shot.dng".to_owned()),
                mode: SplitMode::ArchiveExtract,
                new_actor_id: Some(ActorId::parse("archive-node").unwrap()),
                prune_source: true,
                force: false,
                dry_run: false,
            },
        )
        .unwrap();
    assert_eq!(arch_rep.matched_assets, 1);
    assert_eq!(arch_rep.pruned_from_source, 1);
    assert!(lib1.load_state().unwrap().get_asset(aid).is_none());
    let arch_lib = LibraryStore::open_existing(&archive_path).unwrap();
    assert!(arch_lib.split_parent_library_id().unwrap().is_none());
    assert!(arch_lib.load_state().unwrap().get_asset(aid).is_some());
}

#[test]
fn r1_regressions_skewed_slice_clock_partial_variant_merge_collections_readonly_and_sidecars() {
    let dir = TempDir::new().unwrap();

    // 1. P1 #1: CheckoutSlice `next_clock()` preserves parent HLC floor under clock skew.
    let parent_path = dir.path().join("skew_parent.sqlite");
    let slice_path = dir.path().join("skew_slice.sqlite");
    let parent = LibraryStore::init(
        &parent_path,
        LibraryInitOptions {
            catalog_id: Some("skew".to_owned()),
            library_id: None,
            actor_id: Some(ActorId::parse("studio-skew").unwrap()),
            force: true,
        },
    )
    .unwrap();
    let aid = AssetId(blake3::hash(b"SKEWED-RAW"));
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let skewed_future_ms = now_ms + 120_000;
    let mut p_clk = HlcClock::new(ActorId::parse("studio-skew").unwrap(), skewed_future_ms);
    parent
        .append_events(&[
            ev(
                &mut p_clk,
                skewed_future_ms,
                CatalogOp::UpsertAsset {
                    asset_id: aid,
                    byte_len: Some(10),
                    format: Some("DNG".to_owned()),
                    pair_key: None,
                },
            ),
            ev(
                &mut p_clk,
                skewed_future_ms,
                CatalogOp::SetRating {
                    asset_id: aid,
                    rating: mudroom_catalog::Rating::new(5).unwrap(),
                },
            ),
        ])
        .unwrap();

    parent
        .split_to(
            &slice_path,
            &LibrarySplitOptions {
                query: None,
                mode: SplitMode::CheckoutSlice,
                new_actor_id: Some(ActorId::parse("field-skew").unwrap()),
                prune_source: false,
                force: true,
                dry_run: false,
            },
        )
        .unwrap();
    let slice = LibraryStore::open_existing(&slice_path).unwrap();
    assert_eq!(
        slice.split_base_max_wall_ms().unwrap(),
        Some(skewed_future_ms)
    );
    let (mut s_clk, s_wall) = slice.next_clock().unwrap();
    assert!(s_wall >= skewed_future_ms);
    slice
        .append_events(&[ev(
            &mut s_clk,
            s_wall,
            CatalogOp::SetRating {
                asset_id: aid,
                rating: mudroom_catalog::Rating::new(2).unwrap(),
            },
        )])
        .unwrap();
    parent
        .merge_from(&[&slice], &LibraryMergeOptions::default())
        .unwrap();
    assert_eq!(
        parent
            .load_state()
            .unwrap()
            .get_asset(aid)
            .unwrap()
            .metadata
            .rating,
        mudroom_catalog::Rating::new(2).unwrap()
    );

    // 2. P1 #2: Partial-register VariantCrdt merge preserves BOTH sides & collection merge emits events.
    let m_base_path = dir.path().join("m_base.sqlite");
    let m_other_path = dir.path().join("m_other.sqlite");
    let m_replica_path = dir.path().join("m_replica.sqlite");
    let m_base = LibraryStore::init(
        &m_base_path,
        LibraryInitOptions {
            catalog_id: Some("merge-reg".to_owned()),
            library_id: None,
            actor_id: Some(ActorId::parse("node-base").unwrap()),
            force: true,
        },
    )
    .unwrap();
    let m_other = LibraryStore::init(
        &m_other_path,
        LibraryInitOptions {
            catalog_id: Some("merge-reg".to_owned()),
            library_id: None,
            actor_id: Some(ActorId::parse("node-other").unwrap()),
            force: true,
        },
    )
    .unwrap();
    let m_aid = AssetId(blake3::hash(b"PARTIAL-REG-RAW"));
    let master_vid = VariantId::master();
    let col_base = CollectionId::parse("col-base-album").unwrap();
    let col_other = CollectionId::parse("col-other-album").unwrap();

    let mut b_clk = HlcClock::new(ActorId::parse("node-base").unwrap(), 100);
    let mut base_v = Variant::master();
    base_v.edit_delta.ev_delta = Some(0.5);
    m_base
        .append_events(&[
            ev(
                &mut b_clk,
                100,
                CatalogOp::UpsertAsset {
                    asset_id: m_aid,
                    byte_len: Some(15),
                    format: Some("DNG".to_owned()),
                    pair_key: None,
                },
            ),
            ev(
                &mut b_clk,
                100,
                CatalogOp::UpsertVariant {
                    asset_id: m_aid,
                    variant: base_v,
                    base_revs: Vec::new(),
                },
            ),
            ev(
                &mut b_clk,
                300,
                CatalogOp::SetVariantForeignPassthrough {
                    asset_id: m_aid,
                    variant_id: master_vid.clone(),
                    namespace: "crs".to_owned(),
                    payload: Some("<crs:Tone>x</crs:Tone>".to_owned()),
                },
            ),
            ev(
                &mut b_clk,
                300,
                CatalogOp::UpsertCollection {
                    id: col_base.clone(),
                    parent_id: None,
                    name: "Selects".to_owned(),
                    role: CollectionRole::Album,
                    sort_order: 0,
                    smart_query: None,
                },
            ),
        ])
        .unwrap();

    let mut o_clk = HlcClock::new(ActorId::parse("node-other").unwrap(), 200);
    let mut other_v = Variant::master();
    other_v.edit_delta.ev_delta = Some(1.5);
    let aid2 = AssetId(blake3::hash(b"PARTIAL-REG-2"));
    m_other
        .append_events(&[
            ev(
                &mut o_clk,
                200,
                CatalogOp::UpsertAsset {
                    asset_id: m_aid,
                    byte_len: Some(15),
                    format: Some("DNG".to_owned()),
                    pair_key: None,
                },
            ),
            ev(
                &mut o_clk,
                200,
                CatalogOp::UpsertVariant {
                    asset_id: m_aid,
                    variant: other_v,
                    base_revs: Vec::new(),
                },
            ),
            ev(
                &mut o_clk,
                200,
                CatalogOp::UpsertAsset {
                    asset_id: aid2,
                    byte_len: Some(20),
                    format: Some("DNG".to_owned()),
                    pair_key: None,
                },
            ),
            ev(
                &mut o_clk,
                200,
                CatalogOp::UpsertCollection {
                    id: col_other.clone(),
                    parent_id: None,
                    name: "Selects".to_owned(),
                    role: CollectionRole::Album,
                    sort_order: 0,
                    smart_query: None,
                },
            ),
            ev(
                &mut o_clk,
                200,
                CatalogOp::AddCollectionItem {
                    collection_id: col_other,
                    item: mudroom_catalog::VariantRef::master(aid2),
                    order_key: 1.0,
                },
            ),
        ])
        .unwrap();

    let m_rep = m_base
        .merge_from(
            &[&m_other],
            &LibraryMergeOptions {
                policy: EditConflictPolicy::PreserveAsVirtualCopy,
                merge_collections_by_name: true,
                dry_run: false,
            },
        )
        .unwrap();
    // Under CRDT v2 atomic EditRecipe + MVR, concurrent edits never splice into a Frankenstein grade:
    // node-other's clean grade (ev=1.5, foreign={}) and node-base's grade (ev=0.5, crs="x") stay atomic.
    assert_eq!(m_rep.virtual_copies_preserved, 1);
    let merged_asset = m_base.load_state().unwrap().get_asset(m_aid).unwrap();
    assert_eq!(
        merged_asset
            .variants
            .get(&master_vid)
            .unwrap()
            .edit_delta
            .ev_delta,
        Some(1.5)
    );
    assert!(
        merged_asset
            .variants
            .get(&master_vid)
            .unwrap()
            .foreign_passthrough
            .is_empty()
    );
    assert!(merged_asset.variants.values().any(|v| {
        !v.is_master
            && v.edit_delta.ev_delta == Some(0.5)
            && v.foreign_passthrough.get("crs").map(String::as_str)
                == Some("<crs:Tone>x</crs:Tone>")
    }));
    assert_eq!(merged_asset.variant_conflicts.len(), 1);

    // Idempotent second merge produces 0 new virtual copies.
    let m_rep2 = m_base
        .merge_from(
            &[&m_other],
            &LibraryMergeOptions {
                policy: EditConflictPolicy::PreserveAsVirtualCopy,
                merge_collections_by_name: true,
                dry_run: false,
            },
        )
        .unwrap();
    assert_eq!(m_rep2.virtual_copies_preserved, 0);

    // Collection merge emitted AddCollectionItem into catalog_events so mirror pull preserves it.
    let m_replica = LibraryStore::init(
        &m_replica_path,
        LibraryInitOptions {
            catalog_id: Some("merge-reg".to_owned()),
            library_id: None,
            actor_id: Some(ActorId::parse("node-rep").unwrap()),
            force: true,
        },
    )
    .unwrap();
    m_replica
        .upsert_repo_remote(&RepoRemote {
            name: "origin".to_owned(),
            catalog_id: "merge-reg".to_owned(),
            kind: RepoBackendKind::SqliteReplica,
            redacted_uri: format!("file://{}", m_base_path.display()),
            auth_env: None,
            role: RepoRole::ReadOnlyMirror,
            auto_sync: false,
            priority: 10,
        })
        .unwrap();
    m_replica
        .mirror(
            Some("origin"),
            MirrorDirection::Pull,
            &MudroomConfig::default(),
        )
        .unwrap();
    let rep_col = m_replica
        .load_state()
        .unwrap()
        .get_collection(&col_base)
        .unwrap();
    match rep_col.kind {
        CollectionKind::Static { items } => {
            assert!(items.iter().any(|r| r.asset_id == aid2));
        }
        other => panic!("unexpected collection kind: {other:?}"),
    }

    // 3. P1 #3: `load_remote_store_state` rejects missing SQLite & opens chmod 0444 SQLite read-only;
    //    RepoRemote redacts credentials cleanly.
    let missing_sqlite = dir.path().join("does_not_exist.sqlite");
    let err_missing = load_remote_store_state(
        &format!("file://{}", missing_sqlite.display()),
        "c",
        &MudroomConfig::default(),
    );
    assert!(matches!(err_missing, Err(CatalogError::NotFound(_))));
    assert!(!missing_sqlite.exists());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let ro_path = dir.path().join("readonly_hub.sqlite");
        let ro_lib = LibraryStore::init(
            &ro_path,
            LibraryInitOptions {
                catalog_id: Some("ro-cat".to_owned()),
                library_id: None,
                actor_id: Some(ActorId::parse("ro-actor").unwrap()),
                force: true,
            },
        )
        .unwrap();
        drop(ro_lib);
        let mut perms = fs::metadata(&ro_path).unwrap().permissions();
        perms.set_mode(0o444);
        fs::set_permissions(&ro_path, perms).unwrap();
        let ro_state = load_remote_store_state(
            &format!("file://{}", ro_path.display()),
            "ro-cat",
            &MudroomConfig::default(),
        )
        .unwrap();
        assert_eq!(ro_state.catalog_id, "ro-cat");
        let mut perms_rw = fs::metadata(&ro_path).unwrap().permissions();
        perms_rw.set_mode(0o644);
        fs::set_permissions(&ro_path, perms_rw).unwrap();
    }

    let mut hub_remote = RepoRemote {
        name: "hub-origin".to_owned(),
        catalog_id: "merge-reg".to_owned(),
        kind: RepoBackendKind::TransportBundle,
        redacted_uri: "https://alice:SecretPass99@hub.internal:8443/mudroom?token=QuerySecret"
            .to_owned(),
        auth_env: Some("MUDROOM_HUB_TOKEN".to_owned()),
        role: RepoRole::PrimaryHub,
        auto_sync: true,
        priority: 10,
    };
    hub_remote.validate().unwrap();
    assert!(!hub_remote.redacted_uri.contains("SecretPass99"));
    assert!(hub_remote.redacted_uri.contains("[REDACTED]"));
    let _ = &m_base;

    // 4. P1 #5: 1->2 transfer attaches sidecar ONLY to destination with sidecar; P2 migrate same-path rejected.
    let src_s = dir.path().join("src_sc");
    let dst_s1 = dir.path().join("dst_sc1");
    let dst_s2 = dir.path().join("dst_sc2");
    fs::create_dir_all(&src_s).unwrap();
    fs::create_dir_all(&dst_s1).unwrap();
    fs::create_dir_all(&dst_s2).unwrap();
    let img = b"RAW-WITH-SIDECAR-1";
    let aid_sc = AssetId(blake3::hash(img));
    fs::write(src_s.join("SC.DNG"), img).unwrap();
    // Pre-create .xmp ONLY on dst_s1, not dst_s2.
    fs::write(
        dst_s1.join("SC.xmp"),
        r#"<?xml version="1.0" encoding="UTF-8"?><x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmp:Rating="4"/></rdf:RDF></x:xmpmeta>"#,
    )
    .unwrap();
    let sc_lib = LibraryStore::init(
        dir.path().join("sc_lib.sqlite"),
        LibraryInitOptions {
            catalog_id: Some("sc".to_owned()),
            library_id: None,
            actor_id: Some(ActorId::parse("sc-actor").unwrap()),
            force: true,
        },
    )
    .unwrap();
    let obs = sc_lib.ingest_bridge_observer(ReconcileIngestOptions::default());
    let eng = TransportEngine::new(MudroomConfig::default().transport, None)
        .unwrap()
        .with_commit_observer(obs.clone());
    let tx = Arc::new(PathTransform::compile(PathTransformConfig::default()).unwrap());
    let src_ep = Arc::new(FileEndpoint::from_path(&src_s).unwrap());
    let d1_ep = Arc::new(FileEndpoint::from_path(&dst_s1).unwrap());
    let d2_ep = Arc::new(FileEndpoint::from_path(&dst_s2).unwrap());
    let batch = eng
        .transfer_batch(BatchTransferRequest {
            source: src_ep,
            destinations: vec![d1_ep, d2_ep],
            entries: None,
            transform: tx,
            mode: TransferMode::Copy,
            resume: false,
        })
        .unwrap();
    assert_eq!(batch.files_succeeded, 1);
    assert!(obs.errors().is_empty());
    let sc_asset = sc_lib.load_state().unwrap().get_asset(aid_sc).unwrap();
    let d1_uri = format!("file://{}", dst_s1.display());
    let d2_uri = format!("file://{}", dst_s2.display());
    let b1 = sc_asset
        .locations
        .iter()
        .find(|l| l.endpoint_uri.as_str() == d1_uri)
        .unwrap();
    let b2 = sc_asset
        .locations
        .iter()
        .find(|l| l.endpoint_uri.as_str() == d2_uri)
        .unwrap();
    assert!(b1.sidecar_path.is_some());
    assert!(b2.sidecar_path.is_none());

    // P2: migrate --to same path is rejected.
    let same_err = sc_lib.migrate(&LibraryMigrateOptions {
        target: MigrateTarget::Sqlite(dir.path().join("sc_lib.sqlite")),
        rebind_prefixes: Vec::new(),
        verify: false,
        force: true,
        dry_run: false,
    });
    assert!(same_err.is_err());
}

#[test]
fn wave2c_offline_location_index_browse_probe_and_volume_rebind() {
    let dir = TempDir::new().unwrap();
    let cfg = MudroomConfig::default();
    let lib = LibraryStore::open(dir.path().join("lib.sqlite")).unwrap();

    let vol_old = dir.path().join("Volumes_CARD_A");
    fs::create_dir_all(vol_old.join("2026")).unwrap();
    let raw_a = b"CARD-A-RAW-001";
    let raw_b = b"CARD-A-RAW-002";
    let aid_a = AssetId(blake3::hash(raw_a));
    fs::write(vol_old.join("2026/IMG_001.CR3"), raw_a).unwrap();
    fs::write(vol_old.join("2026/IMG_002.CR3"), raw_b).unwrap();
    fs::write(vol_old.join("README.txt"), b"notes").unwrap();

    let loc_id = LocationId::parse("loc-card-a").unwrap();
    let old_uri = format!("file://{}", vol_old.display());
    lib.upsert_location(&LocationRecord {
        id: loc_id.clone(),
        name: "CFexpress Card A".to_owned(),
        kind: LocationKind::RemovableMedia,
        redacted_uri: old_uri.clone(),
        volume_identity: Some("UUID:ABCD-1234".to_owned()),
        role: LocationUsageRole::SourceOnly,
        auth_binding: None,
        reachability: ReachabilityState::Offline {
            last_seen_ms: None,
            reason: "initial".to_owned(),
        },
        last_online_ms: None,
        indexed_file_count: 0,
        indexed_total_bytes: 0,
    })
    .unwrap();

    let scan = lib
        .scan_location_index(
            &loc_id,
            &ScanLocationOptions {
                compute_blake3: true,
                use_etag: true,
                prune_missing: false,
            },
            &cfg,
        )
        .unwrap();
    assert!(matches!(
        scan.reachability,
        ReachabilityState::Online { .. }
    ));
    assert_eq!(scan.scanned_entries, 3);
    assert_eq!(scan.total_indexed, 3);

    // Attach a CatalogState LocationBinding for IMG_001.CR3 so we verify rebind updates Catalog too.
    let (mut clk, now_ms) = lib.next_clock().unwrap();
    lib.append_events(&[
        ev(
            &mut clk,
            now_ms,
            CatalogOp::UpsertAsset {
                asset_id: aid_a,
                byte_len: Some(raw_a.len() as u64),
                format: Some("CR3".to_owned()),
                pair_key: None,
            },
        ),
        ev(
            &mut clk,
            now_ms,
            CatalogOp::UpsertLocation {
                asset_id: aid_a,
                binding: mudroom_catalog::LocationBinding {
                    endpoint_uri: EndpointUri::parse(&old_uri).unwrap(),
                    rel_path: RelPath::parse("2026/IMG_001.CR3").unwrap(),
                    role: LocationRole::Original,
                    present: true,
                    byte_len: Some(raw_a.len() as u64),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        ),
    ])
    .unwrap();

    // Paginated browse works with prefix & search.
    let page1 = lib
        .list_location_index(&LocationIndexQuery {
            location_id: loc_id.clone(),
            prefix: Some("2026".to_owned()),
            search: None,
            presence: None,
            include_tombstoned: false,
            offset: 0,
            limit: 1,
        })
        .unwrap();
    assert_eq!(page1.total, 2);
    assert_eq!(page1.entries.len(), 1);
    assert_eq!(page1.entries[0].rel_path.as_str(), "2026/IMG_001.CR3");
    assert_eq!(page1.entries[0].asset_id, Some(aid_a));

    // Unmount drive -> probe marks Offline WITHOUT wiping cached location_index entries!
    let vol_new = dir.path().join("media_user_CARD_A");
    fs::rename(&vol_old, &vol_new).unwrap();
    let probed_off = lib.probe_location_presence(&loc_id, &cfg).unwrap();
    assert!(matches!(
        probed_off.reachability,
        ReachabilityState::Offline { .. }
    ));
    assert_eq!(probed_off.indexed_file_count, 3);
    let offline_browse = lib
        .list_location_index(&LocationIndexQuery::for_location(loc_id.clone()))
        .unwrap();
    assert_eq!(offline_browse.total, 3);

    // Rebind via normalized volume UUID & new mount prefix + verify blake3.
    let new_uri = format!("file://{}", vol_new.display());
    let rebind = lib
        .rebind_location_prefix(&RebindLocationOptions {
            from_prefix: format!("{}/", vol_old.display()),
            to_prefix: format!("{}/", vol_new.display()),
            volume_identity: Some("  uuid:abcd-1234  ".to_owned()),
            verify: true,
        })
        .unwrap();
    assert_eq!(rebind.locations_rebound, 1);
    assert_eq!(rebind.assets_rebound, 1);
    assert_eq!(rebind.bindings_rebound, 1);
    assert_eq!(
        rebind.normalized_volume_identity.as_deref(),
        Some("uuid:abcd-1234")
    );

    let probed_on = lib.probe_location_presence(&loc_id, &cfg).unwrap();
    assert!(matches!(
        probed_on.reachability,
        ReachabilityState::Online { .. }
    ));
    assert_eq!(probed_on.redacted_uri, new_uri);
    assert_eq!(
        lib.list_location_index(&LocationIndexQuery::for_location(loc_id))
            .unwrap()
            .total,
        3
    );
    let rebound_asset = lib.load_state().unwrap().get_asset(aid_a).unwrap();
    assert_eq!(rebound_asset.locations.len(), 1);
    assert_eq!(rebound_asset.locations[0].endpoint_uri.as_str(), new_uri);
}

#[test]
fn wave2c_repo_remote_ahead_behind_opportunistic_auto_sync_and_mn_reconcile() {
    let dir = TempDir::new().unwrap();
    let cfg = MudroomConfig::default();

    let local = LibraryStore::init(
        dir.path().join("local.sqlite"),
        LibraryInitOptions {
            catalog_id: Some("studio".to_owned()),
            library_id: None,
            actor_id: Some(ActorId::parse("laptop").unwrap()),
            force: true,
        },
    )
    .unwrap();
    let hub_path = dir.path().join("hub.sqlite");
    let hub = LibraryStore::init(
        &hub_path,
        LibraryInitOptions {
            catalog_id: Some("studio".to_owned()),
            library_id: None,
            actor_id: Some(ActorId::parse("hub").unwrap()),
            force: true,
        },
    )
    .unwrap();

    local
        .upsert_repo_remote(&RepoRemote {
            name: "origin".to_owned(),
            catalog_id: "studio".to_owned(),
            kind: RepoBackendKind::SqliteReplica,
            redacted_uri: format!("file://{}", hub_path.display()),
            auth_env: None,
            role: RepoRole::PrimaryHub,
            auto_sync: true,
            priority: 10,
        })
        .unwrap();
    local
        .upsert_repo_remote(&RepoRemote {
            name: "offline-nas".to_owned(),
            catalog_id: "studio".to_owned(),
            kind: RepoBackendKind::TransportBundle,
            redacted_uri: format!("file://{}/missing-nas-bundle", dir.path().display()),
            auth_env: None,
            role: RepoRole::ReadWriteMirror,
            auto_sync: true,
            priority: 20,
        })
        .unwrap();

    // Local emits 1 event -> Ahead=1, Behind=0.
    let aid1 = AssetId(blake3::hash(b"LOCAL-ASSET-1"));
    let (mut clk_l, now_ms) = local.next_clock().unwrap();
    local
        .append_events(&[ev(
            &mut clk_l,
            now_ms,
            CatalogOp::UpsertAsset {
                asset_id: aid1,
                byte_len: Some(13),
                format: Some("DNG".to_owned()),
                pair_key: None,
            },
        )])
        .unwrap();

    let st_ahead = local.repo_sync_status(Some("origin"), &cfg).unwrap();
    assert_eq!(st_ahead[0].ahead_events, 1);
    assert_eq!(st_ahead[0].behind_events, 0);
    assert_eq!(st_ahead[0].health, SyncHealth::Ahead);

    // Hub emits 1 event -> Diverged (Ahead=1, Behind=1).
    let aid2 = AssetId(blake3::hash(b"HUB-ASSET-2"));
    let (mut clk_h, _) = hub.next_clock().unwrap();
    hub.append_events(&[ev(
        &mut clk_h,
        now_ms + 5,
        CatalogOp::UpsertAsset {
            asset_id: aid2,
            byte_len: Some(11),
            format: Some("DNG".to_owned()),
            pair_key: None,
        },
    )])
    .unwrap();

    let st_div = local.repo_sync_status(None, &cfg).unwrap();
    assert_eq!(st_div.len(), 2);
    assert_eq!(st_div[0].remote_name, "origin");
    assert_eq!(st_div[0].ahead_events, 1);
    assert_eq!(st_div[0].behind_events, 1);
    assert_eq!(st_div[0].health, SyncHealth::Diverged);
    assert_eq!(st_div[1].remote_name, "offline-nas");
    assert_eq!(st_div[1].health, SyncHealth::Offline);

    // Opportunistic auto-sync converges `origin` and reports `offline-nas` offline without aborting.
    let sync_res = local.opportunistic_auto_sync(&cfg).unwrap();
    assert_eq!(sync_res.len(), 2);
    assert_eq!(sync_res[0].remote_name, "origin");
    assert_eq!(sync_res[0].health, SyncHealth::Synced);
    assert_eq!(sync_res[1].remote_name, "offline-nas");
    assert_eq!(sync_res[1].health, SyncHealth::Offline);

    let st_after = local.repo_sync_status(Some("origin"), &cfg).unwrap();
    assert_eq!(st_after[0].ahead_events, 0);
    assert_eq!(st_after[0].behind_events, 0);
    assert_eq!(st_after[0].health, SyncHealth::Synced);
    assert!(local.load_state().unwrap().get_asset(aid2).is_some());
    assert!(hub.load_state().unwrap().get_asset(aid1).is_some());

    // WatcherSpec CRUD + enable/disable + delete.
    let w_id = WatcherId::parse("w-studio").unwrap();
    local
        .upsert_watcher_spec(&WatcherSpec {
            id: w_id.clone(),
            name: "Studio Drop".to_owned(),
            enabled: true,
            sources: vec![WatcherSource {
                location_id: LocationId::parse("loc-a").unwrap(),
                subpath: None,
            }],
            trigger_mode: Default::default(),
            filter_mode: Default::default(),
            quiescence_ms: 500,
            poll_interval_ms: 2000,
            emit_initial: true,
            mode: TransferMode::Copy,
            dest_location_ids: vec![LocationId::parse("loc-b").unwrap()],
            path_transform: PathTransformConfig::default(),
            stamp_ingest_tags: true,
            resource_preset: Default::default(),
        })
        .unwrap();
    assert_eq!(local.list_watcher_specs().unwrap().len(), 1);
    let disabled = local.set_watcher_enabled(&w_id, false).unwrap();
    assert!(!disabled.enabled);
    assert!(local.delete_watcher_spec(&w_id).unwrap());
    assert!(local.list_watcher_specs().unwrap().is_empty());

    // M -> N deduped ingest reconciled via LibraryIngestObserver.
    let s1 = dir.path().join("card1");
    let s2 = dir.path().join("card2");
    let d1 = dir.path().join("nvme");
    let d2 = dir.path().join("backup");
    fs::create_dir_all(&s1).unwrap();
    fs::create_dir_all(&s2).unwrap();
    let dup_bytes = b"SHARED-DUPLICATE-RAW-IMAGE";
    let dup_aid = AssetId(blake3::hash(dup_bytes));
    fs::write(s1.join("A.DNG"), dup_bytes).unwrap();
    fs::write(s2.join("A_COPY.DNG"), dup_bytes).unwrap();

    let obs = local.ingest_bridge_observer(ReconcileIngestOptions {
        bind_source: true,
        ..Default::default()
    });
    let eng = TransportEngine::new(cfg.transport, Some(local.seen_store().clone()))
        .unwrap()
        .with_commit_observer(obs.clone());
    let tx = Arc::new(PathTransform::compile(PathTransformConfig::default()).unwrap());
    let mn = eng
        .transfer_multi_source(MultiSourceTransferRequest {
            sources: vec![
                MultiSourceInput {
                    source: Arc::new(FileEndpoint::from_path(&s1).unwrap()),
                    entries: None,
                },
                MultiSourceInput {
                    source: Arc::new(FileEndpoint::from_path(&s2).unwrap()),
                    entries: None,
                },
            ],
            destinations: vec![
                Arc::new(FileEndpoint::from_path(&d1).unwrap()),
                Arc::new(FileEndpoint::from_path(&d2).unwrap()),
            ],
            transform: tx,
            mode: TransferMode::Copy,
            resume: false,
        })
        .unwrap();
    assert_eq!(mn.deduped_duplicates, 1);
    assert!(obs.errors().is_empty());
    let asset = local.load_state().unwrap().get_asset(dup_aid).unwrap();
    // Both destination locations + both source locations attached cleanly.
    assert_eq!(asset.locations.len(), 4);
}

#[test]
fn wave2c_r1_regressions_rebind_atomicity_and_scan_etag_tombstones() {
    let dir = TempDir::new().unwrap();
    let cfg = MudroomConfig::default();
    let lib = LibraryStore::open(dir.path().join("lib.sqlite")).unwrap();

    // 1. normalize_location_uri_prefix preserves file:///.
    assert_eq!(
        mudroom_core::normalize_location_uri_prefix("file:///").unwrap(),
        "file:///"
    );

    // 2. scan_location_index preserves Tombstoned/PendingUpload rows and stores listing etag in meta.
    let src_dir = dir.path().join("media_drive");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(src_dir.join("KEEP.DNG"), b"KEEP-BYTES").unwrap();
    fs::write(src_dir.join("GONE.DNG"), b"GONE-BYTES").unwrap();
    let loc_id = LocationId::parse("loc-removable").unwrap();
    let ep_uri = EndpointUri::parse(&format!("file://{}", src_dir.display())).unwrap();
    lib.upsert_location(&LocationRecord {
        id: loc_id.clone(),
        name: "Removable Card".to_owned(),
        kind: LocationKind::RemovableMedia,
        redacted_uri: ep_uri.as_str().to_owned(),
        volume_identity: Some("UUID:R1-TEST".to_owned()),
        role: LocationUsageRole::default(),
        auth_binding: None,
        reachability: ReachabilityState::Offline {
            last_seen_ms: None,
            reason: "unscanned".to_owned(),
        },
        last_online_ms: None,
        indexed_file_count: 0,
        indexed_total_bytes: 0,
    })
    .unwrap();
    lib.scan_location_index(
        &loc_id,
        &ScanLocationOptions {
            compute_blake3: true,
            use_etag: true,
            prune_missing: false,
        },
        &cfg,
    )
    .unwrap();

    fs::remove_file(src_dir.join("GONE.DNG")).unwrap();
    lib.scan_location_index(
        &loc_id,
        &ScanLocationOptions {
            compute_blake3: true,
            use_etag: true,
            prune_missing: true,
        },
        &cfg,
    )
    .unwrap();
    // Insert a PendingUpload row and verify rescan does not overwrite Tombstoned or PendingUpload.
    lib.upsert_indexed_files(&[IndexedFileRecord {
        location_id: loc_id.clone(),
        rel_path: RelPath::parse("PENDING.DNG").unwrap(),
        byte_len: Some(42),
        mtime_ns: Some(1),
        etag: None,
        asset_id: None,
        sidecar_path: None,
        sidecar_blake3: None,
        presence: LocationPresence::PendingUpload,
        last_seen_ms: 1,
    }])
    .unwrap();
    lib.scan_location_index(
        &loc_id,
        &ScanLocationOptions {
            compute_blake3: true,
            use_etag: true,
            prune_missing: false,
        },
        &cfg,
    )
    .unwrap();
    let all_rows = lib.list_indexed_files(&loc_id).unwrap();
    let gone = all_rows
        .iter()
        .find(|r| r.rel_path.as_str() == "GONE.DNG")
        .unwrap();
    assert_eq!(gone.presence, LocationPresence::Tombstoned);
    let pend = all_rows
        .iter()
        .find(|r| r.rel_path.as_str() == "PENDING.DNG")
        .unwrap();
    assert_eq!(pend.presence, LocationPresence::PendingUpload);

    // 3. rebind_location_prefix is atomic on verify failure and preserves RemovableMedia kind.
    let keep_aid = AssetId(blake3::hash(b"KEEP-BYTES"));
    let (mut clk, ts) = lib.next_clock().unwrap();
    lib.append_events(&[
        ev(
            &mut clk,
            ts,
            CatalogOp::UpsertAsset {
                asset_id: keep_aid,
                byte_len: Some(10),
                format: Some("DNG".to_owned()),
                pair_key: None,
            },
        ),
        ev(
            &mut clk,
            ts,
            CatalogOp::UpsertLocation {
                asset_id: keep_aid,
                binding: mudroom_catalog::LocationBinding {
                    endpoint_uri: ep_uri.clone(),
                    rel_path: RelPath::parse("KEEP.DNG").unwrap(),
                    role: LocationRole::Original,
                    present: true,
                    byte_len: Some(10),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        ),
    ])
    .unwrap();

    let missing_dir = dir.path().join("does_not_exist");
    assert!(
        lib.rebind_location_prefix(&RebindLocationOptions {
            from_prefix: src_dir.to_string_lossy().into_owned(),
            to_prefix: missing_dir.to_string_lossy().into_owned(),
            volume_identity: None,
            verify: true,
        })
        .is_err()
    );
    // Location registry must be completely untouched after failed verify!
    assert_eq!(
        lib.get_location(&loc_id).unwrap().unwrap().redacted_uri,
        ep_uri.as_str()
    );

    let moved_dir = dir.path().join("media_drive_new");
    fs::rename(&src_dir, &moved_dir).unwrap();
    lib.rebind_location_prefix(&RebindLocationOptions {
        from_prefix: src_dir.to_string_lossy().into_owned(),
        to_prefix: moved_dir.to_string_lossy().into_owned(),
        volume_identity: None,
        verify: true,
    })
    .unwrap();
    let rebound_loc = lib.get_location(&loc_id).unwrap().unwrap();
    assert_eq!(rebound_loc.kind, LocationKind::RemovableMedia);
}

#[test]
fn read_repo_remote_auth_envs_is_readonly_and_does_not_mutate_foreign_sqlite() {
    let dir = TempDir::new().unwrap();
    let lrcat_path = dir.path().join("shoot.lrcat");
    {
        let conn = rusqlite::Connection::open(&lrcat_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE AgLibraryFile (id INTEGER PRIMARY KEY); INSERT INTO AgLibraryFile (id) VALUES (42);",
        )
        .unwrap();
    }
    let before_bytes = fs::read(&lrcat_path).unwrap();
    let err = LibraryStore::read_repo_remote_auth_envs(&lrcat_path).unwrap_err();
    assert!(
        err.to_string().contains("catalog_meta"),
        "unexpected error on foreign lrcat: {err}"
    );
    assert_eq!(fs::read(&lrcat_path).unwrap(), before_bytes);
    assert!(!dir.path().join("shoot.lrcat-wal").exists());
    assert!(!dir.path().join("shoot.lrcat-shm").exists());
    {
        let conn = rusqlite::Connection::open_with_flags(
            &lrcat_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(tables, vec!["AgLibraryFile".to_owned()]);
    }

    // Also verify a plain SqliteCatalogStore (no repo_remotes table) returns Ok(empty) read-only,
    // and a real LibraryStore returns its configured auth_env without modifying the file.
    let plain_path = dir.path().join("plain.sqlite");
    {
        let plain = mudroom_catalog::SqliteCatalogStore::open(&plain_path).unwrap();
        drop(plain);
    }
    assert!(
        LibraryStore::read_repo_remote_auth_envs(&plain_path)
            .unwrap()
            .is_empty()
    );

    let lib_path = dir.path().join("real_lib.sqlite");
    {
        let lib = LibraryStore::init(&lib_path, LibraryInitOptions::default()).unwrap();
        lib.upsert_repo_remote(&RepoRemote {
            name: "origin".to_owned(),
            catalog_id: "default".to_owned(),
            kind: RepoBackendKind::TransportBundle,
            redacted_uri: "s3://bucket/mudroom".to_owned(),
            auth_env: Some("MUDROOM_TEST_READONLY_AUTH_ENV".to_owned()),
            role: RepoRole::ReadWriteMirror,
            auto_sync: false,
            priority: 10,
        })
        .unwrap();
    }
    assert_eq!(
        LibraryStore::read_repo_remote_auth_envs(&lib_path).unwrap(),
        vec!["MUDROOM_TEST_READONLY_AUTH_ENV".to_owned()]
    );
}
