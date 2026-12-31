use std::{collections::BTreeMap, fs, time::Instant};

use mudroom_catalog::{
    ActorId, AssetKey, CATALOG_CACHE_DB_NAME, CatalogCheckout, CatalogError, CatalogEvent,
    CatalogOp, CatalogPredicateQuery, CatalogSearchQuery, CatalogState, CatalogStore,
    CheckoutInitOptions, CheckoutMode, CollectionId, CollectionRole, ColorLabel, Flag, GpsCoords,
    HlcClock, LocationBinding, Rating, RejectReason, SearchSort, SmartPredicate,
    SqliteCatalogStore, TagKey, TagPath, TagProvenance, TagValue, TransportCatalogStore, Variant,
    VariantId, VariantRef, XmpSidecar, append_actor_event_ndjson, build_sqlite_predicate_sql,
    redact_uri_credentials, search_catalog_state, search_catalog_state_with_predicate, sync,
    sync_with_events,
};
use mudroom_core::{AssetId, EndpointUri, RelPath};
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
fn disposable_sqlite_fts5_cache_delete_and_rebuild_preserves_exact_parity() {
    let tmp = TempDir::new().unwrap();
    let checkout_dir = tmp.path().join("checkout");
    let (events, aid1, aid2) = sample_events("desktop");
    let mut initial = CatalogState::new("shoot-parity").unwrap();
    initial.apply_events(&events).unwrap();

    let checkout = CatalogCheckout::init(
        &checkout_dir,
        CheckoutInitOptions {
            cache_db_path: None,
            catalog_id: "shoot-parity".to_owned(),
            actor_id: actor("desktop"),
            mode: CheckoutMode::Offline,
            hub_uri: None,
            seeded_from_hub: true,
            force: false,
        },
        &initial,
        &events,
    )
    .unwrap();

    // Append an un-snapshotted local offline event directly to events/desktop.ndjson via record_local_event
    let mut clock = HlcClock::new(actor("desktop"), 1_700_000_002_000);
    let extra_ev = CatalogEvent::new(
        clock.tick(1_700_000_002_001),
        CatalogOp::AddTag {
            asset_id: aid2,
            tag: TagPath::parse("Genre|Street|Night").unwrap(),
        },
    )
    .unwrap();
    checkout.record_local_event(&extra_ev).unwrap();

    let cache_before = checkout.open_or_rebuild_cache().unwrap();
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
        .map(|q| serde_json::to_string(&cache_before.search_with_query(q).unwrap()).unwrap())
        .collect();
    let state_before = cache_before.load_state().unwrap();
    drop(cache_before);

    // Delete the disposable SQLite cache and any WAL/SHM sidecars
    let db_path = checkout_dir.join(CATALOG_CACHE_DB_NAME);
    assert!(db_path.is_file());
    fs::remove_file(&db_path).unwrap();
    for suffix in ["-wal", "-shm"] {
        let p = checkout_dir.join(format!("{CATALOG_CACHE_DB_NAME}{suffix}"));
        if p.exists() {
            fs::remove_file(p).unwrap();
        }
    }
    assert!(!checkout.status().unwrap().cache_present);

    // Reopen / rebuild transparently from snapshot + events/*.ndjson
    let cache_after = checkout.open_or_rebuild_cache().unwrap();
    assert!(checkout.status().unwrap().cache_present);
    let after_results: Vec<String> = queries
        .iter()
        .map(|q| serde_json::to_string(&cache_after.search_with_query(q).unwrap()).unwrap())
        .collect();

    assert_eq!(before_results, after_results);
    let state_after = cache_after.load_state().unwrap();
    assert_eq!(state_before.active_assets(), state_after.active_assets());
    assert_eq!(
        state_before.active_collections(),
        state_after.active_collections()
    );
    assert_eq!(state_after.get_asset(aid1).unwrap().variants.len(), 2);
}

#[test]
fn offline_checkout_concurrent_online_edits_and_idempotent_bidirectional_sync() {
    let tmp = TempDir::new().unwrap();
    let hub_dir = tmp.path().join("hub").join(".mudroom").join("catalog");
    fs::create_dir_all(&hub_dir).unwrap();
    let hub_uri = EndpointUri::parse(&format!("file://{}", hub_dir.display())).unwrap();
    let hub = TransportCatalogStore::open(&hub_uri, "distributed-shoot").unwrap();

    // Seed initial event on Hub
    let (seed_events, aid1, _aid2) = sample_events("seed");
    assert_eq!(hub.append_events(&seed_events).unwrap(), seed_events.len());

    // Device A checks out in offline field mode
    let field_dir = tmp.path().join("field-checkout");
    let hub_state = hub.load_state().unwrap();
    let hub_events = hub.pull_events_since(&BTreeMap::new()).unwrap();
    let mut checkout = CatalogCheckout::init(
        &field_dir,
        CheckoutInitOptions {
            cache_db_path: None,
            catalog_id: "distributed-shoot".to_owned(),
            actor_id: actor("field-laptop"),
            mode: CheckoutMode::Offline,
            hub_uri: Some(hub_uri.as_str().to_owned()),
            seeded_from_hub: true,
            force: false,
        },
        &hub_state,
        &hub_events,
    )
    .unwrap();
    assert_eq!(checkout.pending_local_events().unwrap(), 0);

    // Offline device appends 2 edits to events/field-laptop.ndjson
    let mut field_clock = HlcClock::new(actor("field-laptop"), 1_700_000_010_000);
    let aid_field = asset_id(b"field-new-frame-0099");
    let field_ev1 = CatalogEvent::new(
        field_clock.tick(1_700_000_010_001),
        CatalogOp::AddTag {
            asset_id: aid1,
            tag: TagPath::parse("Delivery|Hero").unwrap(),
        },
    )
    .unwrap();
    let field_ev2 = CatalogEvent::new(
        field_clock.tick(1_700_000_010_002),
        CatalogOp::UpsertAsset {
            asset_id: aid_field,
            byte_len: Some(12_345_678),
            format: Some("DNG".to_owned()),
            pair_key: None,
        },
    )
    .unwrap();
    // Test raw NDJSON append + pending counter
    append_actor_event_ndjson(&checkout.events_dir(), &field_ev1).unwrap();
    append_actor_event_ndjson(&checkout.events_dir(), &field_ev2).unwrap();
    assert_eq!(checkout.pending_local_events().unwrap(), 2);

    // Studio workstation concurrently pushes online edits to the Hub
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
    assert_eq!(hub.append_events(&studio_evs).unwrap(), 2);

    // Rebuild local cache from events/*.ndjson and run bidirectional sync #1
    let local_cache = checkout.rebuild_cache().unwrap();
    let detail = sync_with_events(&local_cache, &hub).unwrap();
    let rep1 = detail.report;
    assert_eq!(rep1.pushed_events, 2);
    assert_eq!(rep1.pulled_events, 2);
    assert!(rep1.converged);
    assert_eq!(rep1.local_assets, 4);
    assert_eq!(rep1.remote_assets, 4);

    checkout
        .record_synced(
            &detail.pushed_events,
            &detail.pulled_events,
            &detail.remote_watermarks,
        )
        .unwrap();
    assert_eq!(checkout.pending_local_events().unwrap(), 0);

    // Sync #2 MUST be an exact idempotent no-op
    let local_cache2 = checkout.open_or_rebuild_cache().unwrap();
    let rep2 = sync(&local_cache2, &hub).unwrap();
    assert_eq!(rep2.pushed_events, 0);
    assert_eq!(rep2.pulled_events, 0);
    assert!(rep2.converged);

    // Both stores converged on identical assets including concurrent edits on aid1
    let merged_local = local_cache2.load_state().unwrap();
    let merged_hub = hub.load_state().unwrap();
    assert_eq!(merged_local.active_assets(), merged_hub.active_assets());
    let a1 = merged_hub.get_asset(aid1).unwrap();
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
    // Duplicate idempotent append & conflicting HLC detection (P2.5)
    assert_eq!(sqlite.append_events(&events).unwrap(), 0);
    let mut conflict = events[0].clone();
    conflict.op = CatalogOp::DeleteAsset { asset_id: aid1 };
    assert!(matches!(
        sqlite.append_events(&[conflict.clone()]).unwrap_err(),
        CatalogError::Conflict(_)
    ));

    // Transport store
    let hub_dir = tmp.path().join("hub").join(".mudroom").join("catalog");
    fs::create_dir_all(&hub_dir).unwrap();
    let hub_uri = EndpointUri::parse(&format!("file://{}", hub_dir.display())).unwrap();
    let hub = TransportCatalogStore::open(&hub_uri, "parity-shoot").unwrap();
    let dup_pair = vec![events[0].clone(), events[0].clone()];
    assert_eq!(hub.append_events(&dup_pair).unwrap(), 1);
    assert!(matches!(
        hub.append_events(&[conflict]).unwrap_err(),
        CatalogError::Conflict(_)
    ));
    hub.append_events(&events).unwrap();

    // P1.6: Pipe-delimited tag query works identically across state, SQLite, and Transport,
    // and punctuation-only queries return 0 hits across all backends.
    let q_punct = CatalogSearchQuery::new("!!!");
    assert!(search_catalog_state(&state, &q_punct).unwrap().is_empty());
    assert!(sqlite.search_with_query(&q_punct).unwrap().is_empty());
    assert!(hub.search_with_query(&q_punct).unwrap().is_empty());

    let q_pipe = CatalogSearchQuery::new("Trip|Japan|Kyoto");
    let hits_state = search_catalog_state(&state, &q_pipe).unwrap();
    let hits_sqlite = sqlite.search_with_query(&q_pipe).unwrap();
    let hits_hub = hub.search_with_query(&q_pipe).unwrap();
    assert_eq!(hits_state.len(), 1);
    assert_eq!(hits_sqlite.len(), 1);
    assert_eq!(hits_hub.len(), 1);
    assert_eq!(hits_sqlite[0].asset_id, aid1);
    assert_eq!(hits_hub[0].asset_id, aid1);

    // P2.2: Unescaped LIKE wildcards must NOT match in --tag
    let q_wild = CatalogSearchQuery {
        tag: Some("Tri_".to_owned()),
        ..Default::default()
    };
    assert!(sqlite.search_with_query(&q_wild).unwrap().is_empty());
    assert!(hub.search_with_query(&q_wild).unwrap().is_empty());

    // P3.2: Empty color_label must NOT match NULL
    let q_empty_color = CatalogSearchQuery {
        color_label: Some(String::new()),
        ..Default::default()
    };
    assert!(sqlite.search_with_query(&q_empty_color).unwrap().is_empty());
    assert!(hub.search_with_query(&q_empty_color).unwrap().is_empty());

    // P2.8: Checkout refuses overwrite without --force and clears stale shards on --force
    let co_dir = tmp.path().join("co-force");
    let co = CatalogCheckout::init(
        &co_dir,
        CheckoutInitOptions {
            cache_db_path: None,
            catalog_id: "parity-shoot".to_owned(),
            actor_id: actor("a1"),
            mode: CheckoutMode::Offline,
            hub_uri: None,
            seeded_from_hub: false,
            force: false,
        },
        &state,
        &events,
    )
    .unwrap();
    assert!(co.pending_local_events().unwrap() > 0);
    assert!(matches!(
        CatalogCheckout::init(
            &co_dir,
            CheckoutInitOptions {
                cache_db_path: None,
                catalog_id: "parity-shoot".to_owned(),
                actor_id: actor("a2"),
                mode: CheckoutMode::Offline,
                hub_uri: None,
                seeded_from_hub: false,
                force: false,
            },
            &CatalogState::new("parity-shoot").unwrap(),
            &[],
        )
        .unwrap_err(),
        CatalogError::Conflict(_)
    ));
    let co2 = CatalogCheckout::init(
        &co_dir,
        CheckoutInitOptions {
            cache_db_path: None,
            catalog_id: "parity-shoot".to_owned(),
            actor_id: actor("a2"),
            mode: CheckoutMode::Offline,
            hub_uri: None,
            seeded_from_hub: false,
            force: true,
        },
        &CatalogState::new("parity-shoot").unwrap(),
        &[],
    )
    .unwrap();
    assert_eq!(co2.pending_local_events().unwrap(), 0);
    assert!(co2.load_canonical_state().unwrap().1.is_empty());

    // P1.4: record_synced only advances watermarks for pushed/pulled/remote events, preserving
    // any concurrent unpushed local event written during sync.
    let co3_dir = tmp.path().join("co-concurrent");
    let mut co3 = CatalogCheckout::init(
        &co3_dir,
        CheckoutInitOptions {
            cache_db_path: None,
            catalog_id: "parity-shoot".to_owned(),
            actor_id: actor("a3"),
            mode: CheckoutMode::Offline,
            hub_uri: Some(hub_uri.as_str().to_owned()),
            seeded_from_hub: true,
            force: false,
        },
        &state,
        &events,
    )
    .unwrap();
    assert_eq!(co3.pending_local_events().unwrap(), 0);
    let mut clk3 = HlcClock::new(actor("a3"), 1_700_000_050_000);
    let unpushed_ev = CatalogEvent::new(
        clk3.tick(1_700_000_050_001),
        CatalogOp::SetRating {
            asset_id: aid1,
            rating: Rating::new(5).unwrap(),
        },
    )
    .unwrap();
    co3.record_local_event(&unpushed_ev).unwrap();
    assert_eq!(co3.pending_local_events().unwrap(), 1);
    co3.record_synced(&[], &[], &state.actor_watermarks)
        .unwrap();
    assert_eq!(co3.pending_local_events().unwrap(), 1);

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
