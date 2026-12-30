use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use mudroom_catalog::{
    ActorId, CatalogEvent, CatalogOp, CollectionId, CollectionKind, CollectionRole,
    EditConflictPolicy, HlcClock, LibraryInitOptions, LibraryMergeOptions, LibraryMigrateOptions,
    LibrarySplitOptions, LibraryStore, MigrateTarget, MirrorDirection, ReconcileIngestOptions,
    SplitMode, deterministic_conflict_variant_id, postgres_schema_sql,
};
use mudroom_core::{
    AssetId, EndpointUri, IndexedFileRecord, LocationId, LocationKind, LocationPresence,
    LocationRecord, LocationRole, LocationUsageRole, MudroomConfig, PathTransform,
    PathTransformConfig, ReachabilityState, RelPath, RepoBackendKind, RepoRemote, RepoRole,
    TransferMode, WatcherId, WatcherSource, WatcherSpec, resolve_library_path_pure,
};
use mudroom_io::{BatchTransferRequest, FileEndpoint, TransportEngine};
use tempfile::TempDir;

fn ev(clock: &mut HlcClock, wall_ms: i64, op: CatalogOp) -> CatalogEvent {
    CatalogEvent::new(clock.tick(wall_ms), op).unwrap()
}

#[test]
fn library_path_precedence_and_postgres_ddl_parity() {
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

    // Postgres DDL includes all unified Library I/O state tables.
    let ddl = postgres_schema_sql();
    for tbl in [
        "CREATE TABLE IF NOT EXISTS library_meta",
        "CREATE TABLE IF NOT EXISTS location_registry",
        "CREATE TABLE IF NOT EXISTS location_index",
        "CREATE TABLE IF NOT EXISTS watcher_specs",
        "CREATE TABLE IF NOT EXISTS repo_remotes",
    ] {
        assert!(ddl.contains(tbl), "missing DDL table: {tbl}");
    }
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
        kind: RepoBackendKind::PostgresHub,
        redacted_uri: "postgres://user:PgPassSecret@db.internal/mudroom".to_owned(),
        auth_env: Some("MUDROOM_PG_PASSWORD".to_owned()),
        role: RepoRole::PrimaryHub,
        auto_sync: true,
        priority: 10,
    };
    lib.upsert_repo_remote(&remote).unwrap();
    let remotes = lib.list_repo_remotes().unwrap();
    assert_eq!(remotes.len(), 1);
    assert!(!remotes[0].remote.redacted_uri.contains("PgPassSecret"));
    assert!(remotes[0].remote.redacted_uri.contains("[REDACTED]"));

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
