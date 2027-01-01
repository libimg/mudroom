use mudroom_catalog::{
    ActorId, CatalogError, CatalogEvent, CatalogOp, CatalogState, CatalogStore, ClusterId,
    DeleteTagMode, FaceRegion, HlcClock, PersonId, PublishRecord, PublishSourceTier, PublishStatus,
    RegionId, RegionKind, RegionRect, RegionSplit, RegionSubject, RejectReason, SearchSort,
    SmartPredicate, SqliteCatalogStore, TagCollisionPolicy, TagKey, TagPath, TagProvenance,
    TagValue, VariantId, XmpSidecar, assign_region_person, merge_persons, name_cluster,
    reject_region, split_faces_to_person, summarize_people_and_clusters, sync_asset_regions_to_xmp,
    upsert_face_region,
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

#[test]
fn r1_regressions_region_commutativity_wrong_person_and_retract_publish_order() {
    let actor_a = ActorId::parse("actor-a").unwrap();
    let actor_b = ActorId::parse("actor-b").unwrap();
    let mut clock_a = HlcClock::new(actor_a, 50_000);
    let mut clock_b = HlcClock::new(actor_b, 50_000);

    let asset_id = AssetId(blake3::hash(b"commute-photo"));
    let rid = RegionId::parse("r_face_1").unwrap();
    let rid2 = RegionId::parse("r_face_2").unwrap();
    let p_alice = PersonId::parse("p_alice").unwrap();
    let p_bob = PersonId::parse("p_bob").unwrap();
    let cid = ClusterId::parse("c_group").unwrap();

    let upsert_asset = CatalogEvent::new(
        clock_a.tick(50_000),
        CatalogOp::UpsertAsset {
            asset_id,
            byte_len: None,
            format: Some("png".into()),
            pair_key: None,
        },
    )
    .unwrap();
    let auto_ev = CatalogEvent::new(
        clock_a.tick(50_001),
        CatalogOp::UpsertFaceRegion {
            asset_id,
            region: FaceRegion {
                id: rid.clone(),
                rect: RegionRect {
                    x: 0.15,
                    y: 0.25,
                    w: 0.30,
                    h: 0.35,
                },
                kind: RegionKind::Face,
                subject: RegionSubject::Cluster(cid.clone()),
                display_name: None,
                provenance: TagProvenance::Auto {
                    model: "yunet".into(),
                    model_version: "v1".into(),
                    confidence: 0.91,
                },
                detector_landmarks: Some([0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9, 1.0]),
            },
        },
    )
    .unwrap();
    let assign_ev = CatalogEvent::new(
        clock_b.tick(50_002),
        CatalogOp::AssignRegionPerson {
            asset_id,
            region_id: rid.clone(),
            person_id: p_alice.clone(),
        },
    )
    .unwrap();
    let auto2_ev = CatalogEvent::new(
        clock_a.tick(50_003),
        CatalogOp::UpsertFaceRegion {
            asset_id,
            region: FaceRegion {
                id: rid2.clone(),
                rect: RegionRect {
                    x: 0.55,
                    y: 0.20,
                    w: 0.20,
                    h: 0.25,
                },
                kind: RegionKind::Face,
                subject: RegionSubject::Cluster(cid.clone()),
                display_name: None,
                provenance: TagProvenance::Auto {
                    model: "yunet".into(),
                    model_version: "v1".into(),
                    confidence: 0.88,
                },
                detector_landmarks: None,
            },
        },
    )
    .unwrap();
    let reject_not_face_ev = CatalogEvent::new(
        clock_b.tick(50_004),
        CatalogOp::RejectRegion {
            asset_id,
            region_id: rid2.clone(),
            reason: RejectReason::NotAFace,
        },
    )
    .unwrap();

    // Forward order: [upsert_asset, auto_ev, assign_ev, auto2_ev, reject_not_face_ev]
    let mut fwd = CatalogState::new("commute").unwrap();
    fwd.apply_events(&[
        upsert_asset.clone(),
        auto_ev.clone(),
        assign_ev.clone(),
        auto2_ev.clone(),
        reject_not_face_ev.clone(),
    ])
    .unwrap();

    // Reversed order for region ops: human events arrive BEFORE auto_reg events!
    let mut rev = CatalogState::new("commute").unwrap();
    rev.apply_events(&[
        upsert_asset.clone(),
        assign_ev,
        reject_not_face_ev,
        auto_ev,
        auto2_ev,
    ])
    .unwrap();

    let fwd_a = fwd.get_asset(asset_id).unwrap();
    let rev_a = rev.get_asset(asset_id).unwrap();
    assert_eq!(fwd_a.metadata.face_regions, rev_a.metadata.face_regions);
    assert_eq!(fwd_a.metadata.face_regions.len(), 1);
    assert!((fwd_a.metadata.face_regions[0].rect.x - 0.15).abs() < 1e-6);
    assert!(fwd_a.metadata.face_regions[0].detector_landmarks.is_some());

    // WrongPerson rejection survives NameCluster AND MergePersons regardless of order.
    let mut s_wp = CatalogState::new("wp-test").unwrap();
    let r_wp = RegionId::parse("r_wp").unwrap();
    let c_wp = ClusterId::parse("c_wp").unwrap();
    let evs_wp = vec![
        upsert_asset.clone(),
        CatalogEvent::new(
            clock_a.tick(51_000),
            CatalogOp::UpsertFaceRegion {
                asset_id,
                region: FaceRegion {
                    id: r_wp.clone(),
                    rect: RegionRect {
                        x: 0.2,
                        y: 0.2,
                        w: 0.2,
                        h: 0.2,
                    },
                    kind: RegionKind::Face,
                    subject: RegionSubject::Cluster(c_wp.clone()),
                    display_name: None,
                    provenance: TagProvenance::Auto {
                        model: "yunet".into(),
                        model_version: "v1".into(),
                        confidence: 0.9,
                    },
                    detector_landmarks: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock_a.tick(51_001),
            CatalogOp::UpsertPerson {
                person_id: p_alice.clone(),
                display_name: Some("Alice".into()),
                cover_region: None,
                hidden: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock_a.tick(51_002),
            CatalogOp::UpsertPerson {
                person_id: p_bob.clone(),
                display_name: Some("Bob".into()),
                cover_region: None,
                hidden: None,
            },
        )
        .unwrap(),
        // Human rejects p_alice as WrongPerson on r_wp.
        CatalogEvent::new(
            clock_a.tick(51_003),
            CatalogOp::RejectRegion {
                asset_id,
                region_id: r_wp.clone(),
                reason: RejectReason::WrongPerson(p_alice.as_str().to_owned()),
            },
        )
        .unwrap(),
        // Merge p_alice -> p_bob AND NameCluster c_wp -> p_bob (without region_refs override on r_wp).
        CatalogEvent::new(
            clock_a.tick(51_004),
            CatalogOp::MergePersons {
                source_id: p_alice.clone(),
                target_id: p_bob.clone(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock_a.tick(51_005),
            CatalogOp::NameCluster {
                cluster_id: c_wp,
                person_id: p_bob.clone(),
                display_name: "Bob".into(),
                region_refs: Vec::new(),
            },
        )
        .unwrap(),
    ];
    s_wp.apply_events(&evs_wp).unwrap();
    let wp_asset = s_wp.get_asset(asset_id).unwrap();
    assert_eq!(wp_asset.metadata.face_regions.len(), 1);
    assert_eq!(
        wp_asset.metadata.face_regions[0].subject,
        RegionSubject::Unassigned
    );

    // RetractPublish + RecordPublish order-independence (preserving fingerprint & remote_item_id).
    let rec = PublishRecord {
        target_id: "file:///pub".to_owned(),
        scope_id: Some("album".to_owned()),
        asset_id,
        variant_id: VariantId::master(),
        publish_fingerprint: [7u8; 32],
        source_tier: PublishSourceTier::FullOriginal,
        remote_item_id: Some("img.jpg".to_owned()),
        remote_url: Some("file:///pub/img.jpg".to_owned()),
        published_at_ms: 52_000,
        status: PublishStatus::Published,
    };
    let pub_ev = CatalogEvent::new(
        clock_a.tick(52_000),
        CatalogOp::RecordPublish { record: rec },
    )
    .unwrap();
    let ret_ev = CatalogEvent::new(
        clock_a.tick(52_001),
        CatalogOp::RetractPublish {
            target_id: "file:///pub".to_owned(),
            scope_id: Some("album".to_owned()),
            asset_id,
            variant_id: VariantId::master(),
            retracted_at_ms: 52_001,
        },
    )
    .unwrap();

    let mut s_pub_fwd = CatalogState::new("pub-order").unwrap();
    s_pub_fwd
        .apply_events(&[upsert_asset.clone(), pub_ev.clone(), ret_ev.clone()])
        .unwrap();
    let mut s_pub_rev = CatalogState::new("pub-order").unwrap();
    s_pub_rev
        .apply_events(&[upsert_asset, ret_ev, pub_ev])
        .unwrap();
    assert_eq!(
        s_pub_fwd.get_publish_record("file:///pub", Some("album"), asset_id, &VariantId::master()),
        s_pub_rev.get_publish_record("file:///pub", Some("album"), asset_id, &VariantId::master()),
    );
    let rec_res = s_pub_rev
        .get_publish_record("file:///pub", Some("album"), asset_id, &VariantId::master())
        .unwrap();
    assert_eq!(rec_res.status, PublishStatus::Retracted);
    assert_eq!(rec_res.publish_fingerprint, [7u8; 32]);
    assert_eq!(rec_res.remote_item_id.as_deref(), Some("img.jpg"));

    // Non-parseType="Resource" <rdf:li><rdf:Description>...</rdf:Description></rdf:li> XMP parsing.
    let lr_xml = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about=""
    xmlns:mwg-rs="http://www.metadataworkinggroup.com/schemas/regions/"
    xmlns:stArea="http://ns.adobe.com/xmp/sType/Area#"
    xmlns:stDim="http://ns.adobe.com/xap/1.0/sType/Dimensions#">
   <mwg-rs:Regions>
    <rdf:Description>
     <mwg-rs:RegionList>
      <rdf:Bag>
       <rdf:li>
        <rdf:Description mwg-rs:Name="Clara" mwg-rs:Type="Face">
         <mwg-rs:Area stArea:x="0.5" stArea:y="0.5" stArea:w="0.2" stArea:h="0.2" stArea:unit="normalized"/>
        </rdf:Description>
       </rdf:li>
      </rdf:Bag>
     </mwg-rs:RegionList>
    </rdf:Description>
   </mwg-rs:Regions>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>"#;
    let sidecar = XmpSidecar::parse(lr_xml).unwrap();
    assert_eq!(sidecar.metadata.face_regions.len(), 1);
    assert_eq!(
        sidecar.metadata.face_regions[0].display_name.as_deref(),
        Some("Clara")
    );
}

#[test]
fn sqlite_person_rename_merge_and_non_ext_ops_preserve_person_search() {
    use mudroom_catalog::Rating;

    let actor = ActorId::parse("people-sqlite-tester").unwrap();
    let mut clock = HlcClock::new(actor.clone(), 40_000);
    let store = SqliteCatalogStore::open_in_memory().unwrap();

    let a1 = AssetId(blake3::hash(b"sqlite-person-a1"));
    let a2 = AssetId(blake3::hash(b"sqlite-person-a2"));
    let a3 = AssetId(blake3::hash(b"sqlite-person-a3"));
    let p_alice = PersonId::parse("alice").unwrap();
    let p_bob = PersonId::parse("bob").unwrap();
    let r1 = RegionId::parse("reg-1").unwrap();
    let r2 = RegionId::parse("reg-2").unwrap();
    let r3 = RegionId::parse("reg-3").unwrap();
    let rect = RegionRect {
        x: 0.2,
        y: 0.2,
        w: 0.3,
        h: 0.3,
    };

    let ev = |op: CatalogOp, c: &mut HlcClock| CatalogEvent::new(c.tick(40_000), op).unwrap();

    // Seed 3 assets, people Alice & Bob, and assign r1 -> Bob, r3 -> Alice.
    store
        .append_events(&[
            ev(
                CatalogOp::UpsertAsset {
                    asset_id: a1,
                    byte_len: None,
                    format: None,
                    pair_key: None,
                },
                &mut clock,
            ),
            ev(
                CatalogOp::UpsertAsset {
                    asset_id: a2,
                    byte_len: None,
                    format: None,
                    pair_key: None,
                },
                &mut clock,
            ),
            ev(
                CatalogOp::UpsertAsset {
                    asset_id: a3,
                    byte_len: None,
                    format: None,
                    pair_key: None,
                },
                &mut clock,
            ),
            ev(
                CatalogOp::UpsertPerson {
                    person_id: p_alice.clone(),
                    display_name: Some("Alice".into()),
                    cover_region: None,
                    hidden: None,
                },
                &mut clock,
            ),
            ev(
                CatalogOp::UpsertPerson {
                    person_id: p_bob.clone(),
                    display_name: Some("Bob".into()),
                    cover_region: None,
                    hidden: None,
                },
                &mut clock,
            ),
            ev(
                CatalogOp::UpsertFaceRegion {
                    asset_id: a1,
                    region: FaceRegion {
                        id: r1.clone(),
                        rect,
                        kind: RegionKind::Face,
                        subject: RegionSubject::Named(p_bob.clone()),
                        display_name: Some("Bob".into()),
                        provenance: TagProvenance::Human {
                            actor_id: actor.clone(),
                        },
                        detector_landmarks: None,
                    },
                },
                &mut clock,
            ),
            ev(
                CatalogOp::UpsertFaceRegion {
                    asset_id: a2,
                    region: FaceRegion {
                        id: r2.clone(),
                        rect,
                        kind: RegionKind::Face,
                        subject: RegionSubject::Unassigned,
                        display_name: None,
                        provenance: TagProvenance::Human {
                            actor_id: actor.clone(),
                        },
                        detector_landmarks: None,
                    },
                },
                &mut clock,
            ),
            ev(
                CatalogOp::UpsertFaceRegion {
                    asset_id: a3,
                    region: FaceRegion {
                        id: r3.clone(),
                        rect,
                        kind: RegionKind::Face,
                        subject: RegionSubject::Named(p_alice.clone()),
                        display_name: Some("Alice".into()),
                        provenance: TagProvenance::Human {
                            actor_id: actor.clone(),
                        },
                        detector_landmarks: None,
                    },
                },
                &mut clock,
            ),
        ])
        .unwrap();

    let query_person = |st: &SqliteCatalogStore, name: &str| -> Vec<String> {
        let pred = SmartPredicate::parse_dsl(&format!("person:\"{name}\"")).unwrap();
        let mut hits: Vec<String> = st
            .search_with_predicate(&mudroom_catalog::CatalogPredicateQuery {
                predicate: pred,
                sort: SearchSort::Id,
                desc: false,
                limit: 50,
                offset: 0,
            })
            .unwrap()
            .into_iter()
            .map(|h| h.asset_id.to_hex())
            .collect();
        hits.sort();
        hits
    };
    let mut exp_a1 = vec![a1.to_hex()];
    exp_a1.sort();
    let mut exp_2 = vec![a1.to_hex(), a2.to_hex()];
    exp_2.sort();
    let mut exp_3 = vec![a1.to_hex(), a2.to_hex(), a3.to_hex()];
    exp_3.sort();

    // 1. Rename Bob -> Bob Renamed, then verify person:"Bob Renamed" matches a1.
    store
        .append_events(&[ev(
            CatalogOp::UpsertPerson {
                person_id: p_bob.clone(),
                display_name: Some("Bob Renamed".into()),
                cover_region: None,
                hidden: None,
            },
            &mut clock,
        )])
        .unwrap();
    assert_eq!(query_person(&store, "Bob Renamed"), exp_a1);
    assert!(query_person(&store, "Bob").is_empty());

    // 2. Non-ext op (SetRating) on a1 MUST NOT wipe enriched person:"Bob Renamed".
    store
        .append_events(&[ev(
            CatalogOp::SetRating {
                asset_id: a1,
                rating: Rating::new(5).unwrap(),
            },
            &mut clock,
        )])
        .unwrap();
    assert_eq!(query_person(&store, "Bob Renamed"), exp_a1);

    // 3. AssignRegionPerson on a2 to renamed person p_bob (without inline display_name) MUST match "Bob Renamed".
    store
        .append_events(&[ev(
            CatalogOp::AssignRegionPerson {
                asset_id: a2,
                region_id: r2,
                person_id: p_bob.clone(),
            },
            &mut clock,
        )])
        .unwrap();
    assert_eq!(query_person(&store, "Bob Renamed"), exp_2);

    // 4. MergePersons(alice -> bob) then rename bob -> "Robert" MUST re-project a3 (holding alice) too!
    store
        .append_events(&[ev(
            CatalogOp::MergePersons {
                source_id: p_alice,
                target_id: p_bob.clone(),
            },
            &mut clock,
        )])
        .unwrap();
    store
        .append_events(&[ev(
            CatalogOp::UpsertPerson {
                person_id: p_bob,
                display_name: Some("Robert".into()),
                cover_region: None,
                hidden: None,
            },
            &mut clock,
        )])
        .unwrap();
    assert_eq!(query_person(&store, "Robert"), exp_3);
    assert!(query_person(&store, "Bob Renamed").is_empty());
}
