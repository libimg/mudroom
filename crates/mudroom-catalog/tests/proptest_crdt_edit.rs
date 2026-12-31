use std::collections::BTreeMap;

use mudroom_catalog::{
    ActorId, BatchExecOptions, CatalogEvent, CatalogOp, CatalogState, ClusterId, CollectionId,
    CollectionRole, ColorLabel, ConflictPolicy, ConflictResolutionChoice, CropRect, EditDelta,
    EditPatch, EditSelector, FaceRegion, Flag, HlcClock, LibraryInitOptions, LibrarySplitOptions,
    LibraryStore, LocationDef, LocationTrust, LocationWanted, PersonId, PublishRecord,
    PublishSourceTier, PublishStatus, Rating, RegionId, RegionKind, RegionRect, RegionSplit,
    RegionSubject, RejectReason, ReplicaKey, ReplicaPresence, ReplicaState, ScalarOp, SplitMode,
    TagKey, TagPath, TagProvenance, TagValue, TypedTagProvenanceAction, Variant, VariantId,
    VariantRef, commit_edit_plan, mudroom_delta_to_libimg, plan_edit_patch, resolve_edit_patch,
    undo_batch,
};
use mudroom_core::{AssetId, LocationId, LocationKind, LocationUsageRole, RelPath};
use proptest::prelude::*;
use tempfile::TempDir;

fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|&n| (1..=1000).contains(&n))
        .unwrap_or(48)
}

#[derive(Debug, Clone)]
enum GenOpKind {
    Rating(i8),
    Flag(u8),
    Color(u8),
    AddTag(u8),
    RemoveTag(u8),
    TypedTag(u8, bool),
    CollectionItem(u8, bool),
    UpsertVariant(u8, f64),
    AssignRegion(u8, u8),
    RejectWrongPerson(u8, u8),
    NameCluster(u8, u8),
    MergePersons(u8, u8),
    SplitRegion(u8, u8, u8),
    RecordPublish(u8, u8),
    RetractPublish(u8),
}

fn op_kind_strategy() -> impl Strategy<Value = GenOpKind> {
    prop_oneof![
        (-1i8..=5).prop_map(GenOpKind::Rating),
        (0u8..=2).prop_map(GenOpKind::Flag),
        (0u8..=5).prop_map(GenOpKind::Color),
        (0u8..=3).prop_map(GenOpKind::AddTag),
        (0u8..=3).prop_map(GenOpKind::RemoveTag),
        (0u8..=3, any::<bool>()).prop_map(|(k, confirm)| GenOpKind::TypedTag(k, confirm)),
        (0u8..=2, any::<bool>()).prop_map(|(c, add)| GenOpKind::CollectionItem(c, add)),
        (0u8..=2, -3.0f64..=3.0).prop_map(|(v, ev)| GenOpKind::UpsertVariant(v, ev)),
        (0u8..=1, 0u8..=2).prop_map(|(r, p)| GenOpKind::AssignRegion(r, p)),
        (0u8..=1, 0u8..=2).prop_map(|(r, p)| GenOpKind::RejectWrongPerson(r, p)),
        (0u8..=1, 0u8..=2).prop_map(|(c, p)| GenOpKind::NameCluster(c, p)),
        (0u8..=2, 0u8..=2).prop_map(|(a, b)| GenOpKind::MergePersons(a, b)),
        (0u8..=1, 0u8..=2, 0u8..=2).prop_map(|(r, old, newp)| GenOpKind::SplitRegion(r, old, newp)),
        (0u8..=1, 0u8..=2).prop_map(|(t, st)| GenOpKind::RecordPublish(t, st)),
        (0u8..=1).prop_map(GenOpKind::RetractPublish),
    ]
}

fn build_events(actor_name: &str, base_ms: i64, kinds: &[GenOpKind]) -> Vec<CatalogEvent> {
    let actor = ActorId::parse(actor_name).unwrap();
    let mut clk = HlcClock::new(actor, base_ms);
    let aid_a = AssetId::from_bytes([11u8; 32]);
    let aid_b = AssetId::from_bytes([22u8; 32]);
    let rid_0 = RegionId::parse("reg-0").unwrap();
    let rid_1 = RegionId::parse("reg-1").unwrap();

    let mut out = vec![
        CatalogEvent::new(
            clk.tick(base_ms),
            CatalogOp::UpsertAsset {
                asset_id: aid_a,
                byte_len: Some(1024),
                format: Some("DNG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clk.tick(base_ms + 1),
            CatalogOp::UpsertAsset {
                asset_id: aid_b,
                byte_len: Some(2048),
                format: Some("CR3".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clk.tick(base_ms + 2),
            CatalogOp::UpsertCollection {
                id: CollectionId::parse("col-0").unwrap(),
                name: "Col 0".to_owned(),
                parent_id: None,
                role: CollectionRole::Album,
                sort_order: 0,
                smart_query: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clk.tick(base_ms + 3),
            CatalogOp::UpsertFaceRegion {
                asset_id: aid_a,
                region: FaceRegion {
                    id: rid_0.clone(),
                    rect: RegionRect {
                        x: 0.2,
                        y: 0.2,
                        w: 0.2,
                        h: 0.2,
                    },
                    kind: RegionKind::Face,
                    subject: RegionSubject::Cluster(ClusterId::parse("cl-0").unwrap()),
                    display_name: None,
                    provenance: TagProvenance::Auto {
                        model: "test-det".to_owned(),
                        model_version: "1.0".to_owned(),
                        confidence: 0.9,
                    },
                    detector_landmarks: None,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clk.tick(base_ms + 4),
            CatalogOp::UpsertFaceRegion {
                asset_id: aid_a,
                region: FaceRegion {
                    id: rid_1.clone(),
                    rect: RegionRect {
                        x: 0.5,
                        y: 0.2,
                        w: 0.2,
                        h: 0.2,
                    },
                    kind: RegionKind::Face,
                    subject: RegionSubject::Cluster(ClusterId::parse("cl-1").unwrap()),
                    display_name: None,
                    provenance: TagProvenance::Auto {
                        model: "test-det".to_owned(),
                        model_version: "1.0".to_owned(),
                        confidence: 0.85,
                    },
                    detector_landmarks: None,
                },
            },
        )
        .unwrap(),
    ];

    for (idx, kind) in kinds.iter().enumerate() {
        let t = base_ms + 10 + (idx as i64) * 5;
        let asset_id = if idx % 2 == 0 { aid_a } else { aid_b };
        let op = match kind {
            GenOpKind::Rating(r) => CatalogOp::SetRating {
                asset_id,
                rating: Rating::new(*r).unwrap(),
            },
            GenOpKind::Flag(f) => CatalogOp::SetFlag {
                asset_id,
                flag: match f {
                    0 => Flag::None,
                    1 => Flag::Pick,
                    _ => Flag::Reject,
                },
            },
            GenOpKind::Color(c) => CatalogOp::SetColorLabel {
                asset_id,
                label: match c {
                    0 => None,
                    1 => Some(ColorLabel::parse("Red").unwrap()),
                    2 => Some(ColorLabel::parse("Yellow").unwrap()),
                    3 => Some(ColorLabel::parse("Green").unwrap()),
                    4 => Some(ColorLabel::parse("Blue").unwrap()),
                    _ => Some(ColorLabel::parse("Purple").unwrap()),
                },
            },
            GenOpKind::AddTag(k) => CatalogOp::AddTag {
                asset_id,
                tag: TagPath::parse(&format!("Trip|Tag{k}")).unwrap(),
            },
            GenOpKind::RemoveTag(k) => CatalogOp::RemoveTag {
                asset_id,
                tag: TagPath::parse(&format!("Trip|Tag{k}")).unwrap(),
            },
            GenOpKind::TypedTag(k, confirm) => {
                let key = TagKey::parse_user(&format!("custom.k{k}")).unwrap();
                let actor_id = ActorId::parse(actor_name).unwrap();
                let value = TagValue::Keyword {
                    value: format!("v{k}"),
                };
                if *confirm {
                    CatalogOp::EditTypedTagProvenance {
                        asset_id,
                        key,
                        action: TypedTagProvenanceAction::Confirm { actor_id, value },
                    }
                } else {
                    CatalogOp::SetTypedTag {
                        asset_id,
                        key,
                        value: Some(value),
                        provenance: TagProvenance::Human { actor_id },
                    }
                }
            }
            GenOpKind::CollectionItem(c, add) => {
                let collection_id = CollectionId::parse(&format!("col-{}", c % 2)).unwrap();
                let item = VariantRef::master(asset_id);
                if *add {
                    CatalogOp::AddCollectionItem {
                        collection_id,
                        item,
                        order_key: (idx as f64) + 1.0,
                    }
                } else {
                    CatalogOp::RemoveCollectionItem {
                        collection_id,
                        item,
                    }
                }
            }
            GenOpKind::UpsertVariant(v, ev) => {
                let vid = if *v == 0 {
                    VariantId::master()
                } else {
                    VariantId::parse(&format!("vc-{v}")).unwrap()
                };
                CatalogOp::UpsertVariant {
                    asset_id,
                    variant: Variant {
                        id: vid.clone(),
                        name: Some(vid.as_str().to_owned()),
                        is_master: vid == VariantId::master(),
                        look_profile_id: None,
                        edit_delta: EditDelta {
                            ev_delta: Some((ev * 100.0).round() / 100.0),
                            ..Default::default()
                        },
                        foreign_passthrough: BTreeMap::new(),
                    },
                    base_revs: Vec::new(),
                }
            }
            GenOpKind::AssignRegion(r, p) => CatalogOp::AssignRegionPerson {
                asset_id: aid_a,
                region_id: if *r == 0 {
                    rid_0.clone()
                } else {
                    rid_1.clone()
                },
                person_id: PersonId::parse(&format!("person-{p}")).unwrap(),
            },
            GenOpKind::RejectWrongPerson(r, p) => CatalogOp::RejectRegion {
                asset_id: aid_a,
                region_id: if *r == 0 {
                    rid_0.clone()
                } else {
                    rid_1.clone()
                },
                reason: RejectReason::WrongPerson(format!("person-{p}")),
            },
            GenOpKind::NameCluster(c, p) => CatalogOp::NameCluster {
                cluster_id: ClusterId::parse(&format!("cl-{c}")).unwrap(),
                person_id: PersonId::parse(&format!("person-{p}")).unwrap(),
                display_name: format!("Person {p}"),
                region_refs: vec![(
                    aid_a,
                    if *c == 0 {
                        rid_0.clone()
                    } else {
                        rid_1.clone()
                    },
                )],
            },
            GenOpKind::MergePersons(a, b) => {
                let src = PersonId::parse(&format!("person-{a}")).unwrap();
                let dst = PersonId::parse(&format!("person-{}", (b % 3))).unwrap();
                if src == dst {
                    CatalogOp::UpsertPerson {
                        person_id: dst,
                        display_name: Some("Canon".to_owned()),
                        cover_region: None,
                        hidden: None,
                    }
                } else {
                    CatalogOp::MergePersons {
                        source_id: src,
                        target_id: dst,
                    }
                }
            }
            GenOpKind::SplitRegion(r, old, newp) => CatalogOp::SplitFacesToPerson {
                splits: vec![RegionSplit {
                    asset_id: aid_a,
                    region_id: if *r == 0 {
                        rid_0.clone()
                    } else {
                        rid_1.clone()
                    },
                    from_person_id: Some(PersonId::parse(&format!("person-{old}")).unwrap()),
                }],
                new_person_id: PersonId::parse(&format!("person-split-{newp}")).unwrap(),
                display_name: format!("Split {newp}"),
            },
            GenOpKind::RecordPublish(t, st) => CatalogOp::RecordPublish {
                record: PublishRecord {
                    target_id: format!("target-{t}"),
                    scope_id: Some("scope-a".to_owned()),
                    asset_id,
                    variant_id: VariantId::master(),
                    publish_fingerprint: [t.wrapping_add(1); 32],
                    source_tier: PublishSourceTier::FullOriginal,
                    remote_item_id: Some(format!("item-{idx}")),
                    remote_url: None,
                    published_at_ms: *t as i64,
                    status: match st {
                        0 => PublishStatus::Published,
                        1 => PublishStatus::Retracted,
                        _ => PublishStatus::Failed,
                    },
                },
            },
            GenOpKind::RetractPublish(t) => CatalogOp::RetractPublish {
                target_id: format!("target-{t}"),
                scope_id: Some("scope-a".to_owned()),
                asset_id,
                variant_id: VariantId::master(),
                retracted_at_ms: *t as i64,
            },
        };
        out.push(CatalogEvent::new(clk.tick(t), op).unwrap());
    }
    out
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: cases(),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn prop_crdt_state_merge_commutative_associative_and_idempotent(
        ops_a in prop::collection::vec(op_kind_strategy(), 1..=12),
        ops_b in prop::collection::vec(op_kind_strategy(), 1..=12),
        ops_c in prop::collection::vec(op_kind_strategy(), 1..=10),
    ) {
        let evs_a = build_events("actor-a", 1_700_000_000_000, &ops_a);
        let evs_b = build_events("actor-b", 1_700_000_001_000, &ops_b);
        let evs_c = build_events("actor-c", 1_700_000_002_000, &ops_c);

        let mut sa = CatalogState::new("cat").unwrap();
        sa.apply_events(&evs_a).unwrap();
        let mut sb = CatalogState::new("cat").unwrap();
        sb.apply_events(&evs_b).unwrap();
        let mut sc = CatalogState::new("cat").unwrap();
        sc.apply_events(&evs_c).unwrap();

        // Idempotency (state merge and duplicate event replay).
        prop_assert_eq!(sa.merged(&sa), sa.clone());
        let mut sa_dup = sa.clone();
        sa_dup.apply_events(&evs_a).unwrap();
        prop_assert_eq!(sa_dup, sa.clone());

        // Commutativity.
        prop_assert_eq!(sa.merged(&sb), sb.merged(&sa));

        // Associativity.
        let left = sa.merged(&sb).merged(&sc);
        let right = sa.merged(&sb.merged(&sc));
        prop_assert_eq!(left, right);
    }

    #[test]
    fn prop_crdt_wrong_person_lock_and_reverse_arrival_invariance(
        base_ms in 1_700_000_000_000i64..1_700_100_000_000i64,
        person_idx in 0u8..=2,
    ) {
        let aid = AssetId::from_bytes([33u8; 32]);
        let rid = RegionId::parse("reg-lock").unwrap();
        let pid = PersonId::parse(&format!("person-{person_idx}")).unwrap();
        let cid = ClusterId::parse("cl-lock").unwrap();

        let mut clk1 = HlcClock::new(ActorId::parse("actor-1").unwrap(), base_ms);
        let mut clk2 = HlcClock::new(ActorId::parse("actor-2").unwrap(), base_ms);

        let ev_asset = CatalogEvent::new(
            clk1.tick(base_ms),
            CatalogOp::UpsertAsset {
                asset_id: aid,
                byte_len: Some(500),
                format: Some("JPG".to_owned()),
                pair_key: None,
            },
        ).unwrap();
        let ev_region = CatalogEvent::new(
            clk1.tick(base_ms + 5),
            CatalogOp::UpsertFaceRegion {
                asset_id: aid,
                region: FaceRegion {
                    id: rid.clone(),
                    rect: RegionRect { x: 0.1, y: 0.1, w: 0.3, h: 0.3 },
                    kind: RegionKind::Face,
                    subject: RegionSubject::Cluster(cid.clone()),
                    display_name: None,
                    provenance: TagProvenance::Auto { model: "m".to_owned(), model_version: "1.0".to_owned(), confidence: 0.8 },
                    detector_landmarks: None,
                },
            },
        ).unwrap();
        let ev_reject = CatalogEvent::new(
            clk1.tick(base_ms + 20),
            CatalogOp::RejectRegion {
                asset_id: aid,
                region_id: rid.clone(),
                reason: RejectReason::WrongPerson(pid.as_str().to_owned()),
            },
        ).unwrap();
        let ev_stale_cluster = CatalogEvent::new(
            clk2.tick(base_ms + 10),
            CatalogOp::NameCluster {
                cluster_id: cid,
                person_id: pid.clone(),
                display_name: "Name".to_owned(),
                region_refs: vec![(aid, rid.clone())],
            },
        ).unwrap();

        let mut fwd = CatalogState::new("cat").unwrap();
        fwd.apply_events(&[ev_asset.clone(), ev_region.clone(), ev_reject.clone(), ev_stale_cluster.clone()]).unwrap();
        let mut rev = CatalogState::new("cat").unwrap();
        rev.apply_events(&[ev_stale_cluster, ev_reject, ev_region, ev_asset]).unwrap();
        prop_assert_eq!(fwd.clone(), rev);

        // WrongPerson lock blocks stale NameCluster from assigning `pid`.
        let asset = fwd.get_asset(aid).unwrap();
        let reg = asset.metadata.face_regions.iter().find(|r| r.id == rid).unwrap();
        prop_assert_ne!(&reg.subject, &RegionSubject::Named(pid));
    }

    #[test]
    fn prop_crdt_edit_delta_clamping_virtual_copy_isolation_and_undo_batch(
        ev_val in -4.5f64..=4.5,
        contrast_val in -100.0f64..=100.0,
        sat_val in -100.0f64..=100.0,
        vc_ev in -2.5f64..=2.5,
        rot_deg in -45.0f64..=45.0,
    ) {
        let delta = EditDelta {
            ev_delta: Some((ev_val * 100.0).round() / 100.0),
            wb_temp_k: Some(5800.0),
            wb_tint: Some(10.0),
            contrast: Some((contrast_val * 100.0).round() / 100.0),
            highlights: Some(-20.0),
            shadows: Some(25.0),
            whites: Some(5.0),
            blacks: Some(-5.0),
            clarity: Some(10.0),
            vibrance: Some(15.0),
            saturation: Some((sat_val * 100.0).round() / 100.0),
            crop: Some(CropRect { top: 0.1, left: 0.1, bottom: 0.9, right: 0.9, angle_deg: 0.0 }),
            rotation_deg: Some((rot_deg * 100.0).round() / 100.0),
            tone_curve: Vec::new(),
            extra: BTreeMap::new(),
        };
        delta.validate().unwrap();
        let json = serde_json::to_string(&delta).unwrap();
        let round: EditDelta = serde_json::from_str(&json).unwrap();
        prop_assert_eq!(delta.clone(), round);

        let libimg_delta = mudroom_delta_to_libimg(&delta);
        prop_assert!((0.0..=2.0).contains(&libimg_delta.chroma_scale));

        let mut state = CatalogState::new("edit-cat").unwrap();
        let mut clk = HlcClock::new(ActorId::parse("editor").unwrap(), 1_700_000_000_000);
        let aid = AssetId::from_bytes([55u8; 32]);
        let vc_id = VariantId::parse("vc-alt").unwrap();
        state.apply_events(&[
            CatalogEvent::new(
                clk.tick(1_700_000_000_000),
                CatalogOp::UpsertAsset {
                    asset_id: aid,
                    byte_len: Some(100),
                    format: Some("DNG".to_owned()),
                    pair_key: None,
                },
            ).unwrap(),
            CatalogEvent::new(
                clk.tick(1_700_000_000_005),
                CatalogOp::UpsertVariant {
                    asset_id: aid,
                    variant: Variant {
                        id: vc_id.clone(),
                        name: Some("Alt".to_owned()),
                        is_master: false,
                        look_profile_id: None,
                        edit_delta: EditDelta {
                            ev_delta: Some((vc_ev * 100.0).round() / 100.0),
                            ..Default::default()
                        },
                        foreign_passthrough: BTreeMap::new(),
                    },
                    base_revs: Vec::new(),
                },
            ).unwrap(),
        ]).unwrap();

        let opts = BatchExecOptions::default();
        let patch = EditPatch {
            ev: Some(ScalarOp::Set(delta.ev_delta.unwrap())),
            contrast: Some(ScalarOp::Set(delta.contrast.unwrap())),
            ..Default::default()
        };
        let resolved = resolve_edit_patch(&EditDelta::default(), &patch, None, false).unwrap();
        prop_assert_eq!(resolved.after.ev_delta, delta.ev_delta);

        let plan = plan_edit_patch(
            &state,
            &EditSelector::Assets(vec![aid]),
            "master",
            None,
            &patch,
            "mud edit apply",
            &opts,
        ).unwrap();
        let (batch_evs, rep) = commit_edit_plan(&mut state, &mut clk, 1_700_000_000_100, &plan, None).unwrap();

        // Virtual copy remains completely isolated from master batch edit.
        let mid_asset = state.get_asset(aid).unwrap();
        prop_assert_eq!(
            mid_asset.variants.get(&vc_id).unwrap().edit_delta.ev_delta,
            Some((vc_ev * 100.0).round() / 100.0)
        );
        prop_assert_eq!(
            mid_asset.variants.get(&VariantId::master()).unwrap().edit_delta.ev_delta,
            delta.ev_delta
        );

        let (_undo_evs, undo_rep) = undo_batch(
            &mut state,
            &batch_evs,
            &mut clk,
            1_700_000_000_200,
            &rep.batch_id,
            ConflictPolicy::Force,
        ).unwrap();
        prop_assert_eq!(undo_rep.removed_variants, 1);
        let after_asset = state.get_asset(aid).unwrap();
        prop_assert!(!after_asset.variants.contains_key(&VariantId::master()));
        prop_assert_eq!(
            after_asset.variants.get(&vc_id).unwrap().edit_delta.ev_delta,
            Some((vc_ev * 100.0).round() / 100.0)
        );
    }

    #[test]
    fn prop_crdt_checkout_slice_split_mutate_merge_invariance(
        slice_ev in -2.0f64..=2.0,
        parent_rating in 1i8..=5,
    ) {
        let tmp = TempDir::new().unwrap();
        let parent_path = tmp.path().join("parent.mudroom");
        let slice_path = tmp.path().join("slice.mudroom");

        let parent = LibraryStore::init(
            &parent_path,
            LibraryInitOptions {
                catalog_id: Some("cat".to_owned()),
                actor_id: Some(ActorId::parse("studio").unwrap()),
                library_id: None,
                force: false,
            },
        ).unwrap();

        let aid_a = AssetId::from_bytes([71u8; 32]);
        let aid_b = AssetId::from_bytes([72u8; 32]);
        let mut pclk = HlcClock::new(ActorId::parse("studio").unwrap(), 1_700_000_000_000);
        parent.append_events(&[
            CatalogEvent::new(
                pclk.tick(1_700_000_000_000),
                CatalogOp::UpsertAsset {
                    asset_id: aid_a,
                    byte_len: Some(100),
                    format: Some("CR3".to_owned()),
                    pair_key: None,
                },
            ).unwrap(),
            CatalogEvent::new(
                pclk.tick(1_700_000_000_005),
                CatalogOp::SetRating { asset_id: aid_a, rating: Rating::new(5).unwrap() },
            ).unwrap(),
            CatalogEvent::new(
                pclk.tick(1_700_000_000_010),
                CatalogOp::UpsertAsset {
                    asset_id: aid_b,
                    byte_len: Some(200),
                    format: Some("CR3".to_owned()),
                    pair_key: None,
                },
            ).unwrap(),
            CatalogEvent::new(
                pclk.tick(1_700_000_000_015),
                CatalogOp::SetRating { asset_id: aid_b, rating: Rating::new(2).unwrap() },
            ).unwrap(),
        ]).unwrap();

        let split_rep = parent.split_to(
            &slice_path,
            &LibrarySplitOptions {
                query: Some("rating:>=4".to_owned()),
                mode: SplitMode::CheckoutSlice,
                new_actor_id: Some(ActorId::parse("field").unwrap()),
                prune_source: false,
                force: false,
                dry_run: false,
            },
        ).unwrap();
        prop_assert_eq!(split_rep.matched_assets, 1);

        let slice = LibraryStore::open_existing(&slice_path).unwrap();
        let mut fclk = HlcClock::new(slice.actor_id().unwrap(), 1_800_000_000_000);
        let rounded_ev = (slice_ev * 100.0).round() / 100.0;
        slice.append_events(&[
            CatalogEvent::new(
                fclk.tick(1_800_000_000_010),
                CatalogOp::AddTag {
                    asset_id: aid_a,
                    tag: TagPath::parse("Field|Select").unwrap(),
                },
            ).unwrap(),
            CatalogEvent::new(
                fclk.tick(1_800_000_000_020),
                CatalogOp::UpsertVariant {
                    asset_id: aid_a,
                    variant: Variant {
                        id: VariantId::master(),
                        name: Some("Master".to_owned()),
                        is_master: true,
                        look_profile_id: None,
                        edit_delta: EditDelta { ev_delta: Some(rounded_ev), ..Default::default() },
                        foreign_passthrough: BTreeMap::new(),
                    },
                    base_revs: Vec::new(),
                },
            ).unwrap(),
        ]).unwrap();

        // Concurrent mutation on non-slice asset B in parent.
        parent.append_events(&[
            CatalogEvent::new(
                pclk.tick(1_800_000_000_030),
                CatalogOp::SetRating {
                    asset_id: aid_b,
                    rating: Rating::new(parent_rating).unwrap(),
                },
            ).unwrap(),
        ]).unwrap();

        parent.merge_from_path(&slice_path, &Default::default()).unwrap();
        let merged = parent.load_state().unwrap();
        let a = merged.get_asset(aid_a).unwrap();
        let b = merged.get_asset(aid_b).unwrap();
        prop_assert!(a.metadata.tags.contains(&TagPath::parse("Field|Select").unwrap()));
        prop_assert_eq!(a.variants.get(&VariantId::master()).unwrap().edit_delta.ev_delta, Some(rounded_ev));
        prop_assert_eq!(b.metadata.rating, Rating::new(parent_rating).unwrap());
    }

    #[test]
    fn prop_crdt_v2_edit_recipe_mvr_op_permutation_and_concurrent_branches(
        ev_a1 in -2.0f64..=2.0,
        ev_a2 in -2.0f64..=2.0,
        ev_b in -2.0f64..=2.0,
        identical_c in any::<bool>(),
        delete_a_concurrently in any::<bool>(),
        resolve_choice in 0u8..=2,
        perm in prop::collection::vec(0usize..64, 16..32),
    ) {
        let aid = AssetId(blake3::hash(b"crdt-v2-edit-mvr-prop"));
        let r_a1 = (ev_a1 * 100.0).round() / 100.0;
        let r_a2 = (ev_a2 * 100.0).round() / 100.0;
        let r_b = if identical_c { r_a2 } else { (ev_b * 100.0).round() / 100.0 + 0.05 };

        let actor_a = ActorId::parse("laptop-a").unwrap();
        let actor_b = ActorId::parse("desktop-b").unwrap();
        let mut clk_a = HlcClock::new(actor_a, 1_700_000_000_000);
        let mut clk_b = HlcClock::new(actor_b, 1_700_000_000_000);

        let e_asset = CatalogEvent::new(
            clk_a.tick(1_700_000_000_001),
            CatalogOp::UpsertAsset {
                asset_id: aid,
                byte_len: Some(2048),
                format: Some("DNG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap();

        // Base v1 written by A, synced to B.
        let t_v1 = clk_a.tick(1_700_000_000_010);
        let e_v1 = CatalogEvent::new(
            t_v1.clone(),
            CatalogOp::UpsertVariant {
                asset_id: aid,
                variant: Variant {
                    id: VariantId::master(),
                    name: Some("Master".to_owned()),
                    is_master: true,
                    look_profile_id: Some("neutral".to_owned()),
                    edit_delta: EditDelta {
                        ev_delta: Some(r_a1),
                        ..Default::default()
                    },
                    foreign_passthrough: BTreeMap::from([("crs".to_owned(), "v1".to_owned())]),
                },
                base_revs: Vec::new(),
            },
        )
        .unwrap();

        // Sequential edit by A (supersedes v1).
        let t_a2 = clk_a.tick(1_700_000_000_020);
        let e_a2 = CatalogEvent::new(
            t_a2.clone(),
            CatalogOp::UpsertVariant {
                asset_id: aid,
                variant: Variant {
                    id: VariantId::master(),
                    name: Some("Master".to_owned()),
                    is_master: true,
                    look_profile_id: Some("mono-a".to_owned()),
                    edit_delta: EditDelta {
                        ev_delta: Some(r_a2),
                        contrast: Some(12.0),
                        ..Default::default()
                    },
                    foreign_passthrough: BTreeMap::from([("crs".to_owned(), "a2".to_owned())]),
                },
                base_revs: vec![t_v1.clone()],
            },
        )
        .unwrap();

        // Concurrent branch by B (citing only v1 as parent).
        let t_b = clk_b.tick(1_700_000_000_025);
        let e_b = if delete_a_concurrently {
            CatalogEvent::new(
                t_b,
                CatalogOp::RemoveVariant {
                    asset_id: aid,
                    variant_id: VariantId::master(),
                    base_revs: vec![t_v1],
                },
            )
            .unwrap()
        } else {
            CatalogEvent::new(
                t_b,
                CatalogOp::UpsertVariant {
                    asset_id: aid,
                    variant: Variant {
                        id: VariantId::master(),
                        name: Some("Master".to_owned()),
                        is_master: true,
                        look_profile_id: Some(if identical_c { "mono-a" } else { "warm-b" }.to_owned()),
                        edit_delta: EditDelta {
                            ev_delta: Some(r_b),
                            contrast: Some(if identical_c { 12.0 } else { -5.0 }),
                            ..Default::default()
                        },
                        foreign_passthrough: BTreeMap::from([(
                            "crs".to_owned(),
                            if identical_c { "a2" } else { "b" }.to_owned(),
                        )]),
                    },
                    base_revs: vec![t_v1],
                },
            )
            .unwrap()
        };

        // Sequential-only check: v1 -> a2 produces 0 conflicts and full atomic recipe.
        let mut seq_state = CatalogState::new("v2-prop").unwrap();
        seq_state.apply_events(&[e_asset.clone(), e_v1.clone(), e_a2.clone()]).unwrap();
        prop_assert!(seq_state.variant_conflicts().is_empty());
        let seq_m = seq_state.get_asset(aid).unwrap().variants.get(&VariantId::master()).unwrap().clone();
        prop_assert_eq!(seq_m.edit_delta.ev_delta, Some(r_a2));
        prop_assert_eq!(seq_m.look_profile_id.as_deref(), Some("mono-a"));

        // Replay [e_asset, e_v1, e_a2, e_b] in canonical order vs random permutation.
        let all = [e_asset, e_v1, e_a2, e_b];
        let mut s_canon = CatalogState::new("v2-prop").unwrap();
        s_canon.apply_events(&all).unwrap();

        let mut indices: Vec<usize> = (0..all.len()).collect();
        for (i, &p) in perm.iter().enumerate() {
            let a = i % all.len();
            let b = p % all.len();
            indices.swap(a, b);
        }
        let mut s_perm = CatalogState::new("v2-prop").unwrap();
        for &idx in &indices {
            s_perm.apply_event(&all[idx]).unwrap();
        }

        let a_canon = s_canon.get_asset(aid).unwrap();
        let a_perm = s_perm.get_asset(aid).unwrap();
        prop_assert_eq!(&a_canon.variants, &a_perm.variants);
        prop_assert_eq!(&a_canon.variant_conflicts, &a_perm.variant_conflicts);

        if delete_a_concurrently {
            // Concurrent edit (a2) wins over delete citing only v1; zero conflicts.
            prop_assert!(a_canon.variants.contains_key(&VariantId::master()));
            prop_assert!(a_canon.variant_conflicts.is_empty());
        } else if identical_c {
            // Identical concurrent recipes collapse with zero conflicts.
            prop_assert!(a_canon.variant_conflicts.is_empty());
        } else {
            // Differing concurrent recipes yield 1 conflict with zero Frankenstein field mixing.
            prop_assert_eq!(a_canon.variant_conflicts.len(), 1);
            let master = a_canon.variants.get(&VariantId::master()).unwrap();
            prop_assert_eq!(master.look_profile_id.as_deref(), Some("warm-b"));
            prop_assert_eq!(master.foreign_passthrough.get("crs").map(String::as_str), Some("b"));
            prop_assert_eq!(master.edit_delta.ev_delta, Some(r_b));

            // Resolving via KeepA / KeepB / KeepBoth clears pending conflicts.
            let choice = match resolve_choice {
                0 => ConflictResolutionChoice::KeepA,
                1 => ConflictResolutionChoice::KeepB,
                _ => ConflictResolutionChoice::KeepBoth,
            };
            let res_evs = s_canon
                .resolve_variant_conflict_events(
                    &VariantRef::master(aid),
                    None,
                    choice,
                    Some("Field Alt".to_owned()),
                    &mut clk_a,
                    1_700_000_000_100,
                )
                .unwrap();
            s_canon.apply_events(&res_evs).unwrap();
            prop_assert!(s_canon.variant_conflicts().is_empty());
            if choice == ConflictResolutionChoice::KeepBoth {
                prop_assert_eq!(s_canon.get_asset(aid).unwrap().variants.len(), 2);
            } else {
                prop_assert_eq!(s_canon.get_asset(aid).unwrap().variants.len(), 1);
            }
        }
    }

    #[test]
    fn prop_crdt_v2_location_def_and_multi_path_replica_convergence(
        nas_dead in any::<bool>(),
        move_second_path in any::<bool>(),
        perm in prop::collection::vec(0usize..64, 16..32),
    ) {
        let aid = AssetId(blake3::hash(b"crdt-v2-location-ledger-prop"));
        let loc_nas = LocationId::parse("loc-nas-home").unwrap();
        let loc_s3 = LocationId::parse("loc-s3-cold").unwrap();
        let mut clk_a = HlcClock::new(ActorId::parse("laptop-a").unwrap(), 1_700_000_000_000);
        let mut clk_b = HlcClock::new(ActorId::parse("desktop-b").unwrap(), 1_700_000_000_000);

        let mut events = vec![
            CatalogEvent::new(
                clk_a.tick(1_700_000_000_001),
                CatalogOp::UpsertAsset {
                    asset_id: aid,
                    byte_len: Some(4096),
                    format: Some("CR3".to_owned()),
                    pair_key: None,
                },
            )
            .unwrap(),
            CatalogEvent::new(
                clk_a.tick(1_700_000_000_002),
                CatalogOp::UpsertLocationDef {
                    def: LocationDef {
                        location_id: loc_nas.clone(),
                        label: "Home NAS".to_owned(),
                        kind: LocationKind::Nas,
                        volume_identity: Some("vol-nas-1".to_owned()),
                        canonical_uri: Some("smb://nas.local/archive".to_owned()),
                        owner_actor: None,
                        role: LocationUsageRole::Archive,
                        trust: if nas_dead {
                            LocationTrust::Dead
                        } else {
                            LocationTrust::Trusted
                        },
                        wanted: LocationWanted::Full,
                        min_copies: 1,
                        retired: false,
                    },
                },
            )
            .unwrap(),
            CatalogEvent::new(
                clk_b.tick(1_700_000_000_003),
                CatalogOp::UpsertLocationDef {
                    def: LocationDef {
                        location_id: loc_s3.clone(),
                        label: "S3 Cold".to_owned(),
                        kind: LocationKind::Cloud,
                        volume_identity: None,
                        canonical_uri: Some("s3://studio-cold/raw".to_owned()),
                        owner_actor: None,
                        role: LocationUsageRole::Mirror,
                        trust: LocationTrust::Trusted,
                        wanted: LocationWanted::Full,
                        min_copies: 1,
                        retired: false,
                    },
                },
            )
            .unwrap(),
            // Two distinct paths on the SAME loc_nas location_id.
            CatalogEvent::new(
                clk_a.tick(1_700_000_000_004),
                CatalogOp::UpsertReplica {
                    asset_id: aid,
                    key: ReplicaKey {
                        location_id: loc_nas.clone(),
                        rel_path: RelPath::parse("2026/a.dng").unwrap(),
                    },
                    replica: ReplicaState {
                        role: mudroom_catalog::LocationRole::BackupCopy,
                        presence: ReplicaPresence::PresentLastScan,
                        byte_len: Some(4096),
                        mtime_ns: Some(100),
                        last_seen_ms: Some(1_700_000_000_004),
                        last_verified_ms: Some(1_700_000_000_004),
                        verified_by: Some("laptop-a".to_owned()),
                        moved_to: None,
                        sidecar_path: None,
                        sidecar_blake3: None,
                    },
                },
            )
            .unwrap(),
            CatalogEvent::new(
                clk_a.tick(1_700_000_000_005),
                CatalogOp::UpsertReplica {
                    asset_id: aid,
                    key: ReplicaKey {
                        location_id: loc_nas.clone(),
                        rel_path: RelPath::parse("selects/a.dng").unwrap(),
                    },
                    replica: ReplicaState {
                        role: mudroom_catalog::LocationRole::BackupCopy,
                        presence: ReplicaPresence::Present,
                        byte_len: Some(4096),
                        mtime_ns: Some(100),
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
            CatalogEvent::new(
                clk_b.tick(1_700_000_000_006),
                CatalogOp::UpsertReplica {
                    asset_id: aid,
                    key: ReplicaKey {
                        location_id: loc_s3.clone(),
                        rel_path: RelPath::parse("a.dng").unwrap(),
                    },
                    replica: ReplicaState {
                        role: mudroom_catalog::LocationRole::BackupCopy,
                        presence: ReplicaPresence::PresentLastScan,
                        byte_len: Some(4096),
                        mtime_ns: None,
                        last_seen_ms: Some(1_700_000_000_006),
                        last_verified_ms: Some(1_700_000_000_006),
                        verified_by: Some("desktop-b".to_owned()),
                        moved_to: None,
                        sidecar_path: None,
                        sidecar_blake3: None,
                    },
                },
            )
            .unwrap(),
        ];
        if move_second_path {
            events.push(
                CatalogEvent::new(
                    clk_a.tick(1_700_000_000_007),
                    CatalogOp::RemoveReplica {
                        asset_id: aid,
                        key: ReplicaKey {
                            location_id: loc_nas.clone(),
                            rel_path: RelPath::parse("selects/a.dng").unwrap(),
                        },
                        moved_to: Some(RelPath::parse("picks/a.dng").unwrap()),
                    },
                )
                .unwrap(),
            );
        }

        let mut s_canon = CatalogState::new("loc-prop").unwrap();
        s_canon.apply_events(&events).unwrap();

        let mut order: Vec<usize> = (0..events.len()).collect();
        for (i, &p) in perm.iter().enumerate() {
            order.swap(i % events.len(), p % events.len());
        }
        let mut s_perm = CatalogState::new("loc-prop").unwrap();
        for &idx in &order {
            s_perm.apply_event(&events[idx]).unwrap();
        }

        prop_assert_eq!(s_canon.active_location_defs(), s_perm.active_location_defs());
        let a_c = s_canon.get_asset(aid).unwrap();
        let a_p = s_perm.get_asset(aid).unwrap();
        prop_assert_eq!(&a_c.replicas, &a_p.replicas);

        // Two paths on loc_nas + 1 path on loc_s3 => at most 2 distinct locations (1 if loc_nas is Dead).
        let expected_copies = if nas_dead { 1 } else { 2 };
        let defs = s_canon.active_location_defs();
        prop_assert_eq!(a_c.distinct_non_dead_copy_locations(&defs), expected_copies);
        prop_assert_eq!(s_canon.backup_satisfied_for_asset(aid, 2), !nas_dead);
    }
}
