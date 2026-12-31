use std::{collections::BTreeMap, fs, time::Instant};

use mudroom_catalog::{
    ActorId, AssetKey, CatalogError, CatalogEvent, CatalogOp, CatalogPredicateQuery,
    CatalogSearchQuery, CatalogState, CatalogStore, CollectionId, CollectionRole, ColorLabel,
    EditDelta, Flag, GpsCoords, HlcClock, HlcTimestamp, LibraryInitOptions, LibraryStore,
    LocationBinding, LocationRole, Rating, RejectReason, ReplicaKey, ReplicaPresence, ReplicaState,
    STORE_CKPT_DIR, STORE_MANIFEST_NAME, STORE_OPS_DIR, SearchSort, SmartPredicate,
    SqliteCatalogStore, TagKey, TagPath, TagProvenance, TagValue, Variant, VariantId, VariantRef,
    XmpSidecar, build_sqlite_predicate_sql, clone_from_remote, gc_store, local_sqlite_path_for,
    pull_from_remote, push_to_remote, redact_uri_credentials, search_catalog_state,
    search_catalog_state_with_predicate, sync_with_remote,
};
use mudroom_core::{
    AssetId, CollisionPolicy, EndpointUri, LocationDef, LocationId, LocationKind, LocationTrust,
    LocationUsageRole, LocationWanted, MudroomConfig, PathTransformConfig, RelPath,
    RepoBackendKind, RepoRemote, RepoRole, TransferMode, WatcherId, WatcherSource, WatcherSpec,
};
use mudroom_io::EnqueueWalUpload;
use tempfile::TempDir;

fn actor(s: &str) -> ActorId {
    ActorId::parse(s).unwrap()
}

fn asset_id(tag: &[u8]) -> AssetId {
    AssetId(blake3::hash(tag))
}

fn sample_events(act: &str) -> (Vec<CatalogEvent>, AssetId, AssetId) {
    let a = actor(act);
    let mut clock = HlcClock::new(a, 1_700_000_000_000);
    let aid1 = asset_id(b"sample-raw-kyoto-01");
    let aid2 = asset_id(b"sample-jpg-tokyo-02");
    let ep = EndpointUri::parse("file:///nas/shoots/2026-japan").unwrap();
    let col_id = CollectionId::parse("col-japan-picks").unwrap();

    let events = vec![
        CatalogEvent::new(
            clock.tick(1_700_000_000_001),
            CatalogOp::UpsertAsset {
                asset_id: aid1,
                byte_len: Some(42_000_000),
                format: Some("NEF".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_002),
            CatalogOp::UpsertLocation {
                asset_id: aid1,
                binding: LocationBinding {
                    endpoint_uri: ep.clone(),
                    rel_path: RelPath::parse("day1/DSC_0001.NEF").unwrap(),
                    role: Default::default(),
                    present: true,
                    byte_len: Some(42_000_000),
                    mtime_ns: Some(1_700_000_000_000_000_000),
                    sidecar_path: Some(RelPath::parse("day1/DSC_0001.NEF.xmp").unwrap()),
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_003),
            CatalogOp::SetRating {
                asset_id: aid1,
                rating: Rating::new(5).unwrap(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_004),
            CatalogOp::SetFlag {
                asset_id: aid1,
                flag: Flag::Pick,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_005),
            CatalogOp::SetColorLabel {
                asset_id: aid1,
                label: Some(ColorLabel::parse("Green").unwrap()),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_006),
            CatalogOp::SetTitle {
                asset_id: aid1,
                title: Some("Fushimi Inari Dawn".to_owned()),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_007),
            CatalogOp::SetDescription {
                asset_id: aid1,
                description: Some("Morning mist over vermilion torii gates".to_owned()),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_008),
            CatalogOp::SetCaptureInfo {
                asset_id: aid1,
                capture_time: Some("2026-10-15T06:12:00Z".to_owned()),
                camera_make: Some("NIKON CORPORATION".to_owned()),
                camera_model: Some("NIKON Z 9".to_owned()),
                lens: Some("NIKKOR Z 35mm f/1.4".to_owned()),
                orientation: None,
                gps: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_009),
            CatalogOp::AddTag {
                asset_id: aid1,
                tag: TagPath::parse("Trip|Japan|Kyoto").unwrap(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_010),
            CatalogOp::UpsertVariant {
                asset_id: aid1,
                variant: Variant::master(),
                base_revs: Vec::new(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_010),
            CatalogOp::UpsertVariant {
                asset_id: aid1,
                variant: Variant {
                    id: VariantId::parse("vc-mono").unwrap(),
                    name: Some("High Contrast BW".to_owned()),
                    is_master: false,
                    look_profile_id: Some("ilford-hp5".to_owned()),
                    edit_delta: Default::default(),
                    foreign_passthrough: BTreeMap::new(),
                },
                base_revs: Vec::new(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_011),
            CatalogOp::UpsertCollection {
                id: col_id.clone(),
                name: "Kyoto Selects".to_owned(),
                parent_id: None,
                role: CollectionRole::Album,
                sort_order: 1,
                smart_query: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_012),
            CatalogOp::AddCollectionItem {
                collection_id: col_id,
                item: VariantRef::master(aid1),
                order_key: 1.0,
            },
        )
        .unwrap(),
        // Second asset (different camera/location/tags)
        CatalogEvent::new(
            clock.tick(1_700_000_000_013),
            CatalogOp::UpsertAsset {
                asset_id: aid2,
                byte_len: Some(8_500_000),
                format: Some("JPG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_014),
            CatalogOp::UpsertLocation {
                asset_id: aid2,
                binding: LocationBinding {
                    endpoint_uri: ep,
                    rel_path: RelPath::parse("day3/R0004200.JPG").unwrap(),
                    role: Default::default(),
                    present: true,
                    byte_len: Some(8_500_000),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_015),
            CatalogOp::SetRating {
                asset_id: aid2,
                rating: Rating::new(3).unwrap(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_016),
            CatalogOp::SetTitle {
                asset_id: aid2,
                title: Some("Shibuya Crossing Rain".to_owned()),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_017),
            CatalogOp::SetCaptureInfo {
                asset_id: aid2,
                capture_time: None,
                camera_make: Some("RICOH IMAGING COMPANY, LTD.".to_owned()),
                camera_model: Some("RICOH GR IIIx".to_owned()),
                lens: Some("GR LENS 26.1mm F2.8".to_owned()),
                orientation: None,
                gps: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_018),
            CatalogOp::AddTag {
                asset_id: aid2,
                tag: TagPath::parse("Trip|Japan|Tokyo").unwrap(),
            },
        )
        .unwrap(),
    ];
    (events, aid1, aid2)
}

#[test]
fn sqlite_wal_fts5_indexes_all_fields_and_supports_faceted_queries() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("cache.sqlite");
    let store = SqliteCatalogStore::open(&db_path).unwrap();
    assert_eq!(store.journal_mode().unwrap().to_ascii_lowercase(), "wal");

    let (events, aid1, aid2) = sample_events("workstation");
    let mut state = CatalogState::new("japan-2026").unwrap();
    state.apply_events(&events).unwrap();
    store
        .rebuild_from_state_and_events(&state, &events)
        .unwrap();

    // 1. Asset ID hex prefix
    let prefix = aid1.short_hex_8();
    let hits = store.search(&prefix).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].asset_id, aid1);

    // 2. Filename (with punctuation/underscore/extension)
    let hits = store.search("DSC_0001.NEF").unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].asset_id, aid1);

    // 3. Title & caption
    assert_eq!(store.search("Fushimi").unwrap()[0].asset_id, aid1);
    assert_eq!(store.search("vermilion torii").unwrap()[0].asset_id, aid1);
    assert_eq!(store.search("Shibuya").unwrap()[0].asset_id, aid2);

    // 4. Hierarchical tags (pipe-delimited & leaf segment)
    assert_eq!(store.search("Trip|Japan|Kyoto").unwrap().len(), 1);
    assert_eq!(store.search("Japan").unwrap().len(), 2);

    // 5. Collection name
    let col_hits = store.search("Kyoto Selects").unwrap();
    assert_eq!(col_hits.len(), 1);
    assert_eq!(col_hits[0].asset_id, aid1);
    assert_eq!(col_hits[0].collections, vec!["Kyoto Selects".to_owned()]);

    // 6. Location endpoint / path
    assert_eq!(store.search("2026-japan").unwrap().len(), 2);
    assert_eq!(store.search("day3").unwrap()[0].asset_id, aid2);

    // 7. Camera / lens
    assert_eq!(store.search("NIKKOR 35mm").unwrap()[0].asset_id, aid1);
    assert_eq!(store.search("GR IIIx").unwrap()[0].asset_id, aid2);

    // 8. Faceted query filters
    let faceted = store
        .search_with_query(&CatalogSearchQuery {
            text: "Japan".to_owned(),
            min_rating: Some(4),
            flag: Some(Flag::Pick),
            color_label: Some("green".to_owned()),
            tag: Some("Trip|Japan".to_owned()),
            collection: Some("Kyoto Selects".to_owned()),
            limit: 50,
        })
        .unwrap();
    assert_eq!(faceted.len(), 1);
    assert_eq!(faceted[0].asset_id, aid1);

    // 9. Punctuation-only query never throws FTS5 syntax error and returns empty
    assert!(store.search("--- ||| ...").unwrap().is_empty());

    // 10. Tombstoning an asset removes it from FTS5 search
    let mut clock = HlcClock::new(actor("workstation"), 1_700_000_001_000);
    let del = CatalogEvent::new(
        clock.tick(1_700_000_001_000),
        CatalogOp::DeleteAsset { asset_id: aid2 },
    )
    .unwrap();
    store.append_events(&[del]).unwrap();
    assert!(store.search("Shibuya").unwrap().is_empty());

    let t0 = Instant::now();
    let warm = store.search("Kyoto").unwrap();
    let elapsed = t0.elapsed();
    assert_eq!(warm.len(), 1);
    assert!(
        elapsed.as_millis() < 100,
        "unexpected slow FTS5 search: {elapsed:?}"
    );
}

#[test]
fn disposable_library_sqlite_delete_and_rebuild_from_remote_preserves_exact_parity() {
    let tmp = TempDir::new().unwrap();
    let lib_path = tmp.path().join("library.sqlite");
    let remote_dir = tmp.path().join("remote-store");
    fs::create_dir_all(&remote_dir).unwrap();
    let remote = RepoRemote {
        name: "origin".to_owned(),
        catalog_id: "shoot-parity".to_owned(),
        kind: RepoBackendKind::TransportBundle,
        redacted_uri: format!("file://{}", remote_dir.display()),
        auth_env: None,
        role: RepoRole::PrimaryHub,
        auto_sync: true,
        priority: 10,
    };

    let (events, aid1, aid2) = sample_events("desktop");
    let lib = LibraryStore::init(
        &lib_path,
        LibraryInitOptions {
            catalog_id: Some("shoot-parity".to_owned()),
            library_id: None,
            actor_id: Some(actor("desktop")),
            force: true,
        },
    )
    .unwrap();
    lib.append_events(&events).unwrap();
    lib.upsert_repo_remote(&remote).unwrap();

    let mut clock = HlcClock::new(actor("desktop"), 1_700_000_002_000);
    let extra_ev = CatalogEvent::new(
        clock.tick(1_700_000_002_001),
        CatalogOp::AddTag {
            asset_id: aid2,
            tag: TagPath::parse("Genre|Street|Night").unwrap(),
        },
    )
    .unwrap();
    lib.append_events(&[extra_ev]).unwrap();
    let cfg = MudroomConfig::default();
    push_to_remote(&lib, &remote, &cfg).unwrap();

    let queries = [
        CatalogSearchQuery::new(""),
        CatalogSearchQuery::new("Kyoto"),
        CatalogSearchQuery::new("Street"),
        CatalogSearchQuery {
            text: "Japan".to_owned(),
            min_rating: Some(4),
            collection: Some("Kyoto Selects".to_owned()),
            ..Default::default()
        },
    ];
    let before_results: Vec<String> = queries
        .iter()
        .map(|q| serde_json::to_string(&lib.catalog_store().search_with_query(q).unwrap()).unwrap())
        .collect();
    let state_before = lib.load_state().unwrap();
    drop(lib);

    // Delete library.sqlite + WAL/SHM sidecars while leaving local.sqlite intact
    fs::remove_file(&lib_path).unwrap();
    for suffix in ["-wal", "-shm"] {
        let p = tmp.path().join(format!("library.sqlite{suffix}"));
        if p.exists() {
            fs::remove_file(p).unwrap();
        }
    }
    assert!(local_sqlite_path_for(&lib_path).is_file());

    // Reopen and pull --rebuild from remote op-files
    let lib_rebuilt = LibraryStore::open(&lib_path).unwrap();
    pull_from_remote(&lib_rebuilt, &remote, &cfg, true).unwrap();
    let after_results: Vec<String> = queries
        .iter()
        .map(|q| {
            serde_json::to_string(&lib_rebuilt.catalog_store().search_with_query(q).unwrap())
                .unwrap()
        })
        .collect();

    assert_eq!(before_results, after_results);
    let state_after = lib_rebuilt.load_state().unwrap();
    assert_eq!(state_before.active_assets(), state_after.active_assets());
    assert_eq!(
        state_before.active_collections(),
        state_after.active_collections()
    );
    assert_eq!(state_after.get_asset(aid1).unwrap().variants.len(), 2);
}

#[test]
fn offline_store_concurrent_edits_and_idempotent_bidirectional_sync() {
    let tmp = TempDir::new().unwrap();
    let hub_dir = tmp.path().join("hub-store");
    fs::create_dir_all(&hub_dir).unwrap();
    let hub_uri = EndpointUri::parse(&format!("file://{}", hub_dir.display())).unwrap();
    let remote = RepoRemote {
        name: "origin".to_owned(),
        catalog_id: "distributed-shoot".to_owned(),
        kind: RepoBackendKind::TransportBundle,
        redacted_uri: hub_uri.as_str().to_owned(),
        auth_env: None,
        role: RepoRole::PrimaryHub,
        auto_sync: true,
        priority: 10,
    };
    let cfg = MudroomConfig::default();

    // Seed initial events from workstation A to the remote op-file store
    let seed_lib = LibraryStore::init(
        tmp.path().join("seed/library.sqlite"),
        LibraryInitOptions {
            catalog_id: Some("distributed-shoot".to_owned()),
            library_id: None,
            actor_id: Some(actor("seed")),
            force: true,
        },
    )
    .unwrap();
    let (seed_events, aid1, _aid2) = sample_events("seed");
    assert_eq!(
        seed_lib.append_events(&seed_events).unwrap(),
        seed_events.len()
    );
    push_to_remote(&seed_lib, &remote, &cfg).unwrap();

    // Field device clones from remote
    let field_db = tmp.path().join("field/library.sqlite");
    let (field_lib, clone_rep) = clone_from_remote(
        hub_uri.as_str(),
        &field_db,
        LibraryInitOptions {
            catalog_id: Some("distributed-shoot".to_owned()),
            library_id: None,
            actor_id: Some(actor("field-laptop")),
            force: true,
        },
        "origin",
        &cfg,
    )
    .unwrap();
    assert_eq!(clone_rep.local_assets, 2);
    assert_eq!(field_lib.pending_local_events_count().unwrap(), 0);

    // Offline field device appends 2 edits
    let mut field_clock = HlcClock::new(actor("field-laptop"), 1_700_000_010_000);
    let aid_field = asset_id(b"field-new-frame-0099");
    let field_evs = vec![
        CatalogEvent::new(
            field_clock.tick(1_700_000_010_001),
            CatalogOp::AddTag {
                asset_id: aid1,
                tag: TagPath::parse("Delivery|Hero").unwrap(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            field_clock.tick(1_700_000_010_002),
            CatalogOp::UpsertAsset {
                asset_id: aid_field,
                byte_len: Some(12_345_678),
                format: Some("DNG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
    ];
    field_lib.append_events(&field_evs).unwrap();
    assert_eq!(field_lib.pending_local_events_count().unwrap(), 2);

    // Studio workstation concurrently clones & pushes edits to the same remote
    let (studio_lib, _) = clone_from_remote(
        hub_uri.as_str(),
        tmp.path().join("studio/library.sqlite"),
        LibraryInitOptions {
            catalog_id: Some("distributed-shoot".to_owned()),
            library_id: None,
            actor_id: Some(actor("studio-ws")),
            force: true,
        },
        "origin",
        &cfg,
    )
    .unwrap();
    let mut studio_clock = HlcClock::new(actor("studio-ws"), 1_700_000_010_000);
    let aid_studio = asset_id(b"studio-tether-0100");
    let studio_evs = vec![
        CatalogEvent::new(
            studio_clock.tick(1_700_000_010_005),
            CatalogOp::SetDescription {
                asset_id: aid1,
                description: Some("Updated studio caption while field offline".to_owned()),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            studio_clock.tick(1_700_000_010_006),
            CatalogOp::UpsertAsset {
                asset_id: aid_studio,
                byte_len: Some(55_000_000),
                format: Some("CR3".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
    ];
    studio_lib.append_events(&studio_evs).unwrap();
    push_to_remote(&studio_lib, &remote, &cfg).unwrap();

    // Field sync #1 pulls studio batch & pushes field batch
    let rep1 = sync_with_remote(&field_lib, &remote, &cfg).unwrap();
    assert_eq!(rep1.pushed_events, 2);
    assert_eq!(rep1.pulled_events, 2);
    assert!(rep1.converged);
    assert_eq!(rep1.local_assets, 4);
    assert_eq!(field_lib.pending_local_events_count().unwrap(), 0);

    // Sync #2 MUST be an exact idempotent no-op
    let rep2 = sync_with_remote(&field_lib, &remote, &cfg).unwrap();
    assert_eq!(rep2.pushed_events, 0);
    assert_eq!(rep2.pulled_events, 0);
    assert!(rep2.converged);

    // Studio pulls field batch and both stores converge identically
    pull_from_remote(&studio_lib, &remote, &cfg, false).unwrap();
    let merged_local = field_lib.load_state().unwrap();
    let merged_studio = studio_lib.load_state().unwrap();
    assert_eq!(merged_local.active_assets(), merged_studio.active_assets());
    let a1 = merged_studio.get_asset(aid1).unwrap();
    assert!(
        a1.metadata
            .tags
            .contains(&TagPath::parse("Delivery|Hero").unwrap())
    );
    assert_eq!(
        a1.metadata.description.as_deref(),
        Some("Updated studio caption while field offline")
    );
}

#[test]
fn url_redaction_and_secret_hygiene() {
    let raw_uri = "https://photographer:TopSecretPw42@hub.studio.internal:8443/mudroom?token=InlineQuerySecret";
    let redacted = redact_uri_credentials(raw_uri);
    assert!(!redacted.contains("TopSecretPw42"));
    assert!(redacted.contains("[REDACTED]"));
}

#[test]
fn hierarchical_tag_search_and_filter_parity_and_idempotency_across_stores() {
    let tmp = TempDir::new().unwrap();
    let (events, aid1, _aid2) = sample_events("parity");
    let mut state = CatalogState::new("parity-shoot").unwrap();
    state.apply_events(&events).unwrap();

    // SQLite store
    let sqlite = SqliteCatalogStore::open_in_memory().unwrap();
    assert_eq!(sqlite.append_events(&events).unwrap(), events.len());
    // Duplicate idempotent append & conflicting HLC detection
    assert_eq!(sqlite.append_events(&events).unwrap(), 0);
    let mut conflict = events[0].clone();
    conflict.op = CatalogOp::DeleteAsset { asset_id: aid1 };
    assert!(matches!(
        sqlite.append_events(&[conflict.clone()]).unwrap_err(),
        CatalogError::Conflict(_)
    ));

    // P1.6: Pipe-delimited tag query works identically across state and SQLite,
    // and punctuation-only queries return 0 hits across all backends.
    let q_punct = CatalogSearchQuery::new("!!!");
    assert!(search_catalog_state(&state, &q_punct).unwrap().is_empty());
    assert!(sqlite.search_with_query(&q_punct).unwrap().is_empty());

    let q_pipe = CatalogSearchQuery::new("Trip|Japan|Kyoto");
    let hits_state = search_catalog_state(&state, &q_pipe).unwrap();
    let hits_sqlite = sqlite.search_with_query(&q_pipe).unwrap();
    assert_eq!(hits_state.len(), 1);
    assert_eq!(hits_sqlite.len(), 1);
    assert_eq!(hits_sqlite[0].asset_id, aid1);

    // P2.2: Unescaped LIKE wildcards must NOT match in --tag
    let q_wild = CatalogSearchQuery {
        tag: Some("Tri_".to_owned()),
        ..Default::default()
    };
    assert!(sqlite.search_with_query(&q_wild).unwrap().is_empty());

    // P3.2: Empty color_label must NOT match NULL
    let q_empty_color = CatalogSearchQuery {
        color_label: Some(String::new()),
        ..Default::default()
    };
    assert!(sqlite.search_with_query(&q_empty_color).unwrap().is_empty());

    // LibraryStore::init refuses overwrite without --force and clears with --force
    let lib_path = tmp.path().join("force-store.sqlite");
    let lib1 = LibraryStore::init(
        &lib_path,
        LibraryInitOptions {
            catalog_id: Some("parity-shoot".to_owned()),
            library_id: None,
            actor_id: Some(actor("a1")),
            force: false,
        },
    )
    .unwrap();
    let (a1_events, _, _) = sample_events("a1");
    lib1.append_events(&a1_events).unwrap();
    assert!(lib1.pending_local_events_count().unwrap() > 0);
    assert!(matches!(
        LibraryStore::init(
            &lib_path,
            LibraryInitOptions {
                catalog_id: Some("parity-shoot".to_owned()),
                library_id: None,
                actor_id: Some(actor("a2")),
                force: false,
            },
        )
        .err()
        .unwrap(),
        CatalogError::InvalidField { .. }
    ));
    let lib2 = LibraryStore::init(
        &lib_path,
        LibraryInitOptions {
            catalog_id: Some("parity-shoot".to_owned()),
            library_id: None,
            actor_id: Some(actor("a2")),
            force: true,
        },
    )
    .unwrap();
    assert_eq!(lib2.pending_local_events_count().unwrap(), 0);
    assert!(lib2.load_state().unwrap().assets.is_empty());

    // R2 P1.3: to_seed_events_now uses real wall clock >= 1_700_000_000_000 and advances past watermarks
    let seed_now = state.to_seed_events_now(&actor("parity")).unwrap();
    assert!(!seed_now.is_empty());
    assert!(seed_now[0].ts > state.actor_watermarks[&actor("parity")]);
    assert!(seed_now[0].ts.wall_ms >= 1_700_000_000_000);
}

#[test]
fn typed_tags_crdt_tombstones_and_xmp_roundtrip() {
    let aid = asset_id(b"typed-tag-tombstone-xmp-asset");
    let mut c_auto = HlcClock::new(actor("ml-worker"), 1_700_000_000_000);
    let mut c_human = HlcClock::new(actor("editor"), 1_700_000_000_000);

    let k_scene = TagKey::parse_user("semantic.scene").unwrap();
    let k_iso = TagKey::parse_user("exif.iso").unwrap();
    let k_person = TagKey::parse_user("person.alice").unwrap();

    let ev_auto_scene = CatalogEvent::new(
        c_auto.tick(1_700_000_000_010),
        CatalogOp::SetTypedTag {
            asset_id: aid,
            key: k_scene.clone(),
            value: Some(TagValue::Keyword {
                value: "beach".to_owned(),
            }),
            provenance: TagProvenance::Auto {
                model: "siglip2".to_owned(),
                model_version: "v1".to_owned(),
                confidence: 0.72,
            },
        },
    )
    .unwrap();
    let ev_auto_iso = CatalogEvent::new(
        c_auto.tick(1_700_000_000_011),
        CatalogOp::SetTypedTag {
            asset_id: aid,
            key: k_iso.clone(),
            value: Some(TagValue::Number {
                value: 400.0,
                unit: None,
            }),
            provenance: TagProvenance::Auto {
                model: "exif-pass".to_owned(),
                model_version: "v1".to_owned(),
                confidence: 1.0,
            },
        },
    )
    .unwrap();

    // Human rejects semantic.scene at a later HLC timestamp
    let ev_reject_scene = CatalogEvent::new(
        c_human.tick(1_700_000_000_050),
        CatalogOp::SetTypedTag {
            asset_id: aid,
            key: k_scene.clone(),
            value: None,
            provenance: TagProvenance::Rejected {
                actor_id: actor("editor"),
                reason: Some(RejectReason::DismissedAutoTag),
            },
        },
    )
    .unwrap();

    // Older auto re-emission MUST NOT resurrect a rejected tag
    let ev_stale_auto = CatalogEvent::new(
        c_auto.tick(1_700_000_000_020),
        CatalogOp::SetTypedTag {
            asset_id: aid,
            key: k_scene.clone(),
            value: Some(TagValue::Keyword {
                value: "ocean".to_owned(),
            }),
            provenance: TagProvenance::Auto {
                model: "siglip2".to_owned(),
                model_version: "v2".to_owned(),
                confidence: 0.91,
            },
        },
    )
    .unwrap();

    let ev_asset = CatalogEvent::new(
        c_human.tick(1_700_000_000_001),
        CatalogOp::UpsertAsset {
            asset_id: aid,
            byte_len: Some(10_000_000),
            format: Some("RAF".to_owned()),
            pair_key: None,
        },
    )
    .unwrap();
    let ev_person = CatalogEvent::new(
        c_human.tick(1_700_000_000_060),
        CatalogOp::SetTypedTag {
            asset_id: aid,
            key: k_person.clone(),
            value: Some(TagValue::Keyword {
                value: "Alice Kim".to_owned(),
            }),
            provenance: TagProvenance::Human {
                actor_id: actor("editor"),
            },
        },
    )
    .unwrap();

    // Apply in two different orders and verify CRDT convergence
    let mut s1 = CatalogState::new("typed-crdt").unwrap();
    s1.apply_events(&[
        ev_asset.clone(),
        ev_auto_scene.clone(),
        ev_auto_iso.clone(),
        ev_reject_scene.clone(),
        ev_stale_auto.clone(),
        ev_person.clone(),
    ])
    .unwrap();

    let mut s2 = CatalogState::new("typed-crdt").unwrap();
    s2.apply_events(&[
        ev_asset.clone(),
        ev_person.clone(),
        ev_reject_scene.clone(),
        ev_stale_auto.clone(),
        ev_auto_iso.clone(),
        ev_auto_scene.clone(),
    ])
    .unwrap();

    assert_eq!(s1.active_assets(), s2.active_assets());
    let a = s1.get_asset(aid).unwrap();
    assert!(!a.metadata.typed_tags.contains_key(&k_scene));
    assert!(a.metadata.rejected_tags.contains_key(&k_scene));
    assert_eq!(
        a.metadata.typed_tags.get(&k_iso).unwrap().value,
        TagValue::Number {
            value: 400.0,
            unit: None
        }
    );
    assert_eq!(
        a.metadata.typed_tags.get(&k_person).unwrap().value,
        TagValue::Keyword {
            value: "Alice Kim".to_owned()
        }
    );

    // XMP sidecar round-trip preserves typed_tags + rejected_tags losslessly
    let sidecar = XmpSidecar {
        asset_id: Some(aid),
        metadata: a.metadata.clone(),
        ..Default::default()
    };
    let xml = sidecar.to_xml_string().unwrap();
    assert!(xml.contains("mudroom:TypedTag"));
    assert!(xml.contains("mudroom:RejectedTag"));
    let reparsed = XmpSidecar::parse(&xml).unwrap();
    assert_eq!(reparsed.metadata.typed_tags, a.metadata.typed_tags);
    assert_eq!(reparsed.metadata.rejected_tags, a.metadata.rejected_tags);

    // Explicit human SetTypedTag overrides earlier rejection and removes tombstone
    let ev_human_override = CatalogEvent::new(
        c_human.tick(1_700_000_000_100),
        CatalogOp::SetTypedTag {
            asset_id: aid,
            key: k_scene.clone(),
            value: Some(TagValue::Keyword {
                value: "coastal_cliff".to_owned(),
            }),
            provenance: TagProvenance::Human {
                actor_id: actor("editor"),
            },
        },
    )
    .unwrap();
    s1.apply_events(&[ev_human_override]).unwrap();
    let a_after = s1.get_asset(aid).unwrap();
    assert!(a_after.metadata.typed_tags.contains_key(&k_scene));
    assert!(!a_after.metadata.rejected_tags.contains_key(&k_scene));
}

#[test]
fn search_dsl_three_backend_parity_geo_time_provenance_person_and_fts_safety() {
    let mut clock = HlcClock::new(actor("seed"), 1_700_000_000_000);
    let a_kyoto = asset_id(b"parity-kyoto-sunset");
    let a_tokyo = asset_id(b"parity-tokyo-portrait");
    let a_draft = asset_id(b"parity-draft-rejected");

    let ep_nas = EndpointUri::parse("file:///nas/shoots").unwrap();
    let ep_s3 = EndpointUri::parse("s3://studio-archive/raw").unwrap();
    let col_id = CollectionId::parse("col-best-2026").unwrap();

    let events = vec![
        CatalogEvent::new(
            clock.tick(1_700_000_000_001),
            CatalogOp::UpsertAsset {
                asset_id: a_kyoto,
                byte_len: Some(40_000_000),
                format: Some("RAF".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_002),
            CatalogOp::SetTitle {
                asset_id: a_kyoto,
                title: Some("Arashiyama Sunset".to_owned()),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_003),
            CatalogOp::SetRating {
                asset_id: a_kyoto,
                rating: Rating::new(5).unwrap(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_004),
            CatalogOp::SetFlag {
                asset_id: a_kyoto,
                flag: Flag::Pick,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_005),
            CatalogOp::SetColorLabel {
                asset_id: a_kyoto,
                label: Some(ColorLabel::parse("Green").unwrap()),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_006),
            CatalogOp::SetCaptureInfo {
                asset_id: a_kyoto,
                capture_time: Some("2026-06-15T18:30:00Z".to_owned()),
                camera_make: Some("Fujifilm".to_owned()),
                camera_model: Some("X-T5".to_owned()),
                lens: Some("XF 35mm f/1.4".to_owned()),
                orientation: None,
                gps: Some(GpsCoords {
                    latitude: 35.0116,
                    longitude: 135.7681,
                    altitude_m: Some(52.0),
                }),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_009),
            CatalogOp::AddTag {
                asset_id: a_kyoto,
                tag: TagPath::parse("Trip|Japan|Kyoto").unwrap(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_010),
            CatalogOp::UpsertLocation {
                asset_id: a_kyoto,
                binding: LocationBinding {
                    endpoint_uri: ep_nas.clone(),
                    rel_path: RelPath::parse("kyoto/DSCF0001.RAF").unwrap(),
                    role: Default::default(),
                    present: true,
                    byte_len: Some(40_000_000),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_011),
            CatalogOp::UpsertLocation {
                asset_id: a_kyoto,
                binding: LocationBinding {
                    endpoint_uri: ep_s3.clone(),
                    rel_path: RelPath::parse("kyoto/DSCF0001.RAF").unwrap(),
                    role: Default::default(),
                    present: true,
                    byte_len: Some(40_000_000),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_012),
            CatalogOp::SetTypedTag {
                asset_id: a_kyoto,
                key: TagKey::parse_user("exif.iso").unwrap(),
                value: Some(TagValue::Number {
                    value: 100.0,
                    unit: None,
                }),
                provenance: TagProvenance::Auto {
                    model: "exif".to_owned(),
                    model_version: "1".to_owned(),
                    confidence: 1.0,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_013),
            CatalogOp::SetTypedTag {
                asset_id: a_kyoto,
                key: TagKey::parse_user("exif.aperture").unwrap(),
                value: Some(TagValue::Number {
                    value: 2.8,
                    unit: None,
                }),
                provenance: TagProvenance::Auto {
                    model: "exif".to_owned(),
                    model_version: "1".to_owned(),
                    confidence: 1.0,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_014),
            CatalogOp::SetTypedTag {
                asset_id: a_kyoto,
                key: TagKey::parse_user("semantic.scene").unwrap(),
                value: Some(TagValue::Keyword {
                    value: "sunset".to_owned(),
                }),
                provenance: TagProvenance::Auto {
                    model: "siglip2".to_owned(),
                    model_version: "1".to_owned(),
                    confidence: 0.92,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_015),
            CatalogOp::SetTypedTag {
                asset_id: a_kyoto,
                key: TagKey::parse_user("person.alice").unwrap(),
                value: Some(TagValue::Keyword {
                    value: "Alice Kim".to_owned(),
                }),
                provenance: TagProvenance::Human {
                    actor_id: actor("seed"),
                },
            },
        )
        .unwrap(),
        // Asset 2: Tokyo street portrait, rating 3, none, GPS Tokyo, ISO 3200, f/1.4, unnamed_faces=2, 1 offline location
        CatalogEvent::new(
            clock.tick(1_700_000_000_020),
            CatalogOp::UpsertAsset {
                asset_id: a_tokyo,
                byte_len: Some(32_000_000),
                format: Some("NEF".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_021),
            CatalogOp::SetRating {
                asset_id: a_tokyo,
                rating: Rating::new(3).unwrap(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_022),
            CatalogOp::SetCaptureInfo {
                asset_id: a_tokyo,
                capture_time: Some("2025-11-10T09:15:00Z".to_owned()),
                camera_make: Some("Nikon".to_owned()),
                camera_model: Some("Z9".to_owned()),
                lens: Some("NIKKOR Z 85mm f/1.2".to_owned()),
                orientation: None,
                gps: Some(GpsCoords {
                    latitude: 35.6762,
                    longitude: 139.6503,
                    altitude_m: None,
                }),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_025),
            CatalogOp::AddTag {
                asset_id: a_tokyo,
                tag: TagPath::parse("Trip|Japan|Tokyo").unwrap(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_026),
            CatalogOp::UpsertLocation {
                asset_id: a_tokyo,
                binding: LocationBinding {
                    endpoint_uri: ep_nas,
                    rel_path: RelPath::parse("tokyo/DSC_0099.NEF").unwrap(),
                    role: Default::default(),
                    present: false,
                    byte_len: Some(32_000_000),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_027),
            CatalogOp::SetTypedTag {
                asset_id: a_tokyo,
                key: TagKey::parse_user("exif.iso").unwrap(),
                value: Some(TagValue::Number {
                    value: 3200.0,
                    unit: None,
                }),
                provenance: TagProvenance::Auto {
                    model: "exif".to_owned(),
                    model_version: "1".to_owned(),
                    confidence: 1.0,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_028),
            CatalogOp::SetTypedTag {
                asset_id: a_tokyo,
                key: TagKey::parse_user("exif.aperture").unwrap(),
                value: Some(TagValue::Number {
                    value: 1.4,
                    unit: None,
                }),
                provenance: TagProvenance::Auto {
                    model: "exif".to_owned(),
                    model_version: "1".to_owned(),
                    confidence: 1.0,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_029),
            CatalogOp::SetTypedTag {
                asset_id: a_tokyo,
                key: TagKey::parse_user("pass.unnamed_faces").unwrap(),
                value: Some(TagValue::Number {
                    value: 2.0,
                    unit: None,
                }),
                provenance: TagProvenance::Auto {
                    model: "face".to_owned(),
                    model_version: "1".to_owned(),
                    confidence: 0.61,
                },
            },
        )
        .unwrap(),
        // Asset 3: Rejected draft without GPS or title, with rejected semantic tag
        CatalogEvent::new(
            clock.tick(1_700_000_000_030),
            CatalogOp::UpsertAsset {
                asset_id: a_draft,
                byte_len: Some(5_000_000),
                format: Some("JPG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_031),
            CatalogOp::SetFlag {
                asset_id: a_draft,
                flag: Flag::Reject,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_032),
            CatalogOp::SetTypedTag {
                asset_id: a_draft,
                key: TagKey::parse_user("semantic.blur").unwrap(),
                value: None,
                provenance: TagProvenance::Rejected {
                    actor_id: actor("seed"),
                    reason: Some(RejectReason::DismissedAutoTag),
                },
            },
        )
        .unwrap(),
        // Static collection containing a_kyoto
        CatalogEvent::new(
            clock.tick(1_700_000_000_040),
            CatalogOp::UpsertCollection {
                id: col_id.clone(),
                name: "Best 2026".to_owned(),
                parent_id: None,
                role: CollectionRole::Album,
                sort_order: 1,
                smart_query: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_000_041),
            CatalogOp::AddCollectionItem {
                collection_id: col_id,
                item: VariantRef {
                    asset_id: a_kyoto,
                    variant_id: VariantId::parse("master").unwrap(),
                },
                order_key: 0.0,
            },
        )
        .unwrap(),
    ];

    let mut state = CatalogState::new("search-parity").unwrap();
    state.apply_events(&events).unwrap();

    let sqlite = SqliteCatalogStore::open_in_memory().unwrap();
    sqlite
        .rebuild_from_state_and_events(&state, &events)
        .unwrap();

    let cases: &[(&str, &[AssetId])] = &[
        ("rating:>=4 flag:pick", &[a_kyoto]),
        ("rating:3..5", &[a_kyoto, a_tokyo]),
        ("iso:<800 f:<=2.8", &[a_kyoto]),
        ("iso:>=1600", &[a_tokyo]),
        ("captured:2026-06-01..2026-06-30", &[a_kyoto]),
        ("captured:2025", &[a_tokyo]),
        ("near:35.0116,135.7681:15km", &[a_kyoto]),
        ("near:35.6762,139.6503:15km", &[a_tokyo]),
        ("near:35.0116,135.7681:500km", &[a_kyoto, a_tokyo]),
        ("person:\"Alice Kim\"", &[a_kyoto]),
        ("person:alice@human", &[a_kyoto]),
        ("person:*", &[a_kyoto]),
        ("person:unassigned", &[a_tokyo]),
        ("semantic.scene:sunset@auto confidence:>=0.9", &[a_kyoto]),
        ("confidence:<0.7", &[a_tokyo]),
        ("@rejected", &[a_draft]),
        ("has:gps missing:title", &[a_tokyo]),
        ("has:title has:gps", &[a_kyoto]),
        ("copies:>=2 online:true", &[a_kyoto]),
        ("online:false", &[a_tokyo, a_draft]),
        ("col:\"Best 2026\"", &[a_kyoto]),
        ("tag:Trip|Japan|*", &[a_kyoto, a_tokyo]),
        ("(sunset OR nikon) -flag:reject", &[a_kyoto, a_tokyo]),
        ("loc:s3://", &[a_kyoto]),
        ("camera:fuji lens:35mm", &[a_kyoto]),
        ("\"Arashiyama Sunset\"", &[a_kyoto]),
        ("'; DROP TABLE assets; --", &[]),
        ("   ", &[a_kyoto, a_tokyo, a_draft]),
    ];

    for &(dsl, expected_ids) in cases {
        let pred = SmartPredicate::parse_dsl(dsl)
            .unwrap_or_else(|e| panic!("unexpected parse error for `{dsl}`: {e}"));
        let q = CatalogPredicateQuery {
            predicate: pred,
            sort: SearchSort::Id,
            desc: false,
            limit: 50,
            offset: 0,
        };
        let sqlite_hits = sqlite.search_with_predicate(&q).unwrap();
        let state_hits = search_catalog_state_with_predicate(&state, &q).unwrap();
        assert_eq!(
            sqlite_hits, state_hits,
            "SQLite vs CatalogState mismatch for DSL `{dsl}`"
        );
        let got_ids: std::collections::BTreeSet<AssetKey> =
            sqlite_hits.iter().map(|h| AssetKey(h.asset_id)).collect();
        let want_ids: std::collections::BTreeSet<AssetKey> =
            expected_ids.iter().copied().map(AssetKey).collect();
        assert_eq!(got_ids, want_ids, "unexpected hits for DSL `{dsl}`");

        let (_sq_sql, _sq_params) = build_sqlite_predicate_sql(&q).unwrap();
    }

    assert!(SmartPredicate::parse_dsl("NEAR * AND \"unbalanced").is_err());
    for raw_text in ["NEAR * AND \"unbalanced", "!!!"] {
        let q = CatalogPredicateQuery {
            predicate: Some(SmartPredicate::TextQuery(raw_text.to_owned())),
            sort: SearchSort::Id,
            desc: false,
            limit: 50,
            offset: 0,
        };
        let sq = sqlite.search_with_predicate(&q).unwrap();
        let st = search_catalog_state_with_predicate(&state, &q).unwrap();
        assert_eq!(sq, st);
        assert!(sq.is_empty());
    }

    for (sort, desc) in [
        (SearchSort::Captured, false),
        (SearchSort::Captured, true),
        (SearchSort::Rating, false),
        (SearchSort::Rating, true),
        (SearchSort::Id, true),
    ] {
        let q = CatalogPredicateQuery {
            predicate: None,
            sort,
            desc,
            limit: 2,
            offset: 1,
        };
        let sq = sqlite.search_with_predicate(&q).unwrap();
        let st = search_catalog_state_with_predicate(&state, &q).unwrap();
        assert_eq!(sq, st, "sort parity mismatch for {sort:?} desc={desc}");
        assert_eq!(sq.len(), 2);
    }
    let cap_desc = sqlite
        .search_with_predicate(&CatalogPredicateQuery {
            predicate: None,
            sort: SearchSort::Captured,
            desc: true,
            limit: 10,
            offset: 0,
        })
        .unwrap();
    assert_eq!(
        cap_desc.iter().map(|h| h.asset_id).collect::<Vec<_>>(),
        vec![a_kyoto, a_tokyo, a_draft]
    );
}

#[test]
fn r1_regression_sqlite_v1_migration_canonical_tags_and_xmp() {
    use mudroom_catalog::{TagKey, TagProvenance, TagValue, XmpSidecar};

    // Canonical fallback & flag:any / flag:unflagged / has:location / kw.Foo / unsupported wave errors
    let mut state = CatalogState::new("r1-edge").unwrap();
    let aid = asset_id(b"r1-canonical-asset");
    let mut clk = HlcClock::new(actor("ed"), 1_700_000_000_000);
    let ops = vec![
        CatalogEvent::new(
            clk.tick(1_700_000_000_001),
            CatalogOp::UpsertAsset {
                asset_id: aid,
                byte_len: Some(25_000_000),
                format: Some("RAF".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clk.tick(1_700_000_000_002),
            CatalogOp::SetFlag {
                asset_id: aid,
                flag: Flag::Pick,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clk.tick(1_700_000_000_003),
            CatalogOp::SetCaptureInfo {
                asset_id: aid,
                camera_make: Some("Fujifilm".to_owned()),
                camera_model: Some("X-T5".to_owned()),
                lens: None,
                capture_time: Some("2026-06-15T18:30:00Z".to_owned()),
                gps: None,
                orientation: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clk.tick(1_700_000_000_004),
            CatalogOp::AddTag {
                asset_id: aid,
                tag: TagPath::parse("Place|Japan").unwrap(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clk.tick(1_700_000_000_005),
            CatalogOp::SetTypedTag {
                asset_id: aid,
                key: TagKey::parse_user("exif.iso").unwrap(),
                value: Some(TagValue::Number {
                    value: 400.0,
                    unit: None,
                }),
                provenance: TagProvenance::Auto {
                    model: "exif-pass".to_owned(),
                    model_version: "v1".to_owned(),
                    confidence: 1.0,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clk.tick(1_700_000_000_006),
            CatalogOp::SetTypedTag {
                asset_id: aid,
                key: TagKey::parse_user("custom.MyScore").unwrap(),
                value: Some(TagValue::Number {
                    value: -1.5,
                    unit: Some("ev".to_owned()),
                }),
                provenance: TagProvenance::Auto {
                    model: "scorer".to_owned(),
                    model_version: "v2".to_owned(),
                    confidence: 0.91,
                },
            },
        )
        .unwrap(),
    ];
    state.apply_events(&ops).unwrap();
    let asset = state.get_asset(aid).unwrap();

    // Canonical captured & typed iso match via matches_in
    assert!(
        SmartPredicate::parse_dsl("iso:<800 captured:2026-06-01..2026-06-30")
            .unwrap()
            .unwrap()
            .matches_in(&asset, &state)
    );
    // flag:any matches Pick, flag:unflagged does not
    assert!(
        SmartPredicate::parse_dsl("flag:any")
            .unwrap()
            .unwrap()
            .matches_in(&asset, &state)
    );
    assert!(
        !SmartPredicate::parse_dsl("flag:unflagged")
            .unwrap()
            .unwrap()
            .matches_in(&asset, &state)
    );
    // has:location false, missing:location true
    assert!(
        !SmartPredicate::parse_dsl("has:location")
            .unwrap()
            .unwrap()
            .matches_in(&asset, &state)
    );
    assert!(
        SmartPredicate::parse_dsl("missing:location")
            .unwrap()
            .unwrap()
            .matches_in(&asset, &state)
    );
    // tag:Place|Japan and kw.Place|Japan:Place|Japan match canonical tag Place|Japan
    assert!(
        SmartPredicate::parse_dsl("tag:Place|Japan")
            .unwrap()
            .unwrap()
            .matches_in(&asset, &state)
    );
    assert!(
        SmartPredicate::parse_dsl("kw.Place|Japan:Place|Japan")
            .unwrap()
            .unwrap()
            .matches_in(&asset, &state)
    );
    // custom.MyScore matches negative EV value
    assert!(
        SmartPredicate::parse_dsl("custom.MyScore:-1.5")
            .unwrap()
            .unwrap()
            .matches_in(&asset, &state)
    );
    // Wave 2/3 reserved operators return explicit actionable errors; unnamed_faces compiles to pass|unnamed_faces
    assert!(SmartPredicate::parse_dsl("similar:\"sunset\"").is_err());
    assert!(SmartPredicate::parse_dsl("near:Kyoto:10km").is_err());
    assert!(SmartPredicate::parse_dsl("unnamed_faces:>0").is_ok());

    // 3. XMP round-trip preserves exact TagKey (custom|MyScore) + negative value + Auto provenance
    let sidecar = XmpSidecar {
        asset_id: Some(aid),
        metadata: asset.metadata.clone(),
        ..Default::default()
    };
    let xmp_xml = sidecar.to_xml_string().unwrap();
    let parsed_xmp = XmpSidecar::parse(&xmp_xml).unwrap();
    let rt_entry = parsed_xmp
        .metadata
        .typed_tags
        .get(&TagKey::parse_user("custom.MyScore").unwrap())
        .expect("custom|MyScore preserved across XMP");
    assert_eq!(
        rt_entry.value,
        TagValue::Number {
            value: -1.5,
            unit: Some("ev".to_owned()),
        }
    );

    // 4. SQLite v1 -> v2 in-place migration & stale cache recovery
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("legacy.sqlite");
    let store = SqliteCatalogStore::open(&db_path).unwrap();
    store.rebuild_from_state(&state).unwrap();
    drop(store);

    // Simulate a v1 cache DB (empty typed_tags + schema_version='1')
    {
        let raw = rusqlite::Connection::open(&db_path).unwrap();
        raw.execute("DELETE FROM typed_tags", []).unwrap();
        raw.execute(
            "INSERT OR REPLACE INTO catalog_meta (key, value) VALUES ('schema_version', '1')",
            [],
        )
        .unwrap();
    }
    let migrated = SqliteCatalogStore::open(&db_path).unwrap();
    let iso_hits = migrated
        .search_with_predicate(&CatalogPredicateQuery {
            predicate: SmartPredicate::parse_dsl("iso:<800 custom.MyScore:-1.5").unwrap(),
            sort: SearchSort::Id,
            desc: false,
            limit: 10,
            offset: 0,
        })
        .unwrap();
    assert_eq!(iso_hits.len(), 1);
    assert_eq!(iso_hits[0].asset_id, aid);

    // 5. R2 P1.1 & P2.1: UTF-8 PersonMatch safety, pinned Confirm, Auto vs legacy Human kw,
    //    tag:Place|*@human, evaluate_smart_collection with col:, captured:!=date
    let mut r2_state = CatalogState::new("r2-edge").unwrap();
    let r2_aid = asset_id(b"r2-utf8-person-asset");
    let mut r2_clk = HlcClock::new(actor("ed2"), 1_700_000_000_000);
    let mut ml_clk = HlcClock::new(actor("ml2"), 1_700_000_000_000);
    r2_state
        .apply_events(&[
            CatalogEvent::new(
                r2_clk.tick(1_700_000_000_010),
                CatalogOp::UpsertAsset {
                    asset_id: r2_aid,
                    byte_len: Some(1024),
                    format: Some("RAF".to_owned()),
                    pair_key: None,
                },
            )
            .unwrap(),
            CatalogEvent::new(
                r2_clk.tick(1_700_000_000_011),
                CatalogOp::SetCaptureInfo {
                    asset_id: r2_aid,
                    capture_time: Some("2026-06-01T12:00:00Z".to_owned()),
                    camera_make: None,
                    camera_model: None,
                    lens: None,
                    gps: None,
                    orientation: None,
                },
            )
            .unwrap(),
            CatalogEvent::new(
                r2_clk.tick(1_700_000_000_012),
                CatalogOp::AddTag {
                    asset_id: r2_aid,
                    tag: TagPath::parse("street").unwrap(),
                },
            )
            .unwrap(),
            CatalogEvent::new(
                r2_clk.tick(1_700_000_000_013),
                CatalogOp::AddTag {
                    asset_id: r2_aid,
                    tag: TagPath::parse("Place|Japan").unwrap(),
                },
            )
            .unwrap(),
            CatalogEvent::new(
                ml_clk.tick(1_700_000_000_020),
                CatalogOp::SetTypedTag {
                    asset_id: r2_aid,
                    key: TagKey::parse_user("kw.street").unwrap(),
                    value: Some(TagValue::Keyword {
                        value: "street".to_owned(),
                    }),
                    provenance: TagProvenance::Auto {
                        model: "clip".to_owned(),
                        model_version: "v1".to_owned(),
                        confidence: 0.8,
                    },
                },
            )
            .unwrap(),
            CatalogEvent::new(
                r2_clk.tick(1_700_000_000_021),
                CatalogOp::SetTypedTag {
                    asset_id: r2_aid,
                    key: TagKey::parse_user("person.山田太郎").unwrap(),
                    value: Some(TagValue::Keyword {
                        value: "山田太郎".to_owned(),
                    }),
                    provenance: TagProvenance::Human {
                        actor_id: actor("ed2"),
                    },
                },
            )
            .unwrap(),
            CatalogEvent::new(
                ml_clk.tick(1_700_000_000_022),
                CatalogOp::SetTypedTag {
                    asset_id: r2_aid,
                    key: TagKey::parse_user("person.CLUSTER:c1").unwrap(),
                    value: Some(TagValue::Keyword {
                        value: "CLUSTER:c1".to_owned(),
                    }),
                    provenance: TagProvenance::Auto {
                        model: "face".to_owned(),
                        model_version: "v1".to_owned(),
                        confidence: 0.9,
                    },
                },
            )
            .unwrap(),
            CatalogEvent::new(
                ml_clk.tick(1_700_000_000_030),
                CatalogOp::SetTypedTag {
                    asset_id: r2_aid,
                    key: TagKey::parse_user("semantic.scene").unwrap(),
                    value: Some(TagValue::Keyword {
                        value: "beach".to_owned(),
                    }),
                    provenance: TagProvenance::Auto {
                        model: "siglip".to_owned(),
                        model_version: "v1".to_owned(),
                        confidence: 0.7,
                    },
                },
            )
            .unwrap(),
            CatalogEvent::new(
                r2_clk.tick(1_700_000_000_040),
                CatalogOp::EditTypedTagProvenance {
                    asset_id: r2_aid,
                    key: TagKey::parse_user("semantic.scene").unwrap(),
                    action: mudroom_catalog::TypedTagProvenanceAction::Confirm {
                        actor_id: actor("ed2"),
                        value: TagValue::Keyword {
                            value: "beach".to_owned(),
                        },
                    },
                },
            )
            .unwrap(),
            // Later Auto emission MUST NOT overwrite pinned confirmed Human tag
            CatalogEvent::new(
                ml_clk.tick(1_700_000_000_050),
                CatalogOp::SetTypedTag {
                    asset_id: r2_aid,
                    key: TagKey::parse_user("semantic.scene").unwrap(),
                    value: Some(TagValue::Keyword {
                        value: "parking_lot".to_owned(),
                    }),
                    provenance: TagProvenance::Auto {
                        model: "siglip".to_owned(),
                        model_version: "v2".to_owned(),
                        confidence: 0.99,
                    },
                },
            )
            .unwrap(),
            CatalogEvent::new(
                r2_clk.tick(1_700_000_000_060),
                CatalogOp::UpsertCollection {
                    id: CollectionId::parse("fav-col").unwrap(),
                    name: "Favorites".to_owned(),
                    parent_id: None,
                    role: CollectionRole::Album,
                    sort_order: 0,
                    smart_query: None,
                },
            )
            .unwrap(),
            CatalogEvent::new(
                r2_clk.tick(1_700_000_000_061),
                CatalogOp::AddCollectionItem {
                    collection_id: CollectionId::parse("fav-col").unwrap(),
                    item: VariantRef::master(r2_aid),
                    order_key: 1.0,
                },
            )
            .unwrap(),
            CatalogEvent::new(
                r2_clk.tick(1_700_000_000_062),
                CatalogOp::UpsertCollection {
                    id: CollectionId::parse("smart-fav").unwrap(),
                    name: "Smart Fav".to_owned(),
                    parent_id: None,
                    role: CollectionRole::SmartAlbum,
                    sort_order: 1,
                    smart_query: SmartPredicate::parse_dsl("col:Favorites").unwrap(),
                },
            )
            .unwrap(),
        ])
        .unwrap();

    let r2_asset = r2_state.get_asset(r2_aid).unwrap();
    // UTF-8 person key + CLUSTER:c1 do not panic and match cleanly
    assert!(
        SmartPredicate::parse_dsl("person:* person:unassigned")
            .unwrap()
            .unwrap()
            .matches_in(&r2_asset, &r2_state)
    );
    // Pinned Confirm stayed "beach" with Human provenance
    let scene_entry = r2_asset
        .metadata
        .typed_tags
        .get(&TagKey::parse_user("semantic.scene").unwrap())
        .unwrap();
    assert_eq!(
        scene_entry.value,
        TagValue::Keyword {
            value: "beach".to_owned()
        }
    );
    assert!(matches!(
        scene_entry.provenance,
        TagProvenance::Human { .. }
    ));
    // Legacy Human kw tag ("street") not downgraded by Auto
    assert!(
        SmartPredicate::parse_dsl("tag:street@human tag:Place|*@human")
            .unwrap()
            .unwrap()
            .matches_in(&r2_asset, &r2_state)
    );
    // captured:!=2026-06-01 excludes 2026-06-01T12:00:00Z
    assert!(
        !SmartPredicate::parse_dsl("captured:!=2026-06-01")
            .unwrap()
            .unwrap()
            .matches_in(&r2_asset, &r2_state)
    );
    // evaluate_smart_collection resolves collections (`col:Favorites`)
    assert_eq!(
        r2_state
            .evaluate_smart_collection(&CollectionId::parse("smart-fav").unwrap())
            .unwrap()
            .into_iter()
            .map(|a| a.id)
            .collect::<Vec<_>>(),
        vec![r2_aid]
    );
}

#[test]
fn incremental_append_events_is_o_delta_and_matches_full_rebuild() {
    let store = SqliteCatalogStore::open_in_memory().unwrap();
    let mut clock = HlcClock::new(actor("inc"), 1_700_000_000_000);
    let mut seed_events = Vec::new();
    let mut ids = Vec::new();
    for i in 0..100usize {
        let aid = asset_id(format!("asset-{i:04}").as_bytes());
        ids.push(aid);
        seed_events.push(
            CatalogEvent::new(
                clock.tick(1_700_000_000_000 + i as i64 * 10),
                CatalogOp::UpsertAsset {
                    asset_id: aid,
                    byte_len: Some(1_000 + i as u64),
                    format: Some("DNG".to_owned()),
                    pair_key: None,
                },
            )
            .unwrap(),
        );
        seed_events.push(
            CatalogEvent::new(
                clock.tick(1_700_000_000_001 + i as i64 * 10),
                CatalogOp::SetTitle {
                    asset_id: aid,
                    title: Some(format!("Frame {i:04}")),
                },
            )
            .unwrap(),
        );
    }
    store.append_events(&seed_events).unwrap();

    // Verify incremental single-asset delta updates only touched rows (O(Δ), NOT O(N) 100-asset rewrite)
    let dirty_aid = ids[42];
    let delta_ev = CatalogEvent::new(
        clock.tick(1_700_000_010_000),
        CatalogOp::AddTag {
            asset_id: dirty_aid,
            tag: TagPath::parse("Status|HeroShot").unwrap(),
        },
    )
    .unwrap();
    let (inserted, total_row_changes) = store
        .append_events_with_change_count(std::slice::from_ref(&delta_ev))
        .unwrap();
    assert_eq!(inserted, 1);
    assert!(
        total_row_changes < 40,
        "expected O(Δ) row changes (<40) for 100-asset store, got {total_row_changes}"
    );

    // Also test alias promotion + tombstone + collection incremental parity
    let extra_evs = vec![
        CatalogEvent::new(
            clock.tick(1_700_000_010_005),
            CatalogOp::UpsertCollection {
                id: CollectionId::parse("hero-set").unwrap(),
                name: "Hero Set".to_owned(),
                parent_id: None,
                role: CollectionRole::Album,
                sort_order: 1,
                smart_query: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_010_006),
            CatalogOp::AddCollectionItem {
                collection_id: CollectionId::parse("hero-set").unwrap(),
                item: VariantRef {
                    asset_id: dirty_aid,
                    variant_id: VariantId::master(),
                },
                order_key: 1.0,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_010_007),
            CatalogOp::PromoteAsset {
                from_id: ids[10],
                to_id: dirty_aid,
                reason: Some("test promote".to_owned()),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(1_700_000_010_008),
            CatalogOp::DeleteAsset { asset_id: ids[99] },
        )
        .unwrap(),
    ];
    store.append_events(&extra_evs).unwrap();

    // Compare incremental SQLite store vs fresh in-memory CatalogState + rebuild_from_state
    let mut full_events = seed_events;
    full_events.push(delta_ev);
    full_events.extend(extra_evs);
    let mut expected_state = CatalogState::new("mudroom").unwrap();
    expected_state.apply_events(&full_events).unwrap();
    let rebuilt_store = SqliteCatalogStore::open_in_memory().unwrap();
    rebuilt_store
        .rebuild_from_state_and_events(&expected_state, &full_events)
        .unwrap();

    let inc_state = store.load_state().unwrap();
    assert_eq!(inc_state.active_assets(), expected_state.active_assets());
    assert_eq!(
        inc_state.active_collections(),
        expected_state.active_collections()
    );
    assert_eq!(inc_state.aliases, expected_state.aliases);
    assert_eq!(
        store
            .search_with_query(&CatalogSearchQuery::new("HeroShot"))
            .unwrap(),
        rebuilt_store
            .search_with_query(&CatalogSearchQuery::new("HeroShot"))
            .unwrap()
    );
    assert_eq!(
        store
            .search_with_query(&CatalogSearchQuery::new("Frame 0099"))
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn local_sqlite_isolation_survives_library_wipe_and_pull_rebuild() {
    let tmp = TempDir::new().unwrap();
    let lib_path = tmp.path().join("studio/library.sqlite");
    let local_path = local_sqlite_path_for(&lib_path);
    let remote_dir = tmp.path().join("remote-store");
    fs::create_dir_all(&remote_dir).unwrap();
    let remote = RepoRemote {
        name: "origin".to_owned(),
        catalog_id: "iso-cat".to_owned(),
        kind: RepoBackendKind::TransportBundle,
        redacted_uri: format!("file://{}", remote_dir.display()),
        auth_env: None,
        role: RepoRole::PrimaryHub,
        auto_sync: true,
        priority: 10,
    };
    let cfg = MudroomConfig::default();

    let lib = LibraryStore::init(
        &lib_path,
        LibraryInitOptions {
            catalog_id: Some("iso-cat".to_owned()),
            library_id: None,
            actor_id: Some(actor("studio")),
            force: true,
        },
    )
    .unwrap();
    assert!(local_path.is_file());

    // Populate machine-local state in local.sqlite (WalUploadQueue, ReadThroughMediaCache, WatcherSpec, RepoRemote)
    lib.upsert_repo_remote(&remote).unwrap();
    let w_id = WatcherId::parse("w-card").unwrap();
    lib.upsert_watcher_spec(&WatcherSpec {
        id: w_id.clone(),
        name: "Card Drop".to_owned(),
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
    let wal = lib.wal_upload_queue().unwrap();
    wal.enqueue(EnqueueWalUpload {
        id: None,
        source_path: tmp.path().join("src.dng"),
        asset_id: None,
        dest_uri: EndpointUri::parse("s3://bucket").unwrap(),
        dest_key: RelPath::parse("dest.dng").unwrap(),
        collision: CollisionPolicy::SkipIfSameHash,
        expected_bytes: Some(42),
        expected_blake3: None,
    })
    .unwrap();
    let (events, aid1, _) = sample_events("studio");
    lib.append_events(&events).unwrap();
    let cache_dir = tmp.path().join("media-cache");
    let rt_cache = lib.read_through_cache(&cache_dir, 1024 * 1024).unwrap();
    rt_cache
        .put_bytes(
            aid1,
            mudroom_core::CacheTier::EmbeddedPreview,
            b"preview-bytes",
            false,
        )
        .unwrap();
    push_to_remote(&lib, &remote, &cfg).unwrap();
    drop(wal);
    drop(rt_cache);
    drop(lib);

    // Wipe library.sqlite completely (leaving local.sqlite intact)
    fs::remove_file(&lib_path).unwrap();
    for suffix in ["-wal", "-shm"] {
        let p = tmp
            .path()
            .join("studio")
            .join(format!("library.sqlite{suffix}"));
        if p.exists() {
            fs::remove_file(p).unwrap();
        }
    }

    // Reopen library.sqlite + pull --rebuild from remote; machine-local state in local.sqlite MUST survive!
    let lib2 = LibraryStore::open(&lib_path).unwrap();
    pull_from_remote(&lib2, &remote, &cfg, true).unwrap();
    assert!(lib2.load_state().unwrap().get_asset(aid1).is_some());
    assert_eq!(lib2.list_repo_remotes().unwrap().len(), 1);
    assert_eq!(lib2.list_watcher_specs().unwrap().len(), 1);
    assert_eq!(lib2.list_watcher_specs().unwrap()[0].id, w_id);
    assert_eq!(lib2.wal_upload_queue().unwrap().pending_count().unwrap(), 1);
    let rt_cache2 = lib2.read_through_cache(&cache_dir, 1024 * 1024).unwrap();
    assert!(
        rt_cache2
            .get(aid1, mudroom_core::CacheTier::EmbeddedPreview)
            .unwrap()
            .is_some()
    );
}

#[test]
fn option_d_op_files_256_shard_ckpt_multi_hop_relay_gc_and_conflict_detection() {
    let tmp = TempDir::new().unwrap();
    let remote1_dir = tmp.path().join("remote-cloud");
    let remote2_dir = tmp.path().join("remote-usb-relay");
    fs::create_dir_all(&remote1_dir).unwrap();
    fs::create_dir_all(&remote2_dir).unwrap();
    let cfg = MudroomConfig::default();

    let r1 = RepoRemote {
        name: "cloud".to_owned(),
        catalog_id: "relay-cat".to_owned(),
        kind: RepoBackendKind::TransportBundle,
        redacted_uri: format!("file://{}", remote1_dir.display()),
        auth_env: None,
        role: RepoRole::PrimaryHub,
        auto_sync: true,
        priority: 10,
    };
    let r2 = RepoRemote {
        name: "usb".to_owned(),
        catalog_id: "relay-cat".to_owned(),
        kind: RepoBackendKind::TransportBundle,
        redacted_uri: format!("file://{}", remote2_dir.display()),
        auth_env: None,
        role: RepoRole::ReadWriteMirror,
        auto_sync: false,
        priority: 20,
    };

    // 1. Device A creates 2 assets and pushes op-file to remote1 (cloud)
    let lib_a = LibraryStore::init(
        tmp.path().join("a/library.sqlite"),
        LibraryInitOptions {
            catalog_id: Some("relay-cat".to_owned()),
            library_id: None,
            actor_id: Some(actor("dev-a")),
            force: true,
        },
    )
    .unwrap();
    let (evs_a, aid1, _) = sample_events("dev-a");
    lib_a.append_events(&evs_a).unwrap();
    let push_a = push_to_remote(&lib_a, &r1, &cfg).unwrap();
    assert_eq!(push_a.pushed_batches, 1);
    assert!(remote1_dir.join(STORE_MANIFEST_NAME).is_file());
    let op_dir_a = remote1_dir.join(STORE_OPS_DIR).join("dev-a");
    let op_files: Vec<_> = fs::read_dir(&op_dir_a)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(op_files.len(), 1);
    assert!(op_files[0].starts_with("000000000001-"));
    assert!(op_files[0].ends_with(".ndjson.gz"));

    // 2. Laptop (Device B) pulls from cloud and relays cached op-files to USB (multi-hop!)
    let (lib_b, _) = clone_from_remote(
        &r1.redacted_uri,
        tmp.path().join("b/library.sqlite"),
        LibraryInitOptions {
            catalog_id: None,
            library_id: None,
            actor_id: Some(actor("dev-b")),
            force: true,
        },
        "cloud",
        &cfg,
    )
    .unwrap();
    let push_usb = push_to_remote(&lib_b, &r2, &cfg).unwrap();
    assert_eq!(push_usb.pushed_batches, 1);
    assert!(remote2_dir.join(STORE_OPS_DIR).join("dev-a").is_dir());

    // 3. Studio (Device C) clones purely from USB relay
    let (lib_c, _) = clone_from_remote(
        &r2.redacted_uri,
        tmp.path().join("c/library.sqlite"),
        LibraryInitOptions {
            catalog_id: None,
            library_id: None,
            actor_id: Some(actor("dev-c")),
            force: true,
        },
        "usb",
        &cfg,
    )
    .unwrap();
    assert_eq!(lib_c.load_state().unwrap().active_assets().len(), 2);

    // 4. GC compacts into 256-shard ckpt/<epoch>/ + prunes old remote ops & local flushed events
    let gc_rep = gc_store(&lib_a, Some(&r1), 0, &cfg).unwrap();
    let ckpt_rel = gc_rep.checkpoint_prefix.unwrap();
    assert!(remote1_dir.join(&ckpt_rel).join("manifest.json").is_file());
    assert!(
        remote1_dir
            .join(&ckpt_rel)
            .join("globals.ndjson.gz")
            .is_file()
    );
    assert!(gc_rep.shards_written >= 1);
    assert_eq!(gc_rep.remote_ops_pruned, 1);
    assert!(gc_rep.local_events_pruned > 0);
    assert!(remote1_dir.join(STORE_CKPT_DIR).is_dir());

    // Device A emits post-checkpoint delta -> Device D clones from checkpoint + post-ckpt delta
    let mut clk_a = HlcClock::new(actor("dev-a"), 1_700_000_020_000);
    lib_a
        .append_events(&[CatalogEvent::new(
            clk_a.tick(1_700_000_020_001),
            CatalogOp::SetRating {
                asset_id: aid1,
                rating: Rating::new(5).unwrap(),
            },
        )
        .unwrap()])
        .unwrap();
    push_to_remote(&lib_a, &r1, &cfg).unwrap();
    let (lib_d, clone_d) = clone_from_remote(
        &r1.redacted_uri,
        tmp.path().join("d/library.sqlite"),
        LibraryInitOptions {
            catalog_id: None,
            library_id: None,
            actor_id: Some(actor("dev-d")),
            force: true,
        },
        "cloud",
        &cfg,
    )
    .unwrap();
    assert!(clone_d.checkpoint_applied);
    assert_eq!(
        lib_d
            .load_state()
            .unwrap()
            .get_asset(aid1)
            .unwrap()
            .metadata
            .rating,
        Rating::new(5).unwrap()
    );

    // 5. Duplicate actor_id / same-(actor, seq)-different-hash conflict detection!
    let conflict_dir = tmp.path().join("remote-conflict");
    fs::create_dir_all(&conflict_dir).unwrap();
    let rc = RepoRemote {
        name: "conflict".to_owned(),
        catalog_id: "relay-cat".to_owned(),
        kind: RepoBackendKind::TransportBundle,
        redacted_uri: format!("file://{}", conflict_dir.display()),
        auth_env: None,
        role: RepoRole::PrimaryHub,
        auto_sync: false,
        priority: 30,
    };
    let lib_dup1 = LibraryStore::init(
        tmp.path().join("dup1/library.sqlite"),
        LibraryInitOptions {
            catalog_id: Some("relay-cat".to_owned()),
            library_id: None,
            actor_id: Some(actor("shared-actor")),
            force: true,
        },
    )
    .unwrap();
    let mut clk1 = HlcClock::new(actor("shared-actor"), 1_700_000_030_000);
    lib_dup1
        .append_events(&[CatalogEvent::new(
            clk1.tick(1_700_000_030_001),
            CatalogOp::UpsertAsset {
                asset_id: asset_id(b"dup1"),
                byte_len: Some(10),
                format: Some("DNG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap()])
        .unwrap();
    push_to_remote(&lib_dup1, &rc, &cfg).unwrap();

    let lib_dup2 = LibraryStore::init(
        tmp.path().join("dup2/library.sqlite"),
        LibraryInitOptions {
            catalog_id: Some("relay-cat".to_owned()),
            library_id: None,
            actor_id: Some(actor("shared-actor")),
            force: true,
        },
    )
    .unwrap();
    let mut clk2 = HlcClock::new(actor("shared-actor"), 1_700_000_040_000);
    lib_dup2
        .append_events(&[CatalogEvent::new(
            clk2.tick(1_700_000_040_001),
            CatalogOp::UpsertAsset {
                asset_id: asset_id(b"dup2-different-payload"),
                byte_len: Some(20),
                format: Some("DNG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap()])
        .unwrap();
    let err = push_to_remote(&lib_dup2, &rc, &cfg).unwrap_err();
    assert!(matches!(err, CatalogError::Conflict(_)));

    // Duplicate actor_id must also fail on sync_with_remote (not silently adopt remote seq).
    let sync_err = sync_with_remote(&lib_dup2, &rc, &cfg).unwrap_err();
    assert!(matches!(sync_err, CatalogError::Conflict(_)));
}

#[test]
fn pull_rebuild_on_existing_sqlite_preserves_unflushed_and_restores_post_ckpt_ops() {
    let tmp = TempDir::new().unwrap();
    let remote_dir = tmp.path().join("remote");
    fs::create_dir_all(&remote_dir).unwrap();
    let cfg = MudroomConfig::default();
    let r = RepoRemote {
        name: "origin".to_owned(),
        catalog_id: "reb-cat".to_owned(),
        kind: RepoBackendKind::TransportBundle,
        redacted_uri: format!("file://{}", remote_dir.display()),
        auth_env: None,
        role: RepoRole::PrimaryHub,
        auto_sync: true,
        priority: 10,
    };
    let lib = LibraryStore::init(
        tmp.path().join("lib/library.sqlite"),
        LibraryInitOptions {
            catalog_id: Some("reb-cat".to_owned()),
            library_id: None,
            actor_id: Some(actor("dev")),
            force: true,
        },
    )
    .unwrap();
    let (evs, aid1, _) = sample_events("dev");
    lib.append_events(&evs).unwrap();
    push_to_remote(&lib, &r, &cfg).unwrap();

    // Local unflushed edit added after push
    let aid_local = asset_id(b"local-unflushed");
    let mut clk = HlcClock::new(actor("dev"), 1_700_000_050_000);
    lib.append_events(&[CatalogEvent::new(
        clk.tick(1_700_000_050_001),
        CatalogOp::UpsertAsset {
            asset_id: aid_local,
            byte_len: Some(123),
            format: Some("DNG".to_owned()),
            pair_key: None,
        },
    )
    .unwrap()])
        .unwrap();

    // pull --rebuild WITHOUT deleting library.sqlite
    let rep = pull_from_remote(&lib, &r, &cfg, true).unwrap();
    assert_eq!(rep.pulled_batches, 1);
    let st = lib.load_state().unwrap();
    assert!(st.get_asset(aid1).is_some());
    assert!(st.get_asset(aid_local).is_some());
    assert_eq!(st.active_assets().len(), 3);
}

#[test]
fn multi_remote_gc_retains_unreplicated_bytes_and_pushes_checkpoint_without_gaps() {
    let tmp = TempDir::new().unwrap();
    let cloud_dir = tmp.path().join("cloud");
    let usb_dir = tmp.path().join("usb");
    fs::create_dir_all(&cloud_dir).unwrap();
    fs::create_dir_all(&usb_dir).unwrap();
    let cfg = MudroomConfig::default();
    let cloud = RepoRemote {
        name: "cloud".to_owned(),
        catalog_id: "multi-cat".to_owned(),
        kind: RepoBackendKind::TransportBundle,
        redacted_uri: format!("file://{}", cloud_dir.display()),
        auth_env: None,
        role: RepoRole::PrimaryHub,
        auto_sync: true,
        priority: 10,
    };
    let usb = RepoRemote {
        name: "usb".to_owned(),
        catalog_id: "multi-cat".to_owned(),
        kind: RepoBackendKind::TransportBundle,
        redacted_uri: format!("file://{}", usb_dir.display()),
        auth_env: None,
        role: RepoRole::ReadWriteMirror,
        auto_sync: false,
        priority: 20,
    };
    let lib = LibraryStore::init(
        tmp.path().join("lib/library.sqlite"),
        LibraryInitOptions {
            catalog_id: Some("multi-cat".to_owned()),
            library_id: None,
            actor_id: Some(actor("dev")),
            force: true,
        },
    )
    .unwrap();
    lib.upsert_repo_remote(&cloud).unwrap();
    lib.upsert_repo_remote(&usb).unwrap();

    // seq=1 pushed to cloud + usb
    let (evs1, aid1, _) = sample_events("dev");
    lib.append_events(&evs1).unwrap();
    push_to_remote(&lib, &cloud, &cfg).unwrap();
    push_to_remote(&lib, &usb, &cfg).unwrap();

    // seq=2 pushed only to cloud, then gc cloud
    let mut clk = HlcClock::new(actor("dev"), 1_700_000_060_000);
    lib.append_events(&[CatalogEvent::new(
        clk.tick(1_700_000_060_001),
        CatalogOp::SetRating {
            asset_id: aid1,
            rating: Rating::new(4).unwrap(),
        },
    )
    .unwrap()])
        .unwrap();
    push_to_remote(&lib, &cloud, &cfg).unwrap();
    let gc_rep = gc_store(&lib, Some(&cloud), 0, &cfg).unwrap();
    // seq=2 cached gz_bytes must NOT be pruned because usb is only at seq=1!
    assert_eq!(gc_rep.local_cache_pruned, 1);

    // Pushing to usb delivers seq=2 cleanly!
    let push_usb = push_to_remote(&lib, &usb, &cfg).unwrap();
    assert_eq!(push_usb.pushed_batches, 1);

    // Cloning from cloud (after gc) with --actor dev-clone then pushing emits seq=3 (not seq=1!)
    let (lib_clone, _) = clone_from_remote(
        &cloud.redacted_uri,
        tmp.path().join("clone/library.sqlite"),
        LibraryInitOptions {
            catalog_id: None,
            library_id: None,
            actor_id: Some(actor("dev")),
            force: true,
        },
        "cloud",
        &cfg,
    )
    .unwrap();
    lib_clone
        .append_events(&[CatalogEvent::new(
            clk.tick(1_700_000_070_001),
            CatalogOp::SetRating {
                asset_id: aid1,
                rating: Rating::new(5).unwrap(),
            },
        )
        .unwrap()])
        .unwrap();
    push_to_remote(&lib_clone, &cloud, &cfg).unwrap();
    let ops_on_cloud: Vec<_> = fs::read_dir(cloud_dir.join(STORE_OPS_DIR).join("dev"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(ops_on_cloud.len(), 1);
    assert!(ops_on_cloud[0].starts_with("000000000003-"));
}

#[test]
fn pull_applies_checkpoint_when_actor_a_pruned_and_actor_b_has_ops() {
    let tmp = TempDir::new().unwrap();
    let remote_dir = tmp.path().join("remote");
    fs::create_dir_all(&remote_dir).unwrap();
    let cfg = MudroomConfig::default();
    let r = RepoRemote {
        name: "origin".to_owned(),
        catalog_id: "ab-cat".to_owned(),
        kind: RepoBackendKind::TransportBundle,
        redacted_uri: format!("file://{}", remote_dir.display()),
        auth_env: None,
        role: RepoRole::PrimaryHub,
        auto_sync: true,
        priority: 10,
    };

    let lib_a = LibraryStore::init(
        tmp.path().join("a/library.sqlite"),
        LibraryInitOptions {
            catalog_id: Some("ab-cat".to_owned()),
            library_id: None,
            actor_id: Some(actor("actor-a")),
            force: true,
        },
    )
    .unwrap();
    let (evs_a, aid_a, _) = sample_events("actor-a");
    lib_a.append_events(&evs_a).unwrap();
    push_to_remote(&lib_a, &r, &cfg).unwrap();
    gc_store(&lib_a, Some(&r), 0, &cfg).unwrap();

    let lib_b = LibraryStore::init(
        tmp.path().join("b/library.sqlite"),
        LibraryInitOptions {
            catalog_id: Some("ab-cat".to_owned()),
            library_id: None,
            actor_id: Some(actor("actor-b")),
            force: true,
        },
    )
    .unwrap();
    let mut clk_b = HlcClock::new(actor("actor-b"), 1_700_000_080_000);
    let aid_b = asset_id(b"from-b");
    lib_b
        .append_events(&[CatalogEvent::new(
            clk_b.tick(1_700_000_080_001),
            CatalogOp::UpsertAsset {
                asset_id: aid_b,
                byte_len: Some(10),
                format: Some("DNG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap()])
        .unwrap();
    push_to_remote(&lib_b, &r, &cfg).unwrap();

    // Actor C starts empty and pulls with fresh_clone=false: must get BOTH A's ckpt AND B's op!
    let lib_c = LibraryStore::init(
        tmp.path().join("c/library.sqlite"),
        LibraryInitOptions {
            catalog_id: Some("ab-cat".to_owned()),
            library_id: None,
            actor_id: Some(actor("actor-c")),
            force: true,
        },
    )
    .unwrap();
    let rep_c = pull_from_remote(&lib_c, &r, &cfg, false).unwrap();
    assert!(rep_c.checkpoint_applied);
    let st_c = lib_c.load_state().unwrap();
    assert!(st_c.get_asset(aid_a).is_some());
    assert!(st_c.get_asset(aid_b).is_some());
    assert_eq!(st_c.active_assets().len(), 3);
}

#[test]
fn incremental_alias_normalization_and_merged_actor_push() {
    let tmp = TempDir::new().unwrap();
    let remote_dir = tmp.path().join("remote");
    fs::create_dir_all(&remote_dir).unwrap();
    let cfg = MudroomConfig::default();
    let r = RepoRemote {
        name: "origin".to_owned(),
        catalog_id: "alias-cat".to_owned(),
        kind: RepoBackendKind::TransportBundle,
        redacted_uri: format!("file://{}", remote_dir.display()),
        auth_env: None,
        role: RepoRole::PrimaryHub,
        auto_sync: true,
        priority: 10,
    };

    let lib1 = LibraryStore::init(
        tmp.path().join("l1/library.sqlite"),
        LibraryInitOptions {
            catalog_id: Some("alias-cat".to_owned()),
            library_id: None,
            actor_id: Some(actor("a1")),
            force: true,
        },
    )
    .unwrap();
    let s_id = asset_id(b"surrogate-s");
    let c_id = asset_id(b"canonical-c");
    let mut clk1 = HlcClock::new(actor("a1"), 1_700_000_090_000);
    lib1.append_events(&[CatalogEvent::new(
        clk1.tick(1_700_000_090_001),
        CatalogOp::UpsertAsset {
            asset_id: s_id,
            byte_len: Some(10),
            format: Some("JPEG".to_owned()),
            pair_key: None,
        },
    )
    .unwrap()])
        .unwrap();

    // lib2 promotes s_id -> c_id, gc's checkpoint to remote, and lib1 pulls checkpoint (fresh_clone=false)
    let lib2 = LibraryStore::init(
        tmp.path().join("l2/library.sqlite"),
        LibraryInitOptions {
            catalog_id: Some("alias-cat".to_owned()),
            library_id: None,
            actor_id: Some(actor("a2")),
            force: true,
        },
    )
    .unwrap();
    let mut clk2 = HlcClock::new(actor("a2"), 1_700_000_091_000);
    lib2.append_events(&[
        CatalogEvent::new(
            clk2.tick(1_700_000_091_001),
            CatalogOp::UpsertAsset {
                asset_id: c_id,
                byte_len: Some(200),
                format: Some("DNG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clk2.tick(1_700_000_091_002),
            CatalogOp::PromoteAsset {
                from_id: s_id,
                to_id: c_id,
                reason: Some("matched".to_owned()),
            },
        )
        .unwrap(),
    ])
    .unwrap();
    push_to_remote(&lib2, &r, &cfg).unwrap();
    gc_store(&lib2, Some(&r), 0, &cfg).unwrap();

    pull_from_remote(&lib1, &r, &cfg, false).unwrap();
    let st1 = lib1.load_state().unwrap();
    assert_eq!(st1.active_assets().len(), 1);
    assert!(st1.get_asset(c_id).is_some());

    // Merging a field library into primary must allow push_to_remote to flush field's events!
    let field = LibraryStore::init(
        tmp.path().join("field/library.sqlite"),
        LibraryInitOptions {
            catalog_id: Some("alias-cat".to_owned()),
            library_id: None,
            actor_id: Some(actor("field")),
            force: true,
        },
    )
    .unwrap();
    let f_id = asset_id(b"field-shot");
    let mut clk_f = HlcClock::new(actor("field"), 1_700_000_095_000);
    field
        .append_events(&[CatalogEvent::new(
            clk_f.tick(1_700_000_095_001),
            CatalogOp::UpsertAsset {
                asset_id: f_id,
                byte_len: Some(99),
                format: Some("DNG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap()])
        .unwrap();
    let merge_opts = mudroom_catalog::LibraryMergeOptions::default();
    lib1.merge_from(&[&field], &merge_opts).unwrap();
    assert!(lib1.pending_local_events_count().unwrap() >= 1);
    let push_merged = push_to_remote(&lib1, &r, &cfg).unwrap();
    assert!(push_merged.pushed_events >= 1);
}

#[test]
fn v1_to_v2_migration_preserves_wal_cache_and_seen_tables() {
    let tmp = TempDir::new().unwrap();
    let lib_path = tmp.path().join("v1/library.sqlite");
    fs::create_dir_all(lib_path.parent().unwrap()).unwrap();
    let v1_lib = LibraryStore::init(
        &lib_path,
        LibraryInitOptions {
            catalog_id: Some("v1-cat".to_owned()),
            library_id: None,
            actor_id: Some(actor("v1")),
            force: true,
        },
    )
    .unwrap();
    drop(v1_lib);

    // Simulate a legacy v1 library.sqlite containing wal_upload_queue, read_through_cache,
    // source_cursors, seen_entries, and transfers directly inside library.sqlite, without local.sqlite.
    let local_p = local_sqlite_path_for(&lib_path);
    fs::remove_file(&local_p).unwrap();
    {
        let conn = rusqlite::Connection::open(&lib_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE read_through_cache (
                asset_id TEXT NOT NULL, tier TEXT NOT NULL, byte_len INTEGER NOT NULL,
                cache_path TEXT NOT NULL, pinned INTEGER NOT NULL DEFAULT 0,
                cached_at_ms INTEGER NOT NULL, last_accessed_ms INTEGER NOT NULL,
                access_seq INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (asset_id, tier));
             CREATE TABLE wal_upload_queue (
                id TEXT PRIMARY KEY, source_path TEXT NOT NULL, asset_id TEXT,
                dest_uri TEXT NOT NULL, dest_key TEXT NOT NULL, collision TEXT NOT NULL,
                expected_bytes INTEGER, expected_blake3 TEXT, status TEXT NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0, last_error TEXT,
                created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL);
             CREATE TABLE source_cursors (
                source_uri TEXT PRIMARY KEY, listing_etag TEXT, updated_at_ns INTEGER NOT NULL);
             CREATE TABLE seen_entries (
                source_uri TEXT NOT NULL, key TEXT NOT NULL, payload TEXT NOT NULL,
                PRIMARY KEY (source_uri, key));
             CREATE TABLE transfers (
                source_uri TEXT NOT NULL, source_key TEXT NOT NULL, dest_uri TEXT NOT NULL,
                status TEXT NOT NULL, retryable INTEGER NOT NULL, updated_at_ns INTEGER NOT NULL,
                payload TEXT NOT NULL, PRIMARY KEY (source_uri, source_key, dest_uri));
             INSERT INTO wal_upload_queue VALUES ('u1','/tmp/a.dng',NULL,'s3://b','a.dng','skip',10,NULL,'pending',0,NULL,1,1);
             INSERT INTO read_through_cache VALUES ('00000000000000000000000000000001','preview',5,'/tmp/p',0,1,1,1);
             INSERT INTO source_cursors VALUES ('file:///src','etag1',10);
             INSERT INTO seen_entries VALUES ('file:///src','k1','{}');
             INSERT INTO transfers VALUES ('file:///src','k1','file:///dst','done',0,10,'{}');
             INSERT OR REPLACE INTO catalog_meta (key, value) VALUES ('schema_version', '1');",
        )
        .unwrap();
    }

    let migrated = LibraryStore::open(&lib_path).unwrap();
    assert_eq!(
        migrated
            .wal_upload_queue()
            .unwrap()
            .pending_count()
            .unwrap(),
        1
    );
    let local_conn =
        rusqlite::Connection::open_with_flags(&local_p, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let rt_cnt: i64 = local_conn
        .query_row("SELECT COUNT(*) FROM read_through_cache", [], |r| r.get(0))
        .unwrap();
    let sc_cnt: i64 = local_conn
        .query_row("SELECT COUNT(*) FROM source_cursors", [], |r| r.get(0))
        .unwrap();
    let se_cnt: i64 = local_conn
        .query_row("SELECT COUNT(*) FROM seen_entries", [], |r| r.get(0))
        .unwrap();
    let tx_cnt: i64 = local_conn
        .query_row("SELECT COUNT(*) FROM transfers", [], |r| r.get(0))
        .unwrap();
    assert_eq!((rt_cnt, sc_cnt, se_cnt, tx_cnt), (1, 1, 1, 1));
}

#[test]
fn crdt_v2_checkpoint_gc_non_resurrection_and_location_def_sync() {
    let dir = TempDir::new().unwrap();
    let remote_dir = dir.path().join("remote-store");
    fs::create_dir_all(&remote_dir).unwrap();
    let remote_uri = format!("file://{}", remote_dir.display());
    let cfg = MudroomConfig::default();

    let lib_a_path = dir.path().join("a.sqlite");
    let lib_a = LibraryStore::init(
        &lib_a_path,
        LibraryInitOptions {
            catalog_id: Some("v2-sync".to_owned()),
            library_id: None,
            actor_id: Some(actor("actor-a")),
            force: true,
        },
    )
    .unwrap();
    let origin = RepoRemote {
        name: "origin".to_owned(),
        catalog_id: "v2-sync".to_owned(),
        kind: RepoBackendKind::TransportBundle,
        redacted_uri: remote_uri.clone(),
        auth_env: None,
        role: RepoRole::ReadWriteMirror,
        auto_sync: false,
        priority: 100,
    };
    lib_a.upsert_repo_remote(&origin).unwrap();

    let aid = asset_id(b"v2-non-resurrection-photo");
    let loc_nas = LocationId::parse("loc-nas").unwrap();
    let mut clk_a = HlcClock::new(actor("actor-a"), 1_700_000_000_000);
    let t_v1 = clk_a.tick(1_700_000_000_010);
    lib_a
        .append_events(&[
            CatalogEvent::new(
                clk_a.tick(1_700_000_000_001),
                CatalogOp::UpsertAsset {
                    asset_id: aid,
                    byte_len: Some(8192),
                    format: Some("ARW".to_owned()),
                    pair_key: None,
                },
            )
            .unwrap(),
            CatalogEvent::new(
                clk_a.tick(1_700_000_000_002),
                CatalogOp::UpsertLocationDef {
                    def: LocationDef {
                        location_id: loc_nas.clone(),
                        label: "Studio NAS".to_owned(),
                        kind: LocationKind::Nas,
                        volume_identity: Some("nas-uuid-1".to_owned()),
                        canonical_uri: Some("smb://nas.local/studio".to_owned()),
                        owner_actor: None,
                        role: LocationUsageRole::Archive,
                        trust: LocationTrust::Trusted,
                        wanted: LocationWanted::Full,
                        min_copies: 2,
                        retired: false,
                    },
                },
            )
            .unwrap(),
            CatalogEvent::new(
                clk_a.tick(1_700_000_000_003),
                CatalogOp::UpsertReplica {
                    asset_id: aid,
                    key: ReplicaKey {
                        location_id: loc_nas.clone(),
                        rel_path: RelPath::parse("2026/a.arw").unwrap(),
                    },
                    replica: ReplicaState {
                        role: LocationRole::Original,
                        presence: ReplicaPresence::PresentLastScan,
                        byte_len: Some(8192),
                        mtime_ns: Some(42),
                        last_seen_ms: Some(1_700_000_000_003),
                        last_verified_ms: Some(1_700_000_000_003),
                        verified_by: Some("actor-a".to_owned()),
                        moved_to: None,
                        sidecar_path: None,
                        sidecar_blake3: None,
                    },
                },
            )
            .unwrap(),
            CatalogEvent::new(
                t_v1.clone(),
                CatalogOp::UpsertVariant {
                    asset_id: aid,
                    variant: Variant {
                        id: VariantId::master(),
                        name: Some("Master".to_owned()),
                        is_master: true,
                        look_profile_id: Some("look-v1".to_owned()),
                        edit_delta: mudroom_catalog::EditDelta {
                            ev_delta: Some(0.5),
                            ..Default::default()
                        },
                        foreign_passthrough: BTreeMap::new(),
                    },
                    base_revs: Vec::new(),
                },
            )
            .unwrap(),
        ])
        .unwrap();
    push_to_remote(&lib_a, &origin, &cfg).unwrap();

    // Clone into B, edit v2 superseding v1, push and compact checkpoint (`gc_store`).
    let lib_b_path = dir.path().join("b.sqlite");
    let (lib_b, _) = clone_from_remote(
        &remote_uri,
        &lib_b_path,
        LibraryInitOptions {
            catalog_id: Some("v2-sync".to_owned()),
            library_id: None,
            actor_id: Some(actor("actor-b")),
            force: true,
        },
        "origin",
        &cfg,
    )
    .unwrap();
    let st_b = lib_b.load_state().unwrap();
    assert_eq!(st_b.active_location_defs().len(), 1);
    assert!(st_b.variant_conflicts().is_empty());

    let mut clk_b = HlcClock::new(actor("actor-b"), 1_700_000_001_000);
    let base_revs = st_b.winning_variant_base_revs(aid, &VariantId::master());
    assert_eq!(base_revs, vec![t_v1]);
    lib_b
        .append_events(&[CatalogEvent::new(
            clk_b.tick(1_700_000_001_010),
            CatalogOp::UpsertVariant {
                asset_id: aid,
                variant: Variant {
                    id: VariantId::master(),
                    name: Some("Master".to_owned()),
                    is_master: true,
                    look_profile_id: Some("look-v2".to_owned()),
                    edit_delta: mudroom_catalog::EditDelta {
                        ev_delta: Some(1.25),
                        ..Default::default()
                    },
                    foreign_passthrough: BTreeMap::new(),
                },
                base_revs,
            },
        )
        .unwrap()])
        .unwrap();
    push_to_remote(&lib_b, &origin, &cfg).unwrap();
    gc_store(&lib_b, Some(&origin), 0, &cfg).unwrap();

    // State-based checkpoint merge: merging stale A (still holding v1) into compacted B
    // (whose superseded was pruned up to covered_watermarks[actor-a]) must NOT resurrect v1!
    let (lib_cold, _) = clone_from_remote(
        &remote_uri,
        dir.path().join("b-cold.sqlite"),
        LibraryInitOptions {
            catalog_id: Some("v2-sync".to_owned()),
            library_id: None,
            actor_id: Some(actor("actor-c")),
            force: true,
        },
        "origin",
        &cfg,
    )
    .unwrap();
    let mut b_compacted = lib_cold.load_state().unwrap();
    let a_stale = lib_a.load_state().unwrap();
    b_compacted.merge(&a_stale);
    assert!(
        b_compacted.variant_conflicts().is_empty(),
        "stale v1 must not resurrect after checkpoint GC: {:?}",
        b_compacted.variant_conflicts()
    );
    let resolved_m = b_compacted
        .get_asset(aid)
        .unwrap()
        .variants
        .get(&VariantId::master())
        .unwrap()
        .clone();
    assert_eq!(resolved_m.look_profile_id.as_deref(), Some("look-v2"));
    assert_eq!(resolved_m.edit_delta.ev_delta, Some(1.25));
    assert_eq!(
        b_compacted.get_location_def(&loc_nas).unwrap().label,
        "Studio NAS"
    );
}

#[test]
fn crdt_v2_local_location_alias_zero_crdt_events_and_no_cross_laptop_collision() {
    let dir = TempDir::new().unwrap();
    let mount_a = dir.path().join("mnt_a");
    let mount_b = dir.path().join("mnt_b");
    fs::create_dir_all(mount_a.join("2026")).unwrap();
    fs::create_dir_all(mount_b.join("2026")).unwrap();
    let bytes = b"raw-bytes-shared-nas";
    fs::write(mount_a.join("2026/a.dng"), bytes).unwrap();
    fs::write(mount_b.join("2026/a.dng"), bytes).unwrap();
    let aid = AssetId(blake3::hash(bytes));

    let lib_path = dir.path().join("lib.sqlite");
    let lib = LibraryStore::init(
        &lib_path,
        LibraryInitOptions {
            catalog_id: Some("alias-test".to_owned()),
            library_id: None,
            actor_id: Some(actor("laptop-a")),
            force: true,
        },
    )
    .unwrap();

    let loc_laptop_a = LocationId::parse("loc-laptop-a").unwrap();
    let loc_laptop_b = LocationId::parse("loc-laptop-b").unwrap();
    let loc_nas = LocationId::parse("loc-nas-home").unwrap();

    let mut clk = HlcClock::new(actor("laptop-a"), 1_700_000_000_000);
    lib.append_events(&[
        CatalogEvent::new(
            clk.tick(1_700_000_000_001),
            CatalogOp::UpsertAsset {
                asset_id: aid,
                byte_len: Some(bytes.len() as u64),
                format: Some("DNG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clk.tick(1_700_000_000_002),
            CatalogOp::UpsertLocationDef {
                def: LocationDef {
                    location_id: loc_nas.clone(),
                    label: "Home NAS".to_owned(),
                    kind: LocationKind::Nas,
                    volume_identity: Some("nas-vol-1".to_owned()),
                    canonical_uri: Some("smb://nas.local/archive".to_owned()),
                    owner_actor: None,
                    role: LocationUsageRole::Archive,
                    trust: LocationTrust::Trusted,
                    wanted: LocationWanted::Full,
                    min_copies: 1,
                    retired: false,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clk.tick(1_700_000_000_003),
            CatalogOp::UpsertReplica {
                asset_id: aid,
                key: ReplicaKey {
                    location_id: loc_laptop_a.clone(),
                    rel_path: RelPath::parse("2026/a.dng").unwrap(),
                },
                replica: ReplicaState {
                    role: LocationRole::Original,
                    presence: ReplicaPresence::PresentLastScan,
                    byte_len: Some(bytes.len() as u64),
                    mtime_ns: None,
                    last_seen_ms: Some(1_700_000_000_003),
                    last_verified_ms: None,
                    verified_by: None,
                    moved_to: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clk.tick(1_700_000_000_004),
            CatalogOp::UpsertReplica {
                asset_id: aid,
                key: ReplicaKey {
                    location_id: loc_laptop_b.clone(),
                    rel_path: RelPath::parse("2026/a.dng").unwrap(),
                },
                replica: ReplicaState {
                    role: LocationRole::Original,
                    presence: ReplicaPresence::PresentLastScan,
                    byte_len: Some(bytes.len() as u64),
                    mtime_ns: None,
                    last_seen_ms: Some(1_700_000_000_004),
                    last_verified_ms: None,
                    verified_by: None,
                    moved_to: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clk.tick(1_700_000_000_005),
            CatalogOp::UpsertReplica {
                asset_id: aid,
                key: ReplicaKey {
                    location_id: loc_nas.clone(),
                    rel_path: RelPath::parse("2026/a.dng").unwrap(),
                },
                replica: ReplicaState {
                    role: LocationRole::BackupCopy,
                    presence: ReplicaPresence::PresentLastScan,
                    byte_len: Some(bytes.len() as u64),
                    mtime_ns: None,
                    last_seen_ms: Some(1_700_000_000_005),
                    last_verified_ms: None,
                    verified_by: None,
                    moved_to: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap(),
    ])
    .unwrap();

    // Deleting Laptop B's replica leaves Laptop A's identical rel_path untouched.
    lib.remove_replica(
        aid,
        ReplicaKey {
            location_id: loc_laptop_b.clone(),
            rel_path: RelPath::parse("2026/a.dng").unwrap(),
        },
        None,
    )
    .unwrap();
    let asset = lib.load_state().unwrap().get_asset(aid).unwrap();
    assert!(
        asset
            .replicas
            .iter()
            .any(|r| r.location_id == loc_laptop_a && r.state.presence.is_available())
    );
    assert!(
        asset
            .replicas
            .iter()
            .any(|r| r.location_id == loc_laptop_b && r.state.presence == ReplicaPresence::Dead)
    );

    // Count unflushed CRDT events before binding local alias in config.toml + local.sqlite.
    let events_before = lib.pending_local_events_count().unwrap();
    let cfg_path = dir.path().join(".mudroom.toml");
    let rec1 = lib
        .bind_local_location_alias(
            &loc_nas,
            &format!("file://{}", mount_a.display()),
            Some(&cfg_path),
        )
        .unwrap();
    assert_eq!(lib.pending_local_events_count().unwrap(), events_before);
    assert_eq!(rec1.redacted_uri, format!("file://{}", mount_a.display()));

    // Remounting loc_nas to mount_b emits 0 CRDT events!
    let rec2 = lib
        .bind_local_location_alias(
            &loc_nas,
            &format!("file://{}", mount_b.display()),
            Some(&cfg_path),
        )
        .unwrap();
    assert_eq!(lib.pending_local_events_count().unwrap(), events_before);
    assert_eq!(rec2.redacted_uri, format!("file://{}", mount_b.display()));

    let parsed_cfg = MudroomConfig::from_toml_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    let resolved_ep = lib
        .resolve_location_mount_uri(&loc_nas, &parsed_cfg)
        .unwrap()
        .unwrap();
    assert_eq!(
        resolved_ep.as_str(),
        format!("file://{}", mount_b.display())
    );

    let probed = lib.probe_location_presence(&loc_nas, &parsed_cfg).unwrap();
    assert!(matches!(
        probed.reachability,
        mudroom_core::ReachabilityState::Online { .. }
    ));
}

#[test]
fn p1_real_pull_after_gc_unbatched_stale_upsert_and_schema_v4_readonly() {
    let dir = tempfile::tempdir().unwrap();
    let origin_dir = dir.path().join("origin");
    fs::create_dir_all(&origin_dir).unwrap();
    let origin_uri = format!("file://{}", origin_dir.display());
    let origin = RepoRemote {
        name: "origin".to_owned(),
        catalog_id: "mudroom".to_owned(),
        kind: RepoBackendKind::TransportBundle,
        redacted_uri: origin_uri,
        auth_env: None,
        role: RepoRole::ReadWriteMirror,
        auto_sync: false,
        priority: 100,
    };

    let lib_a = LibraryStore::init(
        dir.path().join("lib_a.sqlite"),
        LibraryInitOptions {
            actor_id: Some(actor("a")),
            ..Default::default()
        },
    )
    .unwrap();
    let lib_b = LibraryStore::init(
        dir.path().join("lib_b.sqlite"),
        LibraryInitOptions {
            actor_id: Some(actor("b")),
            ..Default::default()
        },
    )
    .unwrap();

    let cfg = MudroomConfig::default();
    let aid = asset_id(b"p1-real-pull-gc");
    let master = VariantId::master();
    let t_v1 = HlcTimestamp::new(100, 0, actor("a"));
    lib_a
        .append_events(&[
            CatalogEvent::new(
                HlcTimestamp::new(90, 0, actor("a")),
                CatalogOp::UpsertAsset {
                    asset_id: aid,
                    byte_len: Some(128),
                    format: Some("DNG".to_owned()),
                    pair_key: None,
                },
            )
            .unwrap(),
            CatalogEvent::new(
                t_v1.clone(),
                CatalogOp::UpsertVariant {
                    asset_id: aid,
                    variant: Variant {
                        id: master.clone(),
                        name: None,
                        is_master: true,
                        look_profile_id: None,
                        edit_delta: EditDelta {
                            ev_delta: Some(0.5),
                            ..Default::default()
                        },
                        foreign_passthrough: BTreeMap::new(),
                    },
                    base_revs: Vec::new(),
                },
            )
            .unwrap(),
        ])
        .unwrap();

    lib_a.upsert_repo_remote(&origin).unwrap();
    lib_b.upsert_repo_remote(&origin).unwrap();

    push_to_remote(&lib_a, &origin, &cfg).unwrap();
    pull_from_remote(&lib_b, &origin, &cfg, false).unwrap();

    // B supersedes v1 with v2, pushes, and runs real gc_store.
    lib_b
        .append_events(&[CatalogEvent::new(
            HlcTimestamp::new(200, 0, actor("b")),
            CatalogOp::UpsertVariant {
                asset_id: aid,
                variant: Variant {
                    id: master.clone(),
                    name: None,
                    is_master: true,
                    look_profile_id: None,
                    edit_delta: EditDelta {
                        ev_delta: Some(1.5),
                        ..Default::default()
                    },
                    foreign_passthrough: BTreeMap::new(),
                },
                base_revs: vec![t_v1.clone()],
            },
        )
        .unwrap()])
        .unwrap();
    push_to_remote(&lib_b, &origin, &cfg).unwrap();
    gc_store(&lib_b, Some(&origin), 0, &cfg).unwrap();

    // Real pull_from_remote(&lib_a) must NOT resurrect lib_a's stale v1 as a false conflict!
    pull_from_remote(&lib_a, &origin, &cfg, false).unwrap();
    let a_state = lib_a.load_state().unwrap();
    let a_asset = a_state.get_asset(aid).unwrap();
    assert!(a_asset.variant_conflicts.is_empty());
    assert_eq!(a_asset.variants[&master].edit_delta.ev_delta, Some(1.5));

    // Replaying an unbatched stale UpsertVariant (ts <= covered_watermarks[actor]) into a cold
    // post-GC clone must NOT resurrect v1 either (P1-1b).
    let lib_c = LibraryStore::init(
        dir.path().join("lib_c.sqlite"),
        LibraryInitOptions {
            actor_id: Some(actor("c")),
            ..Default::default()
        },
    )
    .unwrap();
    lib_c.upsert_repo_remote(&origin).unwrap();
    pull_from_remote(&lib_c, &origin, &cfg, false).unwrap();
    lib_c
        .append_events(&[CatalogEvent::new(
            t_v1,
            CatalogOp::UpsertVariant {
                asset_id: aid,
                variant: Variant {
                    id: master.clone(),
                    name: None,
                    is_master: true,
                    look_profile_id: None,
                    edit_delta: EditDelta {
                        ev_delta: Some(0.5),
                        ..Default::default()
                    },
                    foreign_passthrough: BTreeMap::new(),
                },
                base_revs: Vec::new(),
            },
        )
        .unwrap()])
        .unwrap();
    let c_asset = lib_c.load_state().unwrap().get_asset(aid).unwrap();
    assert!(c_asset.variant_conflicts.is_empty());
    assert_eq!(c_asset.variants[&master].edit_delta.ev_delta, Some(1.5));

    // CopiesCmp SQLite vs CatalogState parity on multi-path + SmartPreview + Dead LocationDef (P2-3).
    let loc_nas = LocationId::parse("loc-nas-copies").unwrap();
    let loc_dead = LocationId::parse("loc-dead-copies").unwrap();
    lib_c
        .append_events(&[
            CatalogEvent::new(
                HlcTimestamp::new(300, 0, actor("c")),
                CatalogOp::UpsertLocationDef {
                    def: LocationDef {
                        location_id: loc_nas.clone(),
                        label: "NAS".to_owned(),
                        kind: LocationKind::Nas,
                        volume_identity: None,
                        canonical_uri: None,
                        role: LocationUsageRole::Archive,
                        trust: LocationTrust::Trusted,
                        wanted: LocationWanted::Full,
                        min_copies: 1,
                        owner_actor: None,
                        retired: false,
                    },
                },
            )
            .unwrap(),
            CatalogEvent::new(
                HlcTimestamp::new(301, 0, actor("c")),
                CatalogOp::UpsertLocationDef {
                    def: LocationDef {
                        location_id: loc_dead.clone(),
                        label: "Dead Disk".to_owned(),
                        kind: LocationKind::RemovableMedia,
                        volume_identity: None,
                        canonical_uri: Some("file:///dead".to_owned()),
                        role: LocationUsageRole::Archive,
                        trust: LocationTrust::Dead,
                        wanted: LocationWanted::Manual,
                        min_copies: 1,
                        owner_actor: None,
                        retired: false,
                    },
                },
            )
            .unwrap(),
            CatalogEvent::new(
                HlcTimestamp::new(302, 0, actor("c")),
                CatalogOp::UpsertReplica {
                    asset_id: aid,
                    key: ReplicaKey {
                        location_id: loc_nas.clone(),
                        rel_path: RelPath::parse("2026/a.dng").unwrap(),
                    },
                    replica: ReplicaState {
                        role: LocationRole::Original,
                        presence: ReplicaPresence::PresentLastScan,
                        byte_len: Some(128),
                        mtime_ns: None,
                        last_seen_ms: Some(302),
                        last_verified_ms: None,
                        verified_by: None,
                        moved_to: None,
                        sidecar_path: None,
                        sidecar_blake3: None,
                    },
                },
            )
            .unwrap(),
            CatalogEvent::new(
                HlcTimestamp::new(303, 0, actor("c")),
                CatalogOp::UpsertReplica {
                    asset_id: aid,
                    key: ReplicaKey {
                        location_id: loc_nas,
                        rel_path: RelPath::parse("2026/dup/a.dng").unwrap(),
                    },
                    replica: ReplicaState {
                        role: LocationRole::Original,
                        presence: ReplicaPresence::Present,
                        byte_len: Some(128),
                        mtime_ns: None,
                        last_seen_ms: Some(303),
                        last_verified_ms: None,
                        verified_by: None,
                        moved_to: None,
                        sidecar_path: None,
                        sidecar_blake3: None,
                    },
                },
            )
            .unwrap(),
            CatalogEvent::new(
                HlcTimestamp::new(304, 0, actor("c")),
                CatalogOp::UpsertReplica {
                    asset_id: aid,
                    key: ReplicaKey {
                        location_id: LocationId::parse("loc-preview").unwrap(),
                        rel_path: RelPath::parse("cache/a.jpg").unwrap(),
                    },
                    replica: ReplicaState {
                        role: LocationRole::SmartPreview,
                        presence: ReplicaPresence::Present,
                        byte_len: Some(32),
                        mtime_ns: None,
                        last_seen_ms: Some(304),
                        last_verified_ms: None,
                        verified_by: None,
                        moved_to: None,
                        sidecar_path: None,
                        sidecar_blake3: None,
                    },
                },
            )
            .unwrap(),
            CatalogEvent::new(
                HlcTimestamp::new(305, 0, actor("c")),
                CatalogOp::UpsertReplica {
                    asset_id: aid,
                    key: ReplicaKey {
                        location_id: loc_dead,
                        rel_path: RelPath::parse("old/a.dng").unwrap(),
                    },
                    replica: ReplicaState {
                        role: LocationRole::Original,
                        presence: ReplicaPresence::Present,
                        byte_len: Some(128),
                        mtime_ns: None,
                        last_seen_ms: Some(305),
                        last_verified_ms: None,
                        verified_by: None,
                        moved_to: None,
                        sidecar_path: None,
                        sidecar_blake3: None,
                    },
                },
            )
            .unwrap(),
        ])
        .unwrap();
    let c_sql = SqliteCatalogStore::open_readonly(lib_c.path().unwrap()).unwrap();
    let c_full = lib_c.load_state().unwrap();
    let q_copies_1 = CatalogPredicateQuery {
        predicate: SmartPredicate::parse_dsl("copies:1").unwrap(),
        sort: SearchSort::Id,
        desc: false,
        limit: 10,
        offset: 0,
    };
    let q_copies_2 = CatalogPredicateQuery {
        predicate: SmartPredicate::parse_dsl("copies:>=2").unwrap(),
        sort: SearchSort::Id,
        desc: false,
        limit: 10,
        offset: 0,
    };
    let sql_1 = c_sql.search_with_predicate(&q_copies_1).unwrap();
    let mem_1 = search_catalog_state_with_predicate(&c_full, &q_copies_1).unwrap();
    assert_eq!(sql_1.len(), 1);
    assert_eq!(sql_1, mem_1);
    assert!(c_sql.search_with_predicate(&q_copies_2).unwrap().is_empty());
    assert!(
        search_catalog_state_with_predicate(&c_full, &q_copies_2)
            .unwrap()
            .is_empty()
    );

    // Schema-v4 SQLite opened via open_readonly must succeed without `no such table: location_defs` (P1-6).
    let v4_path = dir.path().join("v4_legacy.sqlite");
    {
        let _tmp_store = SqliteCatalogStore::open(&v4_path).unwrap();
    }
    {
        let raw_conn = rusqlite::Connection::open(&v4_path).unwrap();
        raw_conn
            .execute_batch(
                "DROP TABLE location_defs; \
                 DROP TABLE asset_replicas; \
                 UPDATE catalog_meta SET value = '4' WHERE key = 'schema_version';",
            )
            .unwrap();
    }
    let ro_v4 = SqliteCatalogStore::open_readonly(&v4_path).unwrap();
    assert!(ro_v4.load_state().unwrap().locations.is_empty());
}

#[test]
fn workspace_doc_crdt_sync_compaction_and_validation() {
    use mudroom_catalog::{LibraryInitOptions, LibraryStore, gc_store, sync_with_remote};
    use mudroom_core::{MudroomConfig, RepoRemote, RepoRole, WorkspaceDoc};

    let dir = tempfile::tempdir().unwrap();
    let hub_dir = dir.path().join("hub");
    std::fs::create_dir_all(&hub_dir).unwrap();
    let hub_uri = format!("file://{}", hub_dir.display());
    let cfg = MudroomConfig::default();

    let lib_a_path = dir.path().join("lib_a.sqlite");
    let lib_b_path = dir.path().join("lib_b.sqlite");
    let lib_a = LibraryStore::init(
        &lib_a_path,
        LibraryInitOptions {
            catalog_id: Some("ws-doc-cat".to_owned()),
            actor_id: Some(ActorId::parse("actor-a").unwrap()),
            ..Default::default()
        },
    )
    .unwrap();
    let lib_b = LibraryStore::init(
        &lib_b_path,
        LibraryInitOptions {
            catalog_id: Some("ws-doc-cat".to_owned()),
            actor_id: Some(ActorId::parse("actor-b").unwrap()),
            ..Default::default()
        },
    )
    .unwrap();

    let remote = RepoRemote {
        name: "origin".to_owned(),
        catalog_id: "ws-doc-cat".to_owned(),
        kind: mudroom_core::RepoBackendKind::TransportBundle,
        redacted_uri: hub_uri.clone(),
        auth_env: None,
        role: RepoRole::ReadWriteMirror,
        auto_sync: true,
        priority: 10,
    };
    for lib in [&lib_a, &lib_b] {
        lib.upsert_repo_remote(&remote).unwrap();
    }

    // Reject oversized (> 256 KiB), invalid JSON, and secret-bearing payloads.
    let big_payload = format!("\"{}\"", "x".repeat(256 * 1024 + 1));
    assert!(
        lib_a
            .upsert_workspace_doc(WorkspaceDoc {
                namespace: "catalog".to_owned(),
                doc_id: "too-big".to_owned(),
                schema_version: 1,
                payload_json: big_payload,
            })
            .is_err()
    );
    assert!(
        lib_a
            .upsert_workspace_doc(WorkspaceDoc {
                namespace: "catalog".to_owned(),
                doc_id: "bad-json".to_owned(),
                schema_version: 1,
                payload_json: "{not-json".to_owned(),
            })
            .is_err()
    );
    assert!(
        lib_a
            .upsert_workspace_doc(WorkspaceDoc {
                namespace: "catalog".to_owned(),
                doc_id: "secret-key".to_owned(),
                schema_version: 1,
                payload_json: r#"{"api_token":"ghp_secret123"}"#.to_owned(),
            })
            .is_err()
    );
    assert!(
        lib_a
            .upsert_workspace_doc(WorkspaceDoc {
                namespace: "catalog".to_owned(),
                doc_id: "inline-pw".to_owned(),
                schema_version: 1,
                payload_json: r#"{"endpoint":"https://user:pass@example.com/hub"}"#.to_owned(),
            })
            .is_err()
    );
    assert!(
        lib_a
            .upsert_workspace_doc(WorkspaceDoc {
                namespace: "catalog".to_owned(),
                doc_id: "auth-bearer".to_owned(),
                schema_version: 1,
                payload_json: r#"{"authorization":"Bearer ghp_1234567890abcdef"}"#.to_owned(),
            })
            .is_err()
    );
    assert!(
        lib_a
            .upsert_workspace_doc(WorkspaceDoc {
                namespace: "catalog".to_owned(),
                doc_id: "api-key-url".to_owned(),
                schema_version: 1,
                payload_json: r#"{"url":"https://example.com/?api_key=abc123"}"#.to_owned(),
            })
            .is_err()
    );
    assert!(
        lib_a
            .upsert_workspace_doc(WorkspaceDoc {
                namespace: "catalog".to_owned(),
                doc_id: "access-tok".to_owned(),
                schema_version: 1,
                payload_json: r#"{"accessToken":"secret_val"}"#.to_owned(),
            })
            .is_err()
    );
    // Prose containing "bearer" (e.g. "Ring bearer photos") must NOT false-positive.
    lib_a
        .upsert_workspace_doc(WorkspaceDoc {
            namespace: "catalog".to_owned(),
            doc_id: "ring-bearer".to_owned(),
            schema_version: 1,
            payload_json: r#"{"name":"Ring bearer photos","query":"tag:wedding"}"#.to_owned(),
        })
        .unwrap();
    lib_a
        .remove_workspace_doc("catalog", "ring-bearer")
        .unwrap();

    // Replica A upserts two workspace docs; Replica B deletes one after syncing and updates another.
    lib_a
        .upsert_workspace_doc(WorkspaceDoc {
            namespace: "catalog".to_owned(),
            doc_id: "selects-4".to_owned(),
            schema_version: 1,
            payload_json: r#"{"name":"Selects 4+","query":"rating:>=4"}"#.to_owned(),
        })
        .unwrap();
    lib_a
        .upsert_workspace_doc(WorkspaceDoc {
            namespace: "catalog".to_owned(),
            doc_id: "temp-view".to_owned(),
            schema_version: 1,
            payload_json: r#"{"name":"Temp","query":"flag:pick"}"#.to_owned(),
        })
        .unwrap();
    sync_with_remote(&lib_a, &remote, &cfg).unwrap();
    sync_with_remote(&lib_b, &remote, &cfg).unwrap();

    assert_eq!(lib_b.list_workspace_docs(Some("catalog")).unwrap().len(), 2);
    lib_b.remove_workspace_doc("catalog", "temp-view").unwrap();
    lib_b
        .upsert_workspace_doc(WorkspaceDoc {
            namespace: "catalog".to_owned(),
            doc_id: "selects-4".to_owned(),
            schema_version: 2,
            payload_json: r#"{"name":"Selects 5","query":"rating:5"}"#.to_owned(),
        })
        .unwrap();
    sync_with_remote(&lib_b, &remote, &cfg).unwrap();

    // Compact remote hub into checkpoint and verify tombstone + schema_version=2 survive on A.
    let gc_report = gc_store(&lib_b, Some(&remote), 0, &cfg).unwrap();
    assert!(gc_report.remote_ops_pruned > 0);

    sync_with_remote(&lib_a, &remote, &cfg).unwrap();
    assert!(
        lib_a
            .get_workspace_doc("catalog", "temp-view")
            .unwrap()
            .is_none()
    );
    let (doc, _) = lib_a
        .get_workspace_doc("catalog", "selects-4")
        .unwrap()
        .expect("selects-4 present after sync");
    assert_eq!(doc.schema_version, 2);
    assert!(doc.payload_json.contains("Selects 5"));
    assert_eq!(lib_a.list_workspace_docs(None).unwrap().len(), 1);

    // Tombstone clears stale payload from CRDT state while preserving tombstone metadata.
    let st_a = lib_a.load_state().unwrap();
    let tomb_crdt = st_a
        .workspace_docs
        .get(&mudroom_core::WorkspaceDocKey::new("catalog", "temp-view").unwrap())
        .expect("tombstone entry retained");
    assert!(tomb_crdt.doc.is_none(), "tombstone must drop stale payload");

    // Schema-v5 SQLite opens safely via open_readonly AND migrates cleanly to v6.
    let v5_path = dir.path().join("v5_legacy.sqlite");
    {
        let _tmp_store = SqliteCatalogStore::open(&v5_path).unwrap();
    }
    {
        let raw_conn = rusqlite::Connection::open(&v5_path).unwrap();
        raw_conn
            .execute_batch(
                "DROP TABLE workspace_docs; \
                 UPDATE catalog_meta SET value = '5' WHERE key = 'schema_version';",
            )
            .unwrap();
    }
    let ro_v5 = SqliteCatalogStore::open_readonly(&v5_path).unwrap();
    assert!(ro_v5.load_state().unwrap().workspace_docs.is_empty());
    drop(ro_v5);
    let rw_v6 = SqliteCatalogStore::open(&v5_path).unwrap();
    assert!(rw_v6.load_state().unwrap().workspace_docs.is_empty());
}
