use mudroom_catalog::{
    ActorId, CatalogError, CatalogEvent, CatalogOp, CatalogState, CatalogStore, ClusterId,
    DeleteTagMode, FaceRegion, HlcClock, PersonId, RegionId, RegionKind, RegionRect, RegionSplit,
    RegionSubject, RejectReason, SearchSort, SmartPredicate, SqliteCatalogStore,
    TagCollisionPolicy, TagKey, TagPath, TagProvenance, TagValue, XmpSidecar, assign_region_person,
    merge_persons, name_cluster, reject_region, split_faces_to_person,
    summarize_people_and_clusters, sync_asset_regions_to_xmp, upsert_face_region,
};
use mudroom_core::{AssetId, parse_query};

#[test]
fn people_face_regions_crdt_mwg_rs_xmp_and_search_pushdown() {
    let actor = ActorId::parse("people-tester").unwrap();
    let mut clock = HlcClock::new(actor.clone(), 30_000);
    let mut state = CatalogState::new("people-test").unwrap();

    let a1 = AssetId(blake3::hash(b"face-photo-1"));
    let a2 = AssetId(blake3::hash(b"face-photo-2"));
    state
        .apply_events(&[
            CatalogEvent::new(
                clock.tick(30_000),
                CatalogOp::UpsertAsset {
                    asset_id: a1,
                    byte_len: None,
                    format: None,
                    pair_key: None,
                },
            )
            .unwrap(),
            CatalogEvent::new(
                clock.tick(30_001),
                CatalogOp::UpsertAsset {
                    asset_id: a2,
                    byte_len: None,
                    format: None,
                    pair_key: None,
                },
            )
            .unwrap(),
        ])
        .unwrap();

    let r1 = RegionId::parse("face-1").unwrap();
    let r2 = RegionId::parse("face-2").unwrap();
    let r3 = RegionId::parse("face-3").unwrap();
    let alice = PersonId::parse("alice").unwrap();
    let bob = PersonId::parse("bob").unwrap();
    let cl_a = ClusterId::parse("cl-01").unwrap();

    // Auto region for Bob on a1, then WrongPerson(bob) + AssignRegionPerson(alice).
    upsert_face_region(
        &mut state,
        &mut clock,
        30_010,
        a1,
        FaceRegion {
            id: r1.clone(),
            rect: RegionRect {
                x: 0.2,
                y: 0.1,
                w: 0.3,
                h: 0.4,
            },
            kind: RegionKind::Face,
            subject: RegionSubject::Named(bob.clone()),
            display_name: Some("Bob".to_owned()),
            provenance: TagProvenance::Auto {
                model: "insightface".to_owned(),
                model_version: "v1".to_owned(),
                confidence: 0.72,
            },
            detector_landmarks: None,
        },
    )
    .unwrap();

    reject_region(
        &mut state,
        &mut clock,
        30_020,
        a1,
        r1.clone(),
        RejectReason::WrongPerson("bob".to_owned()),
    )
    .unwrap();
    assign_region_person(
        &mut state,
        &mut clock,
        30_030,
        a1,
        r1.clone(),
        alice.clone(),
    )
    .unwrap();

    // Auto cluster region on a1 (`r2`) + a2 (`r3`), then name_cluster -> Bob, then split `r3` -> Carol, then merge Bob -> Alice!
    upsert_face_region(
        &mut state,
        &mut clock,
        30_040,
        a1,
        FaceRegion {
            id: r2.clone(),
            rect: RegionRect {
                x: 0.6,
                y: 0.2,
                w: 0.2,
                h: 0.3,
            },
            kind: RegionKind::Face,
            subject: RegionSubject::Cluster(cl_a.clone()),
            display_name: None,
            provenance: TagProvenance::Auto {
                model: "insightface".to_owned(),
                model_version: "v1".to_owned(),
                confidence: 0.85,
            },
            detector_landmarks: None,
        },
    )
    .unwrap();
    upsert_face_region(
        &mut state,
        &mut clock,
        30_050,
        a2,
        FaceRegion {
            id: r3.clone(),
            rect: RegionRect {
                x: 0.1,
                y: 0.2,
                w: 0.25,
                h: 0.25,
            },
            kind: RegionKind::Face,
            subject: RegionSubject::Cluster(cl_a.clone()),
            display_name: None,
            provenance: TagProvenance::Auto {
                model: "insightface".to_owned(),
                model_version: "v1".to_owned(),
                confidence: 0.88,
            },
            detector_landmarks: None,
        },
    )
    .unwrap();

    // Before naming cluster: summarize_people_and_clusters reports cluster `cl-01` with 2 faces.
    let pre = summarize_people_and_clusters(&state);
    assert_eq!(pre.clusters.len(), 1);
    assert_eq!(pre.clusters[0].region_count, 2);

    name_cluster(
        &mut state,
        &mut clock,
        30_060,
        cl_a,
        "Bob",
        Some(bob.clone()),
    )
    .unwrap();
    split_faces_to_person(
        &mut state,
        &mut clock,
        30_070,
        vec![RegionSplit {
            asset_id: a2,
            region_id: r3,
            from_person_id: Some(bob.clone()),
        }],
        "Carol",
        Some(PersonId::parse("carol").unwrap()),
    )
    .unwrap();
    merge_persons(&mut state, &mut clock, 30_080, bob, alice.clone()).unwrap();

    let post = summarize_people_and_clusters(&state);
    assert_eq!(post.clusters.len(), 0);
    assert!(
        post.people
            .iter()
            .any(|p| p.person.id == alice && p.region_count == 2)
    );

    // MWG-RS XMP round-trip (`mwg-rs:Regions` + `mudroom:*` attributes).
    let xmp = sync_asset_regions_to_xmp(&state, a1, Some((4000, 3000))).unwrap();
    let xml = xmp.to_xml_string().unwrap();
    assert!(xml.contains("mwg-rs:Regions"));
    assert!(xml.contains("stArea:x=\"0.35")); // 0.2 + 0.3/2 = 0.35
    let parsed_xmp = XmpSidecar::parse(&xml).unwrap();
    assert_eq!(parsed_xmp.metadata.face_regions.len(), 2);
    assert_eq!(parsed_xmp.mwg_dimensions, Some((4000, 3000)));

    // SearchDSL + SQLite pushdown parity (`pass.face_count:>=2`, `person:Alice`).
    let pq = parse_query("pass.face_count:>=2").unwrap();
    let pred = SmartPredicate::from_parsed_query(&pq).unwrap().unwrap();
    assert!(pred.matches_in(&state.get_asset(a1).unwrap(), &state));
    assert!(!pred.matches_in(&state.get_asset(a2).unwrap(), &state));

    let sqlite = SqliteCatalogStore::open_in_memory().unwrap();
    sqlite.rebuild_from_state(&state).unwrap();
    let hits = sqlite
        .search_with_predicate(&mudroom_catalog::CatalogPredicateQuery {
            predicate: Some(pred),
            sort: SearchSort::Captured,
            desc: true,
            limit: 50,
            offset: 0,
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].asset_id, a1);
}

#[test]
fn tag_hierarchy_crud_cycle_detection_and_provenance() {
    let actor = ActorId::parse("tag-tester").unwrap();
    let mut clock = HlcClock::new(actor.clone(), 40_000);
    let mut state = CatalogState::new("tag-tree-test").unwrap();

    let a1 = AssetId(blake3::hash(b"tag-a1"));
    let a2 = AssetId(blake3::hash(b"tag-a2"));
    let place_japan = TagPath::parse("Place|Japan").unwrap();
    let place_kyoto = TagPath::parse("Place|Japan|Kyoto").unwrap();
    let travel = TagPath::parse("Travel").unwrap();

    state
        .apply_events(&[
            CatalogEvent::new(
                clock.tick(40_000),
                CatalogOp::UpsertAsset {
                    asset_id: a1,
                    byte_len: None,
                    format: None,
                    pair_key: None,
                },
            )
            .unwrap(),
            CatalogEvent::new(
                clock.tick(40_001),
                CatalogOp::UpsertAsset {
                    asset_id: a2,
                    byte_len: None,
                    format: None,
                    pair_key: None,
                },
            )
            .unwrap(),
            CatalogEvent::new(
                clock.tick(40_002),
                CatalogOp::AddTag {
                    asset_id: a1,
                    tag: place_kyoto.clone(),
                },
            )
            .unwrap(),
            CatalogEvent::new(
                clock.tick(40_003),
                CatalogOp::AddTag {
                    asset_id: a2,
                    tag: travel.clone(),
                },
            )
            .unwrap(),
            CatalogEvent::new(
                clock.tick(40_004),
                CatalogOp::SetTypedTag {
                    asset_id: a2,
                    key: TagKey::new("kw", "Place|Japan|Kyoto").unwrap(),
                    value: Some(TagValue::Keyword {
                        value: "Place|Japan|Kyoto".to_owned(),
                    }),
                    provenance: TagProvenance::Auto {
                        model: "clip".to_owned(),
                        model_version: "v1".to_owned(),
                        confidence: 0.77,
                    },
                },
            )
            .unwrap(),
        ])
        .unwrap();

    // Verify rollup counts + auto_pending_count.
    let tree = state.tag_tree_rollups();
    let place_node = tree.iter().find(|n| n.path.as_str() == "Place").unwrap();
    assert_eq!(place_node.subtree_count, 2);
    assert_eq!(place_node.auto_pending_count, 1);

    // Cycle detection: reparenting `Place|Japan` under `Place|Japan|Kyoto` MUST return CycleDetected!
    let cycle_err = state
        .reparent_tag(
            &mut clock,
            40_010,
            &place_japan,
            Some(&place_kyoto),
            TagCollisionPolicy::Reject,
        )
        .unwrap_err();
    assert!(matches!(cycle_err, CatalogError::CycleDetected { .. }));

    // Rename `Place|Japan` -> `Place|Nippon` cascades to `Place|Nippon|Kyoto`.
    state
        .rename_tag(
            &mut clock,
            40_020,
            &place_japan,
            "Nippon",
            TagCollisionPolicy::Reject,
        )
        .unwrap();
    assert!(
        state
            .get_asset(a1)
            .unwrap()
            .metadata
            .tags
            .contains(&TagPath::parse("Place|Nippon|Kyoto").unwrap())
    );

    // Reparent `Place|Nippon` under `Travel` -> `Travel|Nippon|Kyoto`.
    state
        .reparent_tag(
            &mut clock,
            40_030,
            &TagPath::parse("Place|Nippon").unwrap(),
            Some(&travel),
            TagCollisionPolicy::Reject,
        )
        .unwrap();
    assert!(
        state
            .get_asset(a1)
            .unwrap()
            .metadata
            .tags
            .contains(&TagPath::parse("Travel|Nippon|Kyoto").unwrap())
    );

    // Delete `Travel|Nippon` with ReparentChildren moves `Travel|Nippon|Kyoto` -> `Travel|Kyoto`.
    state
        .delete_tag(
            &mut clock,
            40_040,
            &TagPath::parse("Travel|Nippon").unwrap(),
            DeleteTagMode::ReparentChildren,
        )
        .unwrap();
    assert!(
        state
            .get_asset(a1)
            .unwrap()
            .metadata
            .tags
            .contains(&TagPath::parse("Travel|Kyoto").unwrap())
    );

    // Delete `Travel|Kyoto` with DeleteSubtree emits DismissedAutoTag on a2's auto-tagged entry.
    state
        .delete_tag(
            &mut clock,
            40_050,
            &TagPath::parse("Travel|Kyoto").unwrap(),
            DeleteTagMode::DeleteSubtree,
        )
        .unwrap();
    let a2_obj = state.get_asset(a2).unwrap();
    assert!(
        a2_obj
            .metadata
            .rejected_tags
            .contains_key(&TagKey::new("kw", "Travel|Kyoto").unwrap())
    );
}
