use std::{
    collections::BTreeMap,
    fs,
    io::{Read as _, Write as _},
    net::TcpListener,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Instant,
};

use mudroom_catalog::{
    ActorId, CATALOG_CACHE_DB_NAME, CatalogCheckout, CatalogError, CatalogEvent, CatalogOp,
    CatalogSearchQuery, CatalogState, CatalogStore, CheckoutInitOptions, CheckoutMode,
    CollectionId, CollectionRole, ColorLabel, Flag, HlcClock, LocationBinding,
    PostgresCatalogStore, PostgresHubConfig, PostgresTlsMode, Rating, SqliteCatalogStore, TagPath,
    TransportCatalogStore, Variant, VariantId, VariantRef, append_actor_event_ndjson,
    postgres_schema_sql, redact_uri_credentials, search_catalog_state, sync, sync_with_events,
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
            pg_password_env: None,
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
            pg_password_env: None,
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
fn postgres_ddl_url_redaction_and_secret_hygiene() {
    let ddl = postgres_schema_sql();
    for required in [
        "CREATE TABLE IF NOT EXISTS catalog_events",
        "CREATE TABLE IF NOT EXISTS assets",
        "CREATE TABLE IF NOT EXISTS locations",
        "CREATE TABLE IF NOT EXISTS tags",
        "CREATE TABLE IF NOT EXISTS variants",
        "CREATE TABLE IF NOT EXISTS collections",
        "USING GIN (crdt_state)",
        "USING GIN (segments)",
        "USING GIN (edit_delta)",
        "USING GIN (meta)",
        "logical BIGINT NOT NULL",
    ] {
        assert!(ddl.contains(required), "missing DDL fragment: {required}");
    }

    let raw_uri = "postgres://photographer:TopSecretPw42@db.studio.internal:5432/mudroom?sslmode=require&password=InlineQuerySecret";
    let redacted = redact_uri_credentials(raw_uri);
    assert!(!redacted.contains("TopSecretPw42"));
    assert!(!redacted.contains("InlineQuerySecret"));
    assert!(redacted.contains("[REDACTED]"));

    let cfg = PostgresHubConfig::parse_with_env(
        "postgres://photographer:UriPass99@db.studio.internal:5432/mudroom?sslmode=require",
        "studio-hub",
        Some("MUDROOM_PG_PW"),
        &|k| (k == "MUDROOM_PG_PW").then(|| "EnvSecret777".to_owned()),
    )
    .unwrap();
    assert_eq!(cfg.tls_mode(), PostgresTlsMode::Require);
    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains("UriPass99"));
    assert!(!dbg.contains("EnvSecret777"));
    assert!(dbg.contains("[REDACTED]"));

    let scrubbed = cfg.scrub("auth failed for postgres://photographer:UriPass99@db.studio.internal/mudroom with EnvSecret777");
    assert!(!scrubbed.contains("UriPass99"));
    assert!(!scrubbed.contains("EnvSecret777"));

    // Missing env var fails cleanly without leaking
    let err = PostgresHubConfig::parse_with_env(
        "postgres://photographer@db.studio.internal:5432/mudroom",
        "studio-hub",
        Some("UNSET_PG_ENV"),
        &|_| None,
    )
    .unwrap_err();
    assert!(matches!(err, CatalogError::InvalidField { .. }));
}

#[test]
fn postgres_wire_protocol_connect_and_error_redaction_without_libpq() {
    // Minimal pure-Rust Postgres v3 wire server responding to StartupMessage with ErrorResponse ('E')
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
            // Postgres ErrorResponse: 'E' + i32 len + fields ('S' "ERROR\0", 'C' "28P01\0", 'M' "bad pass SecretEcho99\0", '\0')
            let mut payload = Vec::new();
            payload.extend_from_slice(b"SERROR\0C28P01\0Mbad pass SecretEcho99\0\0");
            let total_len = i32::try_from(4 + payload.len()).unwrap();
            let mut frame = Vec::with_capacity(1 + 4 + payload.len());
            frame.push(b'E');
            frame.extend_from_slice(&total_len.to_be_bytes());
            frame.extend_from_slice(&payload);
            let _ = stream.write_all(&frame);
            let _ = stream.flush();
        }
    });

    let uri = format!(
        "postgres://alice:SecretEcho99@127.0.0.1:{}/mudroom?sslmode=disable",
        addr.port()
    );
    let cfg = PostgresHubConfig::parse(&uri, "wire-test", None).unwrap();
    let err = PostgresCatalogStore::connect(cfg).unwrap_err();
    let msg = err.to_string();
    assert!(
        !msg.contains("SecretEcho99"),
        "Postgres wire error leaked secret: {msg}"
    );
    assert!(msg.contains("[REDACTED]"));
    assert!(
        msg.contains("bad pass [REDACTED]"),
        "Postgres DbError message should be surfaced & scrubbed: {msg}"
    );
    server.join().unwrap();
}

#[test]
fn postgres_tls_prefer_does_not_downgrade_to_plaintext_and_normalizes_sslmode_and_redaction() {
    // P1.1 & P1.4: When server replies 'S' to SSLRequest and drops TLS handshake, Prefer MUST NOT
    // open a second plaintext connection and send credentials in the clear.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let done_srv = Arc::clone(&done);
    let server = thread::spawn(move || {
        let mut accepts = 0usize;
        while !done_srv.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    accepts += 1;
                    let _ = stream.set_nonblocking(false);
                    let mut ssl_req = [0u8; 8];
                    let _ = stream.read_exact(&mut ssl_req);
                    let _ = stream.write_all(b"S");
                    let _ = stream.flush();
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
        while let Ok((_stream, _)) = listener.accept() {
            accepts += 1;
        }
        accepts
    });

    let uri = format!(
        "POSTGRES://alice:P%40ssWord99@127.0.0.1:{}/mudroom?sslmode=allow",
        addr.port()
    );
    let cfg = PostgresHubConfig::parse(&uri, "tls-prefer-test", None).unwrap();
    assert_eq!(cfg.tls_mode(), PostgresTlsMode::Prefer);
    let err = PostgresCatalogStore::connect(cfg).unwrap_err();
    done.store(true, Ordering::Release);
    let msg = err.to_string();
    assert!(!msg.contains("P@ssWord99"), "decoded secret leaked: {msg}");
    assert!(
        !msg.contains("P%40ssWord99"),
        "encoded secret leaked: {msg}"
    );
    assert_eq!(
        server.join().unwrap(),
        1,
        "Prefer must not open a second plaintext connection after TLS failure"
    );

    // R2 P1.2: normalize_pg_uri preserves RFC 3986 `%20` without rewriting to `+` in StartupMessage
    let opt_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let opt_addr = opt_listener.local_addr().unwrap();
    let opt_srv = thread::spawn(move || {
        let (mut stream, _) = opt_listener.accept().unwrap();
        let mut buf = vec![0u8; 1024];
        let n = stream.read(&mut buf).unwrap();
        let _ = stream.write_all(b"E\x00\x00\x00\x16SERROR\0C28P01\0Mstop\0\0");
        let _ = stream.flush();
        String::from_utf8_lossy(&buf[..n]).into_owned()
    });
    let opt_uri = format!(
        "postgres://alice@127.0.0.1:{}/db?sslmode=disable&options=-c%20search_path%3Dfoo",
        opt_addr.port()
    );
    let opt_cfg = PostgresHubConfig::parse(&opt_uri, "opt-test", None).unwrap();
    let _ = PostgresCatalogStore::connect(opt_cfg);
    let startup = opt_srv.join().unwrap();
    assert!(
        startup.contains("-c search_path=foo"),
        "expected space-decoded option, got: {startup:?}"
    );
    assert!(
        !startup.contains("-c+search_path"),
        "form-urlencoded '+' corrupted option: {startup:?}"
    );

    // P1.2: Accepted sslmode variants & uppercase schemes parse cleanly
    for u in [
        "POSTGRES://alice@127.0.0.1:5432/db?sslmode=disable",
        "postgres://alice@127.0.0.1:5432/db?sslmode=allow",
        "postgres://alice@127.0.0.1:5432/db?sslmode=verify-ca",
        "postgres://alice@127.0.0.1:5432/db?sslmode=verify-full",
        "postgresql://alice@127.0.0.1:5432/db?sslmode=REQUIRE",
    ] {
        PostgresHubConfig::parse(u, "norm-test", None)
            .unwrap_or_else(|e| panic!("failed to parse {u}: {e}"));
    }

    // P1.3: fallback redaction, percent-decoded scrubbing, `+` in password query params, prose URIs, and validate_env_name
    let r1 = redact_uri_credentials("postgres://alice:Sec/ret99@bad host/db?pass=QueryPassLeak99");
    assert!(!r1.contains("Sec/ret99"), "r1 leaked slash password: {r1}");
    assert!(
        !r1.contains("QueryPassLeak99"),
        "r1 leaked pass= param: {r1}"
    );
    let r2 = redact_uri_credentials("FATAL: postgres://bob:ProsePass99@db.local/app failed");
    assert!(
        !r2.contains("ProsePass99"),
        "r2 leaked prose password: {r2}"
    );

    let cfg_pw = PostgresHubConfig::parse_with_env(
        "postgres://alice:P%40ssWord99@127.0.0.1:5432/db?password=Query%2BSecret+42",
        "scrub-test",
        None,
        &|_| None,
    )
    .unwrap();
    let scrubbed =
        cfg_pw.scrub("err P@ssWord99 and Query+Secret+42 and Query%2BSecret+42 and P%40ssWord99");
    assert!(!scrubbed.contains("P@ssWord99"));
    assert!(!scrubbed.contains("Query+Secret+42"));
    assert!(!scrubbed.contains("Query%2BSecret+42"));
    assert!(!scrubbed.contains("P%40ssWord99"));

    let bad_env = PostgresHubConfig::parse_with_env(
        "postgres://alice@127.0.0.1:5432/db",
        "env-test",
        Some("RawSecret!"),
        &|_| None,
    )
    .unwrap_err();
    assert!(matches!(bad_env, CatalogError::InvalidPath(_)));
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
            pg_password_env: None,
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
                pg_password_env: None,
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
            pg_password_env: None,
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
            pg_password_env: None,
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
fn postgres_live_integration_if_configured() {
    // Unconditionally clean pass in CI when no external Postgres daemon is running;
    // when MUDROOM_TEST_POSTGRES_URI is provided, exercises full live DDL + append + pull + search + sync.
    let Ok(uri) = std::env::var("MUDROOM_TEST_POSTGRES_URI") else {
        return;
    };
    let catalog_id = format!("live-test-{}", std::process::id());
    let cfg = PostgresHubConfig::parse(&uri, &catalog_id, None).unwrap();
    let pg = PostgresCatalogStore::connect(cfg).unwrap();
    let (events, aid1, _aid2) = sample_events("pg-live");
    assert_eq!(pg.append_events(&events).unwrap(), events.len());
    // Idempotent append
    assert_eq!(pg.append_events(&events).unwrap(), 0);
    let hits = pg.search("Kyoto").unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].asset_id, aid1);

    let local = SqliteCatalogStore::open_in_memory().unwrap();
    let rep = sync(&local, &pg).unwrap();
    assert!(rep.converged);
    assert_eq!(rep.pulled_events, events.len());
}
