use std::collections::{BTreeMap, BTreeSet};

use mudroom_catalog::{
    ActorId, CanonicalCatalogSnapshot, CanonicalJsonAdapter, CatalogError, CatalogEvent,
    CatalogExporter, CatalogImporter, CatalogOp, CatalogState, CollectionId, CollectionKind,
    CollectionRole, ColorLabel, ConversionDirection, ConversionReport, CropRect, CurvePoint,
    EditDelta, ExportOptions, ExportTarget, FidelityTier, FieldDiagnostic, Flag, GpsCoords,
    HlcClock, HlcTimestamp, ImportOptions, ImportSource, IptcCore, LocationBinding, LocationKey,
    Orientation, PairKey, PairKind, Rating, SidecarNaming, SmartPredicate, TagPath, Variant,
    VariantId, VariantRef, XmpSidecar, append_actor_event_ndjson, decode_events_ndjson,
    decode_events_ndjson_with_limit, encode_events_ndjson, read_actor_shards,
    resolve_sidecars_for_asset, sidecar_rel_path, write_actor_shard,
};
use mudroom_core::{AssetId, EndpointUri, RelPath};
use tempfile::TempDir;

fn aid(label: &str) -> AssetId {
    AssetId(blake3::hash(label.as_bytes()))
}

fn actor(name: &str) -> ActorId {
    ActorId::parse(name).expect("valid actor id")
}

fn uri(s: &str) -> EndpointUri {
    EndpointUri::parse(s).expect("valid endpoint uri")
}

fn rel(s: &str) -> RelPath {
    RelPath::parse(s).expect("valid rel path")
}

fn tag(s: &str) -> TagPath {
    TagPath::parse(s).expect("valid tag")
}

fn ev(ts: HlcTimestamp, op: CatalogOp) -> CatalogEvent {
    CatalogEvent::new(ts, op).expect("valid catalog event")
}

#[test]
fn domain_primitives_validate_bounds_and_hierarchies() {
    assert_eq!(Rating::new(-1).unwrap().as_i8(), -1);
    assert_eq!(Rating::new(5).unwrap().as_i8(), 5);
    assert!(matches!(
        Rating::new(-2),
        Err(CatalogError::InvalidField { field, .. }) if field == "rating"
    ));
    assert!(matches!(
        Rating::new(6),
        Err(CatalogError::InvalidField { field, .. }) if field == "rating"
    ));
    assert!("abc".parse::<Rating>().is_err());

    assert_eq!(Orientation::new(1).unwrap().as_u8(), 1);
    assert_eq!(Orientation::new(8).unwrap().as_u8(), 8);
    assert!(Orientation::new(0).is_err());
    assert!(Orientation::new(9).is_err());

    assert_eq!("pick".parse::<Flag>().unwrap(), Flag::Pick);
    assert_eq!("reject".parse::<Flag>().unwrap(), Flag::Reject);
    assert_eq!("none".parse::<Flag>().unwrap(), Flag::None);
    assert!("maybe".parse::<Flag>().is_err());

    let t = TagPath::parse("Place | Japan | Kyoto").unwrap();
    assert_eq!(t.as_str(), "Place|Japan|Kyoto");
    assert_eq!(t.leaf(), "Kyoto");
    assert_eq!(t.to_slash_hierarchy(), "Place/Japan/Kyoto");
    assert_eq!(t.parent().unwrap().as_str(), "Place|Japan");
    let ancestors: Vec<String> = t.ancestors().into_iter().map(Into::into).collect();
    assert_eq!(ancestors, vec!["Place", "Place|Japan"]);
    assert!(t.is_in_subtree(&tag("Place")));
    assert!(t.is_in_subtree(&tag("Place|Japan")));
    assert!(!t.is_in_subtree(&tag("Places")));

    assert_eq!(
        TagPath::from_slash_hierarchy("/Place/Japan/Kyoto/").unwrap(),
        t
    );
    assert!(TagPath::parse("").is_err());
    assert!(TagPath::parse("A||B").is_err());
    assert!(TagPath::parse("|A").is_err());
    assert!(TagPath::parse("A|").is_err());

    assert!(ActorId::parse("laptop-mac_01").is_ok());
    assert!(ActorId::parse("").is_err());
    assert!(ActorId::parse("..").is_err());
    assert!(ActorId::parse("a/../b").is_err());
    assert!(ActorId::parse("a/b").is_err());

    assert!(RelPath::parse("../secret.xmp").is_err());
    assert!(RelPath::parse("/etc/passwd").is_err());
    assert!(RelPath::parse("C:\\photos\\a.jpg").is_err());
    assert!(EndpointUri::parse("sftp://user:pass@nas.local/photos").is_err());

    assert!(
        GpsCoords {
            latitude: 91.0,
            longitude: 0.0,
            altitude_m: None,
        }
        .validate()
        .is_err()
    );
    assert!(
        CropRect {
            top: 0.8,
            left: 0.1,
            bottom: 0.2,
            right: 0.9,
            angle_deg: 0.0,
        }
        .validate()
        .is_err()
    );
    assert!(
        EditDelta {
            ev_delta: Some(f64::NAN),
            ..Default::default()
        }
        .validate()
        .is_err()
    );
}

#[test]
fn three_way_model_decouples_locations_tags_collections_and_variants() {
    let raw_id = aid("IMG_0001.CR3");
    let jpg_id = aid("IMG_0001.JPG");
    let pair = PairKey {
        kind: PairKind::RawJpeg,
        stem: "IMG_0001".to_owned(),
        capture_time: Some("2026-12-29T10:15:30Z".to_owned()),
        camera_serial: Some("SN-42".to_owned()),
        group_id: None,
    };

    let mut state = CatalogState::new("kyoto-2026").unwrap();
    let mut clock = HlcClock::new(actor("laptop"), 1_000);

    let nvme = uri("file:///nvme/shoots");
    let nas = uri("smb://nas.local/photos");
    let s3 = uri("s3://my-photo-archive/2026");

    let events = vec![
        ev(
            clock.tick(1_001),
            CatalogOp::UpsertAsset {
                asset_id: raw_id,
                byte_len: Some(48_000_000),
                format: Some("CR3".to_owned()),
                pair_key: Some(pair.clone()),
            },
        ),
        ev(
            clock.tick(1_002),
            CatalogOp::UpsertAsset {
                asset_id: jpg_id,
                byte_len: Some(12_000_000),
                format: Some("JPG".to_owned()),
                pair_key: Some(pair.clone()),
            },
        ),
        ev(
            clock.tick(1_003),
            CatalogOp::UpsertLocation {
                asset_id: raw_id,
                binding: LocationBinding {
                    endpoint_uri: nvme.clone(),
                    rel_path: rel("2026-12-29/IMG_0001.CR3"),
                    present: true,
                    byte_len: Some(48_000_000),
                    mtime_ns: Some(1_700_000_000),
                    sidecar_path: Some(rel("2026-12-29/IMG_0001.CR3.xmp")),
                    sidecar_blake3: None,
                },
            },
        ),
        ev(
            clock.tick(1_004),
            CatalogOp::UpsertLocation {
                asset_id: raw_id,
                binding: LocationBinding {
                    endpoint_uri: nas.clone(),
                    rel_path: rel("archive/IMG_0001.CR3"),
                    present: true,
                    byte_len: Some(48_000_000),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        ),
        ev(
            clock.tick(1_005),
            CatalogOp::UpsertLocation {
                asset_id: raw_id,
                binding: LocationBinding {
                    endpoint_uri: s3.clone(),
                    rel_path: rel("kyoto/IMG_0001.CR3"),
                    present: true,
                    byte_len: Some(48_000_000),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        ),
        ev(
            clock.tick(1_006),
            CatalogOp::SetRating {
                asset_id: raw_id,
                rating: Rating::new(5).unwrap(),
            },
        ),
        ev(
            clock.tick(1_007),
            CatalogOp::SetFlag {
                asset_id: raw_id,
                flag: Flag::Pick,
            },
        ),
        ev(
            clock.tick(1_008),
            CatalogOp::AddTag {
                asset_id: raw_id,
                tag: tag("Place|Japan|Kyoto"),
            },
        ),
        ev(
            clock.tick(1_009),
            CatalogOp::UpsertVariant {
                asset_id: raw_id,
                variant: Variant {
                    id: VariantId::parse("vc-bw").unwrap(),
                    name: Some("B&W Film".to_owned()),
                    is_master: false,
                    look_profile_id: Some("ilford-hp5".to_owned()),
                    edit_delta: EditDelta {
                        ev_delta: Some(0.35),
                        contrast: Some(18.0),
                        saturation: Some(-100.0),
                        tone_curve: vec![
                            CurvePoint { x: 0.0, y: 0.0 },
                            CurvePoint { x: 1.0, y: 1.0 },
                        ],
                        ..Default::default()
                    },
                    foreign_passthrough: BTreeMap::from([(
                        "crs".to_owned(),
                        "<crs:Version>16.2</crs:Version>".to_owned(),
                    )]),
                },
            },
        ),
        ev(
            clock.tick(1_010),
            CatalogOp::UpsertCollection {
                id: CollectionId::parse("set-japan").unwrap(),
                name: "Japan 2026".to_owned(),
                parent_id: None,
                role: CollectionRole::Set,
                sort_order: 1,
                smart_query: None,
            },
        ),
        ev(
            clock.tick(1_011),
            CatalogOp::UpsertCollection {
                id: CollectionId::parse("album-kyoto-selects").unwrap(),
                name: "Kyoto Selects".to_owned(),
                parent_id: Some(CollectionId::parse("set-japan").unwrap()),
                role: CollectionRole::Album,
                sort_order: 2,
                smart_query: None,
            },
        ),
        ev(
            clock.tick(1_012),
            CatalogOp::AddCollectionItem {
                collection_id: CollectionId::parse("album-kyoto-selects").unwrap(),
                item: VariantRef {
                    asset_id: raw_id,
                    variant_id: VariantId::parse("vc-bw").unwrap(),
                },
                order_key: 1.0,
            },
        ),
        ev(
            clock.tick(1_013),
            CatalogOp::UpsertCollection {
                id: CollectionId::parse("smart-5star-japan").unwrap(),
                name: "5★ Japan Picks".to_owned(),
                parent_id: Some(CollectionId::parse("set-japan").unwrap()),
                role: CollectionRole::SmartAlbum,
                sort_order: 3,
                smart_query: Some(SmartPredicate::And(vec![
                    SmartPredicate::RatingGte(Rating::new(5).unwrap()),
                    SmartPredicate::FlagIs(Flag::Pick),
                    SmartPredicate::TagSubtree(tag("Place|Japan")),
                    SmartPredicate::EndpointPrefix("s3://".to_owned()),
                ])),
            },
        ),
    ];

    state.apply_events(&events).unwrap();

    let resolved = state.get_asset(raw_id).unwrap();
    assert_eq!(resolved.locations.len(), 3);
    assert_eq!(resolved.variants.len(), 1);
    assert_eq!(
        state
            .find_by_location(&s3, &rel("kyoto/IMG_0001.CR3"))
            .unwrap()
            .id,
        raw_id
    );
    assert_eq!(state.find_by_pair(&pair).len(), 2);

    let set_col = state
        .get_collection(&CollectionId::parse("set-japan").unwrap())
        .unwrap();
    assert!(matches!(set_col.kind, CollectionKind::Container));

    let smart_hits = state
        .evaluate_smart_collection(&CollectionId::parse("smart-5star-japan").unwrap())
        .unwrap();
    assert_eq!(smart_hits.len(), 1);
    assert_eq!(smart_hits[0].id, raw_id);
}

#[test]
fn crdt_merge_satisfies_commutativity_associativity_idempotency_and_tombstones() {
    let a1 = aid("photo-1");
    let a2 = aid("photo-2");
    let col_id = CollectionId::parse("hero-album").unwrap();

    let laptop = actor("laptop-mac");
    let nas = actor("nas-synology");
    let cloud = actor("cloudtop-agent");

    let mut c_laptop = HlcClock::new(laptop, 5_000);
    let mut c_nas = HlcClock::new(nas, 5_000);
    let mut c_cloud = HlcClock::new(cloud, 5_000);

    // Advance c_nas once so both SetRating events occur at exact (wall_ms=5000, logical=2)
    // and tie-break deterministically on actor_id ("nas-synology" > "laptop-mac").
    let _ = c_nas.tick(5_000);

    let ev_laptop = vec![
        ev(
            c_laptop.tick(5_000),
            CatalogOp::UpsertAsset {
                asset_id: a1,
                byte_len: Some(1000),
                format: Some("RAF".to_owned()),
                pair_key: None,
            },
        ),
        ev(
            c_laptop.tick(5_000),
            CatalogOp::SetRating {
                asset_id: a1,
                rating: Rating::new(4).unwrap(),
            },
        ),
        ev(
            c_laptop.tick(5_010),
            CatalogOp::AddTag {
                asset_id: a1,
                tag: tag("Draft"),
            },
        ),
        ev(
            c_laptop.tick(5_020),
            CatalogOp::RemoveTag {
                asset_id: a1,
                tag: tag("Draft"),
            },
        ),
        ev(
            c_laptop.tick(5_030),
            CatalogOp::AddCollectionItem {
                collection_id: col_id.clone(),
                item: VariantRef::master(a1),
                order_key: 10.0,
            },
        ),
    ];

    let ev_nas = vec![
        ev(
            c_nas.tick(5_000),
            CatalogOp::SetRating {
                asset_id: a1,
                rating: Rating::new(5).unwrap(),
            },
        ),
        ev(
            c_nas.tick(5_005),
            CatalogOp::SetColorLabel {
                asset_id: a1,
                label: Some(ColorLabel::parse("Green").unwrap()),
            },
        ),
        ev(
            c_nas.tick(5_015),
            CatalogOp::AddTag {
                asset_id: a1,
                tag: tag("Draft"),
            },
        ),
        ev(
            c_nas.tick(5_025),
            CatalogOp::UpsertLocation {
                asset_id: a1,
                binding: LocationBinding {
                    endpoint_uri: uri("smb://nas/raw"),
                    rel_path: rel("a1.raf"),
                    present: true,
                    byte_len: Some(1000),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        ),
        ev(
            c_nas.tick(5_035),
            CatalogOp::AddCollectionItem {
                collection_id: col_id.clone(),
                item: VariantRef::master(a2),
                order_key: 5.0,
            },
        ),
    ];

    let ev_cloud = vec![
        ev(
            c_cloud.tick(5_002),
            CatalogOp::SetIptc {
                asset_id: a1,
                iptc: IptcCore {
                    city: Some("Kyoto".to_owned()),
                    country: Some("Japan".to_owned()),
                    ..Default::default()
                },
            },
        ),
        ev(
            c_cloud.tick(5_018),
            CatalogOp::AddTag {
                asset_id: a1,
                tag: tag("Style|Street"),
            },
        ),
        ev(
            c_cloud.tick(5_040),
            CatalogOp::RemoveCollectionItem {
                collection_id: col_id.clone(),
                item: VariantRef::master(a1),
            },
        ),
        ev(
            c_cloud.tick(5_050),
            CatalogOp::AddTag {
                asset_id: a1,
                tag: tag("Draft"),
            },
        ),
    ];

    let mut s_a = CatalogState::new("shared").unwrap();
    s_a.apply_events(&ev_laptop).unwrap();
    let mut s_b = CatalogState::new("shared").unwrap();
    s_b.apply_events(&ev_nas).unwrap();
    let mut s_c = CatalogState::new("shared").unwrap();
    s_c.apply_events(&ev_cloud).unwrap();

    // Commutativity: merge(A, B) == merge(B, A)
    assert_eq!(s_a.merged(&s_b), s_b.merged(&s_a));
    assert_eq!(s_b.merged(&s_c), s_c.merged(&s_b));
    assert_eq!(s_a.merged(&s_c), s_c.merged(&s_a));

    // Associativity across all 6 fold orders.
    let expected = s_a.merged(&s_b).merged(&s_c);
    let perms = [
        s_a.merged(&s_b.merged(&s_c)),
        s_b.merged(&s_a).merged(&s_c),
        s_b.merged(&s_c).merged(&s_a),
        s_c.merged(&s_a).merged(&s_b),
        s_c.merged(&s_b).merged(&s_a),
    ];
    for p in &perms {
        assert_eq!(p, &expected);
    }

    // Idempotency: merge(X, X) == X
    assert_eq!(expected.merged(&expected), expected);

    // Event-order & duplicate-replay invariance.
    let mut all_events = Vec::new();
    all_events.extend(ev_laptop);
    all_events.extend(ev_nas);
    all_events.extend(ev_cloud);

    let mut forward = CatalogState::new("shared").unwrap();
    forward.apply_events(&all_events).unwrap();
    assert_eq!(forward, expected);

    let mut reversed_plus_dups = all_events.clone();
    reversed_plus_dups.reverse();
    reversed_plus_dups.extend(all_events);
    let mut replayed = CatalogState::new("shared").unwrap();
    replayed.apply_events(&reversed_plus_dups).unwrap();
    assert_eq!(replayed, expected);

    let merged_a1 = expected.get_asset(a1).unwrap();
    assert_eq!(merged_a1.metadata.rating.as_i8(), 5);
    assert_eq!(merged_a1.metadata.color_label.unwrap().as_str(), "Green");
    assert_eq!(merged_a1.metadata.iptc.city.as_deref(), Some("Kyoto"));
    assert!(merged_a1.metadata.tags.contains(&tag("Style|Street")));
    assert!(merged_a1.metadata.tags.contains(&tag("Draft")));

    let col = expected.get_collection(&col_id).unwrap();
    assert_eq!(
        col.kind,
        CollectionKind::Static {
            items: vec![VariantRef::master(a2)]
        }
    );

    // Tombstone safety: removing Draft at 6000 beats older add in s_b (5015).
    let mut tomb_only = s_a.merged(&s_b);
    let mut c_del = HlcClock::new(actor("deleter"), 6_000);
    tomb_only
        .apply_event(&ev(
            c_del.tick(6_000),
            CatalogOp::RemoveTag {
                asset_id: a1,
                tag: tag("Draft"),
            },
        ))
        .unwrap();
    let still_deleted = tomb_only.merged(&s_b);
    assert!(
        !still_deleted
            .get_asset(a1)
            .unwrap()
            .metadata
            .tags
            .contains(&tag("Draft"))
    );

    // Location tombstone safety.
    let loc_key = LocationKey {
        endpoint_uri: uri("smb://nas/raw"),
        rel_path: rel("a1.raf"),
    };
    tomb_only
        .apply_event(&ev(
            c_del.tick(6_010),
            CatalogOp::RemoveLocation {
                asset_id: a1,
                key: loc_key,
            },
        ))
        .unwrap();
    assert!(
        tomb_only
            .merged(&s_b)
            .get_asset(a1)
            .unwrap()
            .locations
            .is_empty()
    );
}

#[test]
fn actor_sharded_ndjson_and_canonical_json_snapshot_roundtrip_and_reject_bad_inputs() {
    let dir = TempDir::new().unwrap();
    let events_dir = dir.path().join("events");
    let snap_path = dir.path().join("catalog.mudroom.cat.json");

    let a1 = aid("raw-frame-1");
    let actor_a = actor("agent-alpha");
    let actor_b = actor("agent-beta");

    let mut clk_a = HlcClock::new(actor_a.clone(), 10_000);
    let mut clk_b = HlcClock::new(actor_b.clone(), 10_000);

    let e1 = ev(
        clk_a.tick(10_001),
        CatalogOp::UpsertAsset {
            asset_id: a1,
            byte_len: Some(25_000_000),
            format: Some("NEF".to_owned()),
            pair_key: None,
        },
    );
    let e2 = ev(
        clk_a.tick(10_002),
        CatalogOp::SetTitle {
            asset_id: a1,
            title: Some("Fushimi Inari".to_owned()),
        },
    );
    let e3 = ev(
        clk_b.tick(10_003),
        CatalogOp::AddTag {
            asset_id: a1,
            tag: tag("Place|Japan|Kyoto"),
        },
    );

    write_actor_shard(&events_dir, &actor_a, std::slice::from_ref(&e1)).unwrap();
    append_actor_event_ndjson(&events_dir, &e2).unwrap();
    write_actor_shard(&events_dir, &actor_b, &[e3]).unwrap();

    let loaded_events = read_actor_shards(&events_dir).unwrap();
    assert_eq!(loaded_events.len(), 3);

    let mut state = CatalogState::new("travel").unwrap();
    state.apply_events(&loaded_events).unwrap();

    let snap =
        CanonicalCatalogSnapshot::new(state.clone(), Some("2026-12-30T03:00:00Z".into())).unwrap();
    snap.write_to_file(&snap_path).unwrap();
    let reloaded = CanonicalCatalogSnapshot::read_from_file(&snap_path).unwrap();
    assert_eq!(reloaded.schema_version, 1);
    assert_eq!(reloaded.state, state);

    let bad_ver = r#"{"schema_version": 99, "state": {"catalog_id": "x"}}"#;
    assert!(matches!(
        CanonicalCatalogSnapshot::from_json(bad_ver),
        Err(CatalogError::UnsupportedSchemaVersion(99))
    ));

    let bad_ndjson = format!(
        "{}\n{{\"bad\":true}}\n",
        encode_events_ndjson(&[e1]).unwrap().trim()
    );
    assert!(matches!(
        decode_events_ndjson(&bad_ndjson),
        Err(CatalogError::Json(_))
    ));

    let bad_rating_ndjson = format!(
        r#"{{"ts":{{"wall_ms":1,"logical":0,"actor_id":"a"}},"op":"set_rating","asset_id":"{}","rating":9}}"#,
        a1.to_hex()
    );
    assert!(decode_events_ndjson(&bad_rating_ndjson).is_err());

    let oversized = "{}".repeat(100);
    assert!(matches!(
        decode_events_ndjson_with_limit(&oversized, 32),
        Err(CatalogError::PayloadTooLarge { .. })
    ));
}

#[test]
fn lossless_xmp_preserves_foreign_namespaces_subtrees_comments_and_xml_escaping() {
    let raw_xmp = r#"<?xpacket begin="﻿" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/" x:xmptk="Adobe XMP Core 7.0-c000">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about=""
    xmlns:xmp="http://ns.adobe.com/xap/1.0/"
    xmlns:dc="http://purl.org/dc/elements/1.1/"
    xmlns:lr="http://ns.adobe.com/lightroom/1.0/"
    xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/"
    xmlns:darktable="http://darktable.sf.net/"
    xmlns:digiKam="http://www.digikam.org/ns/1.0/"
    xmlns:photomechanic="http://ns.camerabits.com/photomechanic/1.0/"
    xmp:Rating="3"
    crs:Version="16.2"
    crs:Exposure2012="+0.75"
    photomechanic:ColorClass="1"
    photomechanic:CustomNote="Keep &amp; Preserve &lt;tag&gt; &quot;quoted&quot; &apos;single&apos;">
   <!-- preserved vendor comment -->
   <crs:ToneCurvePV2012>
    <rdf:Seq>
     <rdf:li>0, 0</rdf:li>
     <rdf:li>128, 142</rdf:li>
     <rdf:li>255, 255</rdf:li>
    </rdf:Seq>
   </crs:ToneCurvePV2012>
   <crs:MaskGroupBasedCorrections>
    <rdf:Seq>
     <rdf:li rdf:parseType="Resource">
      <crs:Name>Sky &amp; &lt;Clouds&gt;</crs:Name>
      <crs:CorrectionActive>True</crs:CorrectionActive>
     </rdf:li>
    </rdf:Seq>
   </crs:MaskGroupBasedCorrections>
   <darktable:history>
    <rdf:Seq>
     <rdf:li darktable:num="0" darktable:operation="colorin" darktable:enabled="1"/>
    </rdf:Seq>
   </darktable:history>
   <digiKam:TagsList>
    <rdf:Seq>
     <rdf:li>Place/Japan/Kyoto</rdf:li>
    </rdf:Seq>
   </digiKam:TagsList>
  </rdf:Description>
  <rdf:Description rdf:about="" xmlns:vendor="http://example.com/vendor/1.0/" vendor:Sig="keep-me">
   <vendor:Opaque>A &amp; B &lt;C&gt;</vendor:Opaque>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#;

    let mut sidecar = XmpSidecar::parse(raw_xmp).unwrap();
    assert_eq!(sidecar.metadata.rating.as_i8(), 3);
    assert_eq!(
        sidecar.foreign_attribute(
            "http://ns.adobe.com/camera-raw-settings/1.0/",
            "Exposure2012"
        ),
        Some("+0.75")
    );
    assert_eq!(
        sidecar.foreign_attribute("http://ns.camerabits.com/photomechanic/1.0/", "CustomNote"),
        Some("Keep & Preserve <tag> \"quoted\" 'single'")
    );

    let id = aid("xmp-roundtrip-asset");
    sidecar.asset_id = Some(id);
    sidecar.metadata.rating = Rating::new(5).unwrap();
    sidecar.metadata.flag = Flag::Pick;
    sidecar.metadata.color_label = Some(ColorLabel::parse("Red").unwrap());
    sidecar.metadata.title = Some("京都 & \"Mt. Fuji\" <2026> 'Raw'".to_owned());
    sidecar.metadata.description = Some("1 < 2 & 3 > 1 \"quoted\" 'apos'".to_owned());
    sidecar.metadata.creator = vec!["Alice & Bob".to_owned()];
    sidecar.metadata.rights = Some("© 2026 <Studio>".to_owned());
    sidecar.metadata.capture_time = Some("2026-12-29T09:30:00+09:00".to_owned());
    sidecar.metadata.orientation = Some(Orientation::new(6).unwrap());
    sidecar.metadata.tags = BTreeSet::from([tag("Place|Japan|Kyoto"), tag("Client|Acme & Co")]);
    sidecar.edit_delta = Some(EditDelta {
        ev_delta: Some(-0.25),
        wb_temp_k: Some(5400.0),
        crop: Some(CropRect {
            top: 0.1,
            left: 0.1,
            bottom: 0.9,
            right: 0.9,
            angle_deg: -1.5,
        }),
        ..Default::default()
    });
    sidecar.variants = vec![Variant {
        id: VariantId::parse("vc-1").unwrap(),
        name: Some("Warm <Gold>".to_owned()),
        is_master: false,
        look_profile_id: Some("kodak-portra".to_owned()),
        edit_delta: EditDelta {
            vibrance: Some(12.0),
            ..Default::default()
        },
        foreign_passthrough: BTreeMap::new(),
    }];

    let rewritten = sidecar.to_xml_string().unwrap();

    let xml_doc = roxmltree::Document::parse(&rewritten).unwrap();
    assert!(rewritten.contains("<crs:ToneCurvePV2012>"));
    assert!(rewritten.contains("<crs:MaskGroupBasedCorrections>"));
    assert!(rewritten.contains("Sky &amp; &lt;Clouds&gt;"));
    assert!(rewritten.contains("<darktable:history>"));
    assert!(rewritten.contains("<digiKam:TagsList>"));
    assert!(rewritten.contains("photomechanic:ColorClass=\"1\""));
    assert!(rewritten.contains("vendor:Sig=\"keep-me\""));
    assert!(rewritten.contains("<!-- preserved vendor comment -->"));
    assert!(
        xml_doc
            .root_element()
            .has_tag_name(("adobe:ns:meta/", "xmpmeta"))
    );

    let reparsed = XmpSidecar::parse(&rewritten).unwrap();
    assert_eq!(reparsed.asset_id, Some(id));
    assert_eq!(reparsed.metadata.rating.as_i8(), 5);
    assert_eq!(reparsed.metadata.flag, Flag::Pick);
    assert_eq!(
        reparsed.metadata.color_label.as_ref().unwrap().as_str(),
        "Red"
    );
    assert_eq!(
        reparsed.metadata.title.as_deref(),
        Some("京都 & \"Mt. Fuji\" <2026> 'Raw'")
    );
    assert_eq!(
        reparsed.metadata.description.as_deref(),
        Some("1 < 2 & 3 > 1 \"quoted\" 'apos'")
    );
    assert_eq!(reparsed.metadata.creator, vec!["Alice & Bob"]);
    assert_eq!(reparsed.metadata.rights.as_deref(), Some("© 2026 <Studio>"));
    assert_eq!(
        reparsed.metadata.orientation,
        Some(Orientation::new(6).unwrap())
    );
    assert_eq!(
        reparsed.metadata.tags,
        BTreeSet::from([tag("Place|Japan|Kyoto"), tag("Client|Acme & Co")])
    );
    assert_eq!(reparsed.edit_delta, sidecar.edit_delta);
    assert_eq!(reparsed.variants, sidecar.variants);
    assert_eq!(
        reparsed.foreign_attribute("http://ns.camerabits.com/photomechanic/1.0/", "CustomNote"),
        Some("Keep & Preserve <tag> \"quoted\" 'single'")
    );
    assert_eq!(
        reparsed.foreign_children_xml().len(),
        sidecar.foreign_children_xml().len()
    );
    assert_eq!(reparsed.foreign_descriptions_xml().len(), 1);
}

#[test]
fn raw_plus_jpeg_dual_sidecars_avoid_collisions_and_report_conflicts() {
    let raw_path = rel("2026/IMG_0001.CR3");
    let jpg_path = rel("2026/IMG_0001.JPG");
    assert_eq!(
        sidecar_rel_path(&raw_path, SidecarNaming::Stem).unwrap(),
        rel("2026/IMG_0001.xmp")
    );
    assert_eq!(
        sidecar_rel_path(&jpg_path, SidecarNaming::FileWithExt).unwrap(),
        rel("2026/IMG_0001.JPG.xmp")
    );

    let raw_id = aid("IMG_0001.CR3");
    let jpg_id = aid("IMG_0001.JPG");

    let mut raw_xmp = XmpSidecar {
        asset_id: Some(raw_id),
        ..Default::default()
    };
    raw_xmp.metadata.rating = Rating::new(5).unwrap();
    let raw_xml = raw_xmp.to_xml_string().unwrap();

    let res = resolve_sidecars_for_asset(
        &jpg_path,
        Some(jpg_id),
        &[(rel("2026/IMG_0001.xmp"), raw_xml.as_str())],
    )
    .unwrap();
    assert_eq!(res.target_path, rel("2026/IMG_0001.JPG.xmp"));
    assert_eq!(res.stem_owned_by_other, Some(raw_id));
    assert!(res.sidecar.is_none());
    assert!(res.conflict.is_none());

    let mut full_xmp = XmpSidecar {
        asset_id: Some(raw_id),
        ..Default::default()
    };
    full_xmp.metadata.rating = Rating::new(2).unwrap();
    let full_xml = full_xmp.to_xml_string().unwrap();

    let conflict_res = resolve_sidecars_for_asset(
        &raw_path,
        Some(raw_id),
        &[
            (rel("2026/IMG_0001.xmp"), raw_xml.as_str()),
            (rel("2026/IMG_0001.CR3.xmp"), full_xml.as_str()),
        ],
    )
    .unwrap();
    assert_eq!(conflict_res.target_path, rel("2026/IMG_0001.CR3.xmp"));
    let conflict = conflict_res
        .conflict
        .expect("divergent dual sidecars must surface conflict");
    assert_eq!(conflict.differing_fields, vec!["xmp:Rating"]);
}

#[test]
fn xmp_parser_rejects_dtd_malformed_xml_and_invalid_fields() {
    let dtd = r#"<?xml version="1.0"?><!DOCTYPE xmp [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description/></rdf:RDF></x:xmpmeta>"#;
    assert!(matches!(
        XmpSidecar::parse(dtd),
        Err(CatalogError::InvalidXml(_))
    ));

    assert!(matches!(
        XmpSidecar::parse("<x:xmpmeta><unclosed>"),
        Err(CatalogError::InvalidXml(_))
    ));

    assert!(matches!(
        XmpSidecar::parse("<html><body>not xmp</body></html>"),
        Err(CatalogError::InvalidXmp(_))
    ));

    let bad_rating = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:xmp="http://ns.adobe.com/xap/1.0/"><rdf:Description xmp:Rating="9"/></rdf:RDF></x:xmpmeta>"#;
    assert!(matches!(
        XmpSidecar::parse(bad_rating),
        Err(CatalogError::InvalidField { field, .. }) if field == "xmp:Rating"
    ));

    let bad_ori = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:tiff="http://ns.adobe.com/tiff/1.0/"><rdf:Description tiff:Orientation="0"/></rdf:RDF></x:xmpmeta>"#;
    assert!(matches!(
        XmpSidecar::parse(bad_ori),
        Err(CatalogError::InvalidField { field, .. }) if field == "tiff:Orientation"
    ));

    let bad_b3 = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:mudroom="https://libimg.github.io/mudroom/ns/1.0/"><rdf:Description mudroom:Blake3="not-a-valid-blake3-hash"/></rdf:RDF></x:xmpmeta>"#;
    assert!(matches!(
        XmpSidecar::parse(bad_b3),
        Err(CatalogError::InvalidField { field, .. }) if field == "mudroom:Blake3"
    ));

    assert!(matches!(
        XmpSidecar::parse_with_max_bytes("<x:xmpmeta/>", 4),
        Err(CatalogError::PayloadTooLarge { .. })
    ));
}

#[test]
fn adapter_contract_and_fidelity_report_roundtrip() {
    let dir = TempDir::new().unwrap();
    let out_file = dir.path().join("export.mudroom.cat.json");
    let dry_file = dir.path().join("dry.mudroom.cat.json");

    let mut state = CatalogState::new("studio").unwrap();
    let mut clk = HlcClock::new(actor("mac"), 100);
    state
        .apply_event(&ev(
            clk.tick(101),
            CatalogOp::SetRating {
                asset_id: aid("frame-a"),
                rating: Rating::new(4).unwrap(),
            },
        ))
        .unwrap();

    let adapter = CanonicalJsonAdapter;
    let dry_report = adapter
        .export(
            &state,
            &ExportTarget::Path(dry_file.clone()),
            &ExportOptions {
                dry_run: true,
                include_lossless_diagnostics: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(dry_report.dry_run);
    assert!(!dry_file.exists());
    assert_eq!(dry_report.count_tier(FidelityTier::Lossless), 1);

    let write_report = adapter
        .export(
            &state,
            &ExportTarget::Path(out_file.clone()),
            &ExportOptions {
                include_lossless_diagnostics: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(!write_report.dry_run);
    assert!(out_file.exists());

    let imported = adapter
        .import(
            &ImportSource::Path(out_file),
            &ImportOptions::new(actor("import-cli"), "studio"),
        )
        .unwrap();
    assert_eq!(imported.state, state);
    assert_eq!(imported.report.assets_processed, 1);

    let mut mixed_report = ConversionReport::new("lightroom", ConversionDirection::Import, false);
    mixed_report.push_diagnostic(FieldDiagnostic {
        tier: FidelityTier::Lossless,
        field: "xmp:Rating".to_owned(),
        asset_id: Some(aid("frame-a")),
        path: None,
        message: "exact".to_owned(),
    });
    mixed_report.push_diagnostic(FieldDiagnostic {
        tier: FidelityTier::Approximate,
        field: "crs:Exposure2012".to_owned(),
        asset_id: Some(aid("frame-a")),
        path: None,
        message: "mapped EV".to_owned(),
    });
    mixed_report.push_diagnostic(FieldDiagnostic {
        tier: FidelityTier::Passthrough,
        field: "crs:ToneCurvePV2012".to_owned(),
        asset_id: Some(aid("frame-a")),
        path: None,
        message: "preserved verbatim".to_owned(),
    });
    assert_eq!(mixed_report.count_tier(FidelityTier::Lossless), 1);
    assert_eq!(mixed_report.count_tier(FidelityTier::Approximate), 1);
    assert_eq!(mixed_report.count_tier(FidelityTier::Passthrough), 1);
}

#[test]
fn hlc_clock_and_smart_predicates_handle_skew_and_boolean_ops() {
    let a = actor("alpha");
    let b = actor("beta");
    let mut clk_a = HlcClock::new(a.clone(), 10_000);
    let mut clk_b = HlcClock::new(b, 5_000);

    // Physical clock skew backward still yields strictly monotonic HLC.
    let t1 = clk_a.tick(9_000);
    let t2 = clk_a.tick(8_000);
    assert!(t1 < t2);
    assert_eq!(t1.wall_ms, 10_000);

    // Receive advances lagging clock past remote wall_ms + logical.
    let r = clk_b.receive(6_000, &t2);
    assert_eq!(r.wall_ms, 10_000);
    assert!(r.logical > t2.logical);

    let mut state = CatalogState::new("pred-test").unwrap();
    let p1 = aid("p1");
    let p2 = aid("p2");
    let mut clk = HlcClock::new(a, 100);
    state
        .apply_events(&[
            ev(
                clk.tick(101),
                CatalogOp::SetRating {
                    asset_id: p1,
                    rating: Rating::new(4).unwrap(),
                },
            ),
            ev(
                clk.tick(102),
                CatalogOp::SetCaptureInfo {
                    asset_id: p1,
                    capture_time: Some("2026-12-29T12:00:00Z".into()),
                    camera_make: Some("FUJIFILM".into()),
                    camera_model: Some("X-T5".into()),
                    lens: None,
                    orientation: Some(Orientation::NORMAL),
                    gps: None,
                },
            ),
            ev(
                clk.tick(103),
                CatalogOp::SetFlag {
                    asset_id: p2,
                    flag: Flag::Reject,
                },
            ),
            ev(
                clk.tick(104),
                CatalogOp::UpsertCollection {
                    id: CollectionId::parse("smart-fuji-non-reject").unwrap(),
                    name: "Fuji Keepers".into(),
                    parent_id: None,
                    role: CollectionRole::SmartAlbum,
                    sort_order: 1,
                    smart_query: Some(SmartPredicate::And(vec![
                        SmartPredicate::Not(Box::new(SmartPredicate::FlagIs(Flag::Reject))),
                        SmartPredicate::Or(vec![
                            SmartPredicate::CameraContains("x-t5".into()),
                            SmartPredicate::RatingEq(Rating::new(5).unwrap()),
                        ]),
                    ])),
                },
            ),
        ])
        .unwrap();

    let hits = state
        .evaluate_smart_collection(&CollectionId::parse("smart-fuji-non-reject").unwrap())
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, p1);
}
