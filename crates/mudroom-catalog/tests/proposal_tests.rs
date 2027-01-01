use std::collections::BTreeMap;

use mudroom_catalog::{
    ActorId, BaseRev, BatchId, BatchMeta, BatchPriorWorkspaceDoc, CatalogError, CatalogEvent,
    CatalogOp, CatalogState, CollectionId, CollectionKind, CollectionRole, ColorLabel,
    ConflictPolicy, EditDelta, Flag, HlcClock, LibraryInitOptions, LibraryStore,
    ProposalConflictOverride, ProposalId, ProposalSource, ProposalStatus, ProposedOp, Rating,
    RejectReason, StagedProposal, TagKey, TagPath, TagProvenance, TagValue, TargetRegisterKey,
    Variant, VariantId, VariantRef, compute_proposal_diff, undo_batch,
};
use mudroom_core::{AssetId, WorkspaceDoc};
use tempfile::TempDir;

fn test_asset_id(label: &str) -> AssetId {
    AssetId(blake3::hash(label.as_bytes()))
}

fn seed_asset(
    lib: &LibraryStore,
    clock: &mut HlcClock,
    now_ms: i64,
    asset_id: AssetId,
    title: Option<&str>,
) {
    let mut events = vec![
        CatalogEvent::new(
            clock.tick(now_ms),
            CatalogOp::UpsertAsset {
                asset_id,
                byte_len: Some(1024),
                format: Some("dng".to_owned()),
                pair_key: None,
            },
        )
        .unwrap(),
    ];
    if let Some(t) = title {
        events.push(
            CatalogEvent::new(
                clock.tick(now_ms),
                CatalogOp::SetTitle {
                    asset_id,
                    title: Some(t.to_owned()),
                },
            )
            .unwrap(),
        );
    }
    lib.append_events(&events).unwrap();
}

fn sample_source() -> ProposalSource {
    ProposalSource::AdHocPrompt {
        prompt: "Cull bursts and apply warm look".to_owned(),
        model: Some("test-vlm".to_owned()),
        script_blake3: blake3::hash(b"script-v1").to_hex().to_string(),
    }
}

#[test]
fn staged_proposal_isolated_from_library_sqlite_until_accept_and_discard() {
    let tmp = TempDir::new().unwrap();
    let lib_path = tmp.path().join("library.sqlite");
    let actor = ActorId::parse("agent-host").unwrap();
    let lib = LibraryStore::init(
        &lib_path,
        LibraryInitOptions {
            actor_id: Some(actor.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let mut clock = HlcClock::new(actor.clone(), 10_000);
    let a1 = test_asset_id("a1");
    seed_asset(&lib, &mut clock, 10_000, a1, Some("Original Title"));

    let (events_before, _) = lib.catalog_store().event_counts().unwrap();

    let pid = ProposalId::from_seed("isolated-1");
    let prop = StagedProposal {
        proposal_id: pid.clone(),
        title: "Stage cull + look".to_owned(),
        actor_id: actor.clone(),
        created_wall_ms: 10_500,
        status: ProposalStatus::Staged,
        source: sample_source(),
        base_revs: BTreeMap::new(),
        ops: vec![
            ProposedOp::SetFlag {
                asset_id: a1,
                flag: Flag::Pick,
            },
            ProposedOp::SetRating {
                asset_id: a1,
                rating: Rating::new(5).unwrap(),
            },
            ProposedOp::SetTitle {
                asset_id: a1,
                title: Some("Proposed Unique Title xyz123".to_owned()),
            },
            ProposedOp::AddTag {
                asset_id: a1,
                tag: TagPath::parse("Theme|Monograph").unwrap(),
            },
        ],
        notes: vec!["note 1".to_owned()],
    };

    let staged = lib.stage_proposal(prop).unwrap();
    assert_eq!(staged.status, ProposalStatus::Staged);
    assert_eq!(staged.base_revs.len(), 4);

    // 1. library.sqlite / events / FTS must remain completely untouched.
    let (events_after_stage, _) = lib.catalog_store().event_counts().unwrap();
    assert_eq!(events_before, events_after_stage);
    let state = lib.load_state().unwrap();
    let live_a1 = state.get_asset(a1).unwrap();
    assert_eq!(live_a1.metadata.flag, Flag::None);
    assert_eq!(live_a1.metadata.rating, Rating::UNRATED);
    assert_eq!(live_a1.metadata.title.as_deref(), Some("Original Title"));
    assert!(live_a1.metadata.tags.is_empty());

    // 2. rebuild_from_state on library.sqlite must not touch local.sqlite staged_proposals.
    lib.catalog_store().rebuild_from_state(&state).unwrap();
    let listed = lib.list_proposals(Some("staged")).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].proposal_id, pid);

    // 3. diff_proposal previews changes accurately without mutating state.
    let diff = lib.diff_proposal(&pid).unwrap();
    assert_eq!(diff.counts.total_ops, 4);
    assert_eq!(diff.counts.picks, 1);
    assert_eq!(diff.counts.ratings_changed, 1);
    assert_eq!(diff.counts.text_fields_changed, 1);
    assert_eq!(diff.counts.tags_added, 1);
    assert_eq!(diff.counts.conflicts, 0);

    // 4. Discard leaves library.sqlite untouched and forbids subsequent accept.
    let discarded = lib.discard_proposal(&pid).unwrap();
    assert!(matches!(discarded.status, ProposalStatus::Discarded { .. }));
    assert!(lib.list_proposals(Some("staged")).unwrap().is_empty());
    assert_eq!(lib.list_proposals(Some("discarded")).unwrap().len(), 1);

    let err = lib
        .accept_proposal(&pid, ConflictPolicy::Abort, &BTreeMap::new())
        .unwrap_err();
    assert!(matches!(err, CatalogError::Conflict(_)));
    let (events_after_discard, _) = lib.catalog_store().event_counts().unwrap();
    assert_eq!(events_before, events_after_discard);
}

#[test]
fn target_register_key_roundtrip_and_read_time_base_rev_preservation() {
    let a1 = test_asset_id("rk-1");
    let keys = vec![
        TargetRegisterKey::AssetRating { asset_id: a1 },
        TargetRegisterKey::AssetFlag { asset_id: a1 },
        TargetRegisterKey::AssetColorLabel { asset_id: a1 },
        TargetRegisterKey::AssetTitle { asset_id: a1 },
        TargetRegisterKey::AssetDescription { asset_id: a1 },
        TargetRegisterKey::AssetTag {
            asset_id: a1,
            tag: TagPath::parse("Place|Japan:Kyoto 2027").unwrap(),
        },
        TargetRegisterKey::AssetTypedTag {
            asset_id: a1,
            key: TagKey::new("semantic", "scene:street").unwrap(),
        },
        TargetRegisterKey::AssetVariant {
            asset_id: a1,
            variant_id: VariantId::parse("vc-look:1").unwrap(),
        },
        TargetRegisterKey::Collection {
            collection_id: CollectionId::parse("col:hero 1").unwrap(),
        },
        TargetRegisterKey::CollectionItem {
            collection_id: CollectionId::parse("col:hero 1").unwrap(),
            item: VariantRef {
                asset_id: a1,
                variant_id: VariantId::master(),
            },
        },
        TargetRegisterKey::WorkspaceDoc {
            namespace: "book.doc".to_owned(),
            doc_id: "kyoto:monograph".to_owned(),
        },
    ];
    for key in keys {
        let s = key.canonical_string();
        let parsed = TargetRegisterKey::parse(&s).unwrap();
        assert_eq!(parsed, key);
        let json = serde_json::to_string(&key).unwrap();
        let de: TargetRegisterKey = serde_json::from_str(&json).unwrap();
        assert_eq!(de, key);
    }

    // Verify `snapshot_missing_base_revs` never overwrites pre-captured BaseRev.
    let actor = ActorId::parse("snap-actor").unwrap();
    let lib = LibraryStore::open_in_memory().unwrap();
    let mut clock = HlcClock::new(actor.clone(), 5_000);
    seed_asset(&lib, &mut clock, 5_000, a1, None);
    // User sets rating = 3 at 5_100, AFTER script read rating as Absent at 5_000.
    lib.append_events(&[CatalogEvent::new(
        clock.tick(5_100),
        CatalogOp::SetRating {
            asset_id: a1,
            rating: Rating::new(3).unwrap(),
        },
    )
    .unwrap()])
        .unwrap();

    let mut pre_base_revs = BTreeMap::new();
    pre_base_revs.insert(
        TargetRegisterKey::AssetRating { asset_id: a1 },
        BaseRev::Absent,
    );
    let prop = StagedProposal {
        proposal_id: ProposalId::from_seed("preserve-base-rev"),
        title: "Keep read-time BaseRev".to_owned(),
        actor_id: actor,
        created_wall_ms: 5_200,
        status: ProposalStatus::Staged,
        source: sample_source(),
        base_revs: pre_base_revs,
        ops: vec![
            ProposedOp::SetRating {
                asset_id: a1,
                rating: Rating::new(5).unwrap(),
            },
            ProposedOp::SetFlag {
                asset_id: a1,
                flag: Flag::Pick,
            },
        ],
        notes: Vec::new(),
    };
    let staged = lib.stage_proposal(prop).unwrap();
    assert_eq!(
        staged
            .base_revs
            .get(&TargetRegisterKey::AssetRating { asset_id: a1 }),
        Some(&BaseRev::Absent)
    );
    let diff = lib.diff_proposal(&staged.proposal_id).unwrap();
    assert_eq!(diff.counts.conflicts, 1);
}

#[test]
fn concurrent_edit_conflicts_abort_skip_force_overrides_and_variant_heads() {
    let lib = LibraryStore::open_in_memory().unwrap();
    let actor = lib.actor_id().unwrap();
    let mut clock = HlcClock::new(actor.clone(), 20_000);

    let a_flag = test_asset_id("c-flag");
    let a_var = test_asset_id("c-var");
    let a_clean = test_asset_id("c-clean");
    seed_asset(&lib, &mut clock, 20_000, a_flag, None);
    seed_asset(&lib, &mut clock, 20_000, a_var, None);
    seed_asset(&lib, &mut clock, 20_000, a_clean, None);

    let vc_id = VariantId::parse("vc_look_a").unwrap();
    let initial_var = Variant::from_recipe(
        vc_id.clone(),
        Some("Look A".to_owned()),
        false,
        mudroom_catalog::EditRecipe {
            look_profile_id: None,
            edit_delta: EditDelta {
                ev_delta: Some(0.25),
                ..Default::default()
            },
            foreign_passthrough: BTreeMap::new(),
        },
    );
    lib.append_events(&[
        CatalogEvent::new(
            clock.tick(20_100),
            CatalogOp::SetFlag {
                asset_id: a_flag,
                flag: Flag::None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(20_100),
            CatalogOp::UpsertVariant {
                asset_id: a_var,
                variant: initial_var,
                base_revs: Vec::new(),
            },
        )
        .unwrap(),
    ])
    .unwrap();

    // Stage proposal while flag is None and vc_look_a has ev_delta=0.25.
    let pid = ProposalId::from_seed("conflicts-1");
    let proposed_var = Variant::from_recipe(
        vc_id.clone(),
        Some("Look A".to_owned()),
        false,
        mudroom_catalog::EditRecipe {
            look_profile_id: None,
            edit_delta: EditDelta {
                ev_delta: Some(1.10),
                ..Default::default()
            },
            foreign_passthrough: BTreeMap::new(),
        },
    );
    lib.stage_proposal(StagedProposal {
        proposal_id: pid.clone(),
        title: "Cull + Look A".to_owned(),
        actor_id: actor.clone(),
        created_wall_ms: 20_200,
        status: ProposalStatus::Staged,
        source: sample_source(),
        base_revs: BTreeMap::new(),
        ops: vec![
            ProposedOp::SetFlag {
                asset_id: a_flag,
                flag: Flag::Pick,
            },
            ProposedOp::UpsertVariant {
                asset_id: a_var,
                variant: Box::new(proposed_var),
            },
            ProposedOp::SetRating {
                asset_id: a_clean,
                rating: Rating::new(4).unwrap(),
            },
        ],
        notes: Vec::new(),
    })
    .unwrap();

    // Concurrent user edits from another actor on `a_flag` and `a_var` while proposal is staged.
    let other_actor = ActorId::parse("human-ui").unwrap();
    let mut other_clock = HlcClock::new(other_actor, 20_500);
    let state_before_user = lib.load_state().unwrap();
    let var_base_revs = state_before_user.winning_variant_base_revs(a_var, &vc_id);
    let user_var = Variant::from_recipe(
        vc_id.clone(),
        Some("Look A".to_owned()),
        false,
        mudroom_catalog::EditRecipe {
            look_profile_id: None,
            edit_delta: EditDelta {
                ev_delta: Some(-0.50),
                ..Default::default()
            },
            foreign_passthrough: BTreeMap::new(),
        },
    );
    lib.append_events(&[
        CatalogEvent::new(
            other_clock.tick(20_500),
            CatalogOp::SetFlag {
                asset_id: a_flag,
                flag: Flag::Reject,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            other_clock.tick(20_500),
            CatalogOp::UpsertVariant {
                asset_id: a_var,
                variant: user_var,
                base_revs: var_base_revs,
            },
        )
        .unwrap(),
    ])
    .unwrap();

    // Diff shows 2 conflicts.
    let diff = lib.diff_proposal(&pid).unwrap();
    assert_eq!(diff.counts.conflicts, 2);

    // 1. Abort returns Conflict listing both registers and leaves state unchanged.
    let abort_err = lib
        .accept_proposal(&pid, ConflictPolicy::Abort, &BTreeMap::new())
        .unwrap_err();
    assert!(
        matches!(abort_err, CatalogError::Conflict(ref msg) if msg.contains("flag") && msg.contains("variant"))
    );
    assert_eq!(
        lib.load_state()
            .unwrap()
            .get_asset(a_clean)
            .unwrap()
            .metadata
            .rating,
        Rating::UNRATED
    );

    // 2. Override: KeepMine for a_flag, TakeProposal for a_var -> succeeds under Abort!
    let mut overrides = BTreeMap::new();
    overrides.insert(
        TargetRegisterKey::AssetFlag { asset_id: a_flag },
        ProposalConflictOverride::KeepMine,
    );
    overrides.insert(
        TargetRegisterKey::AssetVariant {
            asset_id: a_var,
            variant_id: vc_id.clone(),
        },
        ProposalConflictOverride::TakeProposal,
    );
    let rep = lib
        .accept_proposal(&pid, ConflictPolicy::Abort, &overrides)
        .unwrap();
    assert_eq!(rep.applied_ops, 2);
    assert_eq!(rep.kept_mine.len(), 1);
    assert_eq!(rep.conflicts.len(), 2);

    let after = lib.load_state().unwrap();
    // Kept user's Reject on a_flag.
    assert_eq!(after.get_asset(a_flag).unwrap().metadata.flag, Flag::Reject);
    // Cleanly applied rating on a_clean.
    assert_eq!(
        after.get_asset(a_clean).unwrap().metadata.rating,
        Rating::new(4).unwrap()
    );
    // Took proposal's Look A (1.10 EV) AND superseded user's t=1 edit with ZERO multi-value fork!
    let v_after = after.get_asset(a_var).unwrap();
    assert!(v_after.variant_conflicts.is_empty());
    assert_eq!(
        v_after.variants.get(&vc_id).unwrap().edit_delta.ev_delta,
        Some(1.10)
    );

    // Undo restores user's t=1 variant (-0.50 EV) and a_clean rating (0)!
    let undo_rep = lib
        .undo_edit_batch(21_000, &rep.batch_id, ConflictPolicy::Abort)
        .unwrap();
    assert_eq!(undo_rep.restored_variants, 1);
    assert_eq!(undo_rep.restored_fields, 1);
    let after_undo = lib.load_state().unwrap();
    assert_eq!(
        after_undo
            .get_asset(a_var)
            .unwrap()
            .variants
            .get(&vc_id)
            .unwrap()
            .edit_delta
            .ev_delta,
        Some(-0.50)
    );
    assert_eq!(
        after_undo.get_asset(a_clean).unwrap().metadata.rating,
        Rating::UNRATED
    );

    // Test ConflictPolicy::Skip on a fresh proposal with the same concurrent edit conflict.
    let pid_skip = ProposalId::from_seed("conflicts-skip");
    lib.stage_proposal(StagedProposal {
        proposal_id: pid_skip.clone(),
        title: "Skip conflicted".to_owned(),
        actor_id: actor,
        created_wall_ms: 22_000,
        status: ProposalStatus::Staged,
        source: sample_source(),
        base_revs: BTreeMap::new(),
        ops: vec![
            ProposedOp::SetFlag {
                asset_id: a_flag,
                flag: Flag::Pick,
            },
            ProposedOp::SetRating {
                asset_id: a_clean,
                rating: Rating::new(5).unwrap(),
            },
        ],
        notes: Vec::new(),
    })
    .unwrap();
    lib.append_events(&[CatalogEvent::new(
        other_clock.tick(22_500),
        CatalogOp::SetFlag {
            asset_id: a_flag,
            flag: Flag::None,
        },
    )
    .unwrap()])
        .unwrap();
    let skip_rep = lib
        .accept_proposal(&pid_skip, ConflictPolicy::Skip, &BTreeMap::new())
        .unwrap();
    assert_eq!(skip_rep.applied_ops, 1);
    assert_eq!(skip_rep.skipped_conflicts.len(), 1);
    let state_skip = lib.load_state().unwrap();
    assert_eq!(
        state_skip.get_asset(a_flag).unwrap().metadata.flag,
        Flag::None
    );
    assert_eq!(
        state_skip.get_asset(a_clean).unwrap().metadata.rating,
        Rating::new(5).unwrap()
    );
}

#[test]
fn stale_deleted_and_aliased_assets_and_tag_provenance_promotion() {
    let lib = LibraryStore::open_in_memory().unwrap();
    let actor = lib.actor_id().unwrap();
    let mut clock = HlcClock::new(actor.clone(), 30_000);

    let surrogate = test_asset_id("surrogate");
    let canon = test_asset_id("canonical");
    let deleted = test_asset_id("deleted");
    seed_asset(&lib, &mut clock, 30_000, surrogate, None);
    seed_asset(&lib, &mut clock, 30_000, canon, None);
    seed_asset(&lib, &mut clock, 30_000, deleted, None);

    let k_auto_prom = TagKey::new("semantic", "subject").unwrap();
    let k_keep_auto = TagKey::new("pass", "sharpness_tier").unwrap();

    let pid = ProposalId::from_seed("alias-stale-prov");
    lib.stage_proposal(StagedProposal {
        proposal_id: pid.clone(),
        title: "Aliased + Stale + Tag promotion".to_owned(),
        actor_id: actor,
        created_wall_ms: 30_100,
        status: ProposalStatus::Staged,
        source: sample_source(),
        base_revs: BTreeMap::new(),
        ops: vec![
            ProposedOp::SetRating {
                asset_id: surrogate,
                rating: Rating::new(5).unwrap(),
            },
            ProposedOp::SetTypedTag {
                asset_id: surrogate,
                key: k_auto_prom.clone(),
                value: Some(TagValue::Keyword {
                    value: "portrait".to_owned(),
                }),
                provenance: TagProvenance::Auto {
                    model: "vlm".to_owned(),
                    model_version: "1".to_owned(),
                    confidence: 0.92,
                },
                keep_auto: false,
            },
            ProposedOp::SetTypedTag {
                asset_id: surrogate,
                key: k_keep_auto.clone(),
                value: Some(TagValue::Keyword {
                    value: "crisp".to_owned(),
                }),
                provenance: TagProvenance::Auto {
                    model: "cull".to_owned(),
                    model_version: "1".to_owned(),
                    confidence: 0.99,
                },
                keep_auto: true,
            },
            ProposedOp::SetFlag {
                asset_id: deleted,
                flag: Flag::Pick,
            },
        ],
        notes: Vec::new(),
    })
    .unwrap();

    // Promote surrogate -> canon and delete `deleted` before accept.
    lib.append_events(&[
        CatalogEvent::new(
            clock.tick(30_200),
            CatalogOp::PromoteAsset {
                from_id: surrogate,
                to_id: canon,
                reason: Some("verified".to_owned()),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(30_200),
            CatalogOp::DeleteAsset { asset_id: deleted },
        )
        .unwrap(),
    ])
    .unwrap();

    let diff = lib.diff_proposal(&pid).unwrap();
    assert_eq!(diff.counts.stale_targets, 1);

    let rep = lib
        .accept_proposal(&pid, ConflictPolicy::Abort, &BTreeMap::new())
        .unwrap();
    assert_eq!(rep.applied_ops, 3);
    assert_eq!(rep.stale_targets.len(), 1);

    let state = lib.load_state().unwrap();
    // Deleted asset MUST NOT be resurrected!
    assert!(state.get_asset(deleted).is_none());
    // Aliased asset resolved to `canon` with promoted Human tag + kept Auto tag.
    let asset = state.get_asset(canon).unwrap();
    assert_eq!(asset.metadata.rating, Rating::new(5).unwrap());
    assert!(matches!(
        asset
            .metadata
            .typed_tags
            .get(&k_auto_prom)
            .unwrap()
            .provenance,
        TagProvenance::Human { .. }
    ));
    assert!(matches!(
        asset
            .metadata
            .typed_tags
            .get(&k_keep_auto)
            .unwrap()
            .provenance,
        TagProvenance::Auto { .. }
    ));
}

#[test]
fn generalized_undo_batch_restores_all_proposal_fields_and_handles_conflicts() {
    let lib = LibraryStore::open_in_memory().unwrap();
    let actor = lib.actor_id().unwrap();
    let mut clock = HlcClock::new(actor.clone(), 40_000);

    let a1 = test_asset_id("undo-1");
    let a2 = test_asset_id("undo-2");
    seed_asset(&lib, &mut clock, 40_000, a1, Some("Initial Title"));
    seed_asset(&lib, &mut clock, 40_000, a2, None);

    let col_existing = CollectionId::parse("col_existing").unwrap();
    let col_new = CollectionId::parse("col_new").unwrap();
    let vc_keep = VariantId::parse("vc_existing").unwrap();
    let vc_new = VariantId::parse("vc_new").unwrap();
    let vc_del = VariantId::parse("vc_del").unwrap();

    let tag_keep = TagPath::parse("Keep|Tag").unwrap();
    let tag_add = TagPath::parse("New|Tag").unwrap();
    let k_prior_auto = TagKey::new("semantic", "scene").unwrap();
    let k_prior_rej = TagKey::new("semantic", "rejected_before").unwrap();
    let k_fresh = TagKey::new("semantic", "fresh").unwrap();

    lib.append_events(&[
        CatalogEvent::new(
            clock.tick(40_100),
            CatalogOp::SetRating {
                asset_id: a1,
                rating: Rating::new(2).unwrap(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(40_100),
            CatalogOp::SetFlag {
                asset_id: a1,
                flag: Flag::Reject,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(40_100),
            CatalogOp::SetColorLabel {
                asset_id: a1,
                label: Some(ColorLabel::parse("Blue").unwrap()),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(40_100),
            CatalogOp::SetDescription {
                asset_id: a1,
                description: Some("Old Desc".to_owned()),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(40_100),
            CatalogOp::AddTag {
                asset_id: a1,
                tag: tag_keep.clone(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(40_100),
            CatalogOp::SetTypedTag {
                asset_id: a1,
                key: k_prior_auto.clone(),
                value: Some(TagValue::Keyword {
                    value: "street".to_owned(),
                }),
                provenance: TagProvenance::Auto {
                    model: "clip".to_owned(),
                    model_version: "1".to_owned(),
                    confidence: 0.75,
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(40_100),
            CatalogOp::SetTypedTag {
                asset_id: a1,
                key: k_prior_rej.clone(),
                value: None,
                provenance: TagProvenance::Rejected {
                    actor_id: actor.clone(),
                    reason: Some(RejectReason::DismissedAutoTag),
                },
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(40_100),
            CatalogOp::UpsertCollection {
                id: col_existing.clone(),
                name: "Existing Album".to_owned(),
                parent_id: None,
                role: CollectionRole::Album,
                sort_order: 1,
                smart_query: None,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(40_100),
            CatalogOp::AddCollectionItem {
                collection_id: col_existing.clone(),
                item: VariantRef {
                    asset_id: a1,
                    variant_id: VariantId::master(),
                },
                order_key: 1.0,
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(40_100),
            CatalogOp::UpsertVariant {
                asset_id: a1,
                variant: Variant::from_recipe(
                    vc_keep.clone(),
                    Some("Existing".to_owned()),
                    false,
                    mudroom_catalog::EditRecipe {
                        look_profile_id: None,
                        edit_delta: EditDelta {
                            contrast: Some(10.0),
                            ..Default::default()
                        },
                        foreign_passthrough: BTreeMap::new(),
                    },
                ),
                base_revs: Vec::new(),
            },
        )
        .unwrap(),
        CatalogEvent::new(
            clock.tick(40_100),
            CatalogOp::UpsertVariant {
                asset_id: a1,
                variant: Variant::from_recipe(
                    vc_del.clone(),
                    Some("To Delete".to_owned()),
                    false,
                    Default::default(),
                ),
                base_revs: Vec::new(),
            },
        )
        .unwrap(),
    ])
    .unwrap();

    let pid = ProposalId::from_seed("full-undo-1");
    lib.stage_proposal(StagedProposal {
        proposal_id: pid.clone(),
        title: "Full multi-register proposal".to_owned(),
        actor_id: actor.clone(),
        created_wall_ms: 40_200,
        status: ProposalStatus::Staged,
        source: ProposalSource::SavedWorkflow {
            workflow_id: "wf-cull".to_owned(),
            params_json: "{}".to_owned(),
            script_blake3: blake3::hash(b"wf").to_hex().to_string(),
        },
        base_revs: BTreeMap::new(),
        ops: vec![
            ProposedOp::SetRating {
                asset_id: a1,
                rating: Rating::new(5).unwrap(),
            },
            ProposedOp::SetFlag {
                asset_id: a1,
                flag: Flag::Pick,
            },
            ProposedOp::SetColorLabel {
                asset_id: a1,
                label: Some(ColorLabel::parse("Red").unwrap()),
            },
            ProposedOp::SetTitle {
                asset_id: a1,
                title: Some("New Title".to_owned()),
            },
            ProposedOp::SetDescription {
                asset_id: a1,
                description: Some("New Desc".to_owned()),
            },
            ProposedOp::RemoveTag {
                asset_id: a1,
                tag: tag_keep.clone(),
            },
            ProposedOp::AddTag {
                asset_id: a1,
                tag: tag_add.clone(),
            },
            ProposedOp::SetTypedTag {
                asset_id: a1,
                key: k_prior_auto.clone(),
                value: Some(TagValue::Keyword {
                    value: "street_night".to_owned(),
                }),
                provenance: TagProvenance::Auto {
                    model: "vlm".to_owned(),
                    model_version: "2".to_owned(),
                    confidence: 0.9,
                },
                keep_auto: false,
            },
            ProposedOp::SetTypedTag {
                asset_id: a1,
                key: k_prior_rej.clone(),
                value: Some(TagValue::Keyword {
                    value: "revived".to_owned(),
                }),
                provenance: TagProvenance::Human {
                    actor_id: actor.clone(),
                },
                keep_auto: false,
            },
            ProposedOp::SetTypedTag {
                asset_id: a1,
                key: k_fresh.clone(),
                value: Some(TagValue::Number {
                    value: 42.0,
                    unit: None,
                }),
                provenance: TagProvenance::Auto {
                    model: "vlm".to_owned(),
                    model_version: "2".to_owned(),
                    confidence: 0.95,
                },
                keep_auto: true,
            },
            ProposedOp::UpsertCollection {
                id: col_existing.clone(),
                name: "Renamed Album".to_owned(),
                parent_id: None,
                role: CollectionRole::Album,
                sort_order: 2,
                smart_query: None,
            },
            ProposedOp::RemoveCollectionItem {
                collection_id: col_existing.clone(),
                item: VariantRef {
                    asset_id: a1,
                    variant_id: VariantId::master(),
                },
            },
            ProposedOp::UpsertCollection {
                id: col_new.clone(),
                name: "Agent Picks".to_owned(),
                parent_id: None,
                role: CollectionRole::Album,
                sort_order: 3,
                smart_query: None,
            },
            ProposedOp::AddCollectionItem {
                collection_id: col_new.clone(),
                item: VariantRef {
                    asset_id: a2,
                    variant_id: VariantId::master(),
                },
                order_key: 1.0,
            },
            ProposedOp::UpsertVariant {
                asset_id: a1,
                variant: Box::new(Variant::from_recipe(
                    vc_keep.clone(),
                    Some("Existing".to_owned()),
                    false,
                    mudroom_catalog::EditRecipe {
                        look_profile_id: None,
                        edit_delta: EditDelta {
                            contrast: Some(50.0),
                            ..Default::default()
                        },
                        foreign_passthrough: BTreeMap::new(),
                    },
                )),
            },
            ProposedOp::UpsertVariant {
                asset_id: a1,
                variant: Box::new(Variant::from_recipe(
                    vc_new.clone(),
                    Some("New Copy".to_owned()),
                    false,
                    Default::default(),
                )),
            },
            ProposedOp::RemoveVariant {
                asset_id: a1,
                variant_id: vc_del.clone(),
            },
        ],
        notes: Vec::new(),
    })
    .unwrap();

    let rep = lib
        .accept_proposal(&pid, ConflictPolicy::Abort, &BTreeMap::new())
        .unwrap();
    assert_eq!(rep.applied_ops, 17);

    // Undo the entire proposal batch!
    let undo_rep = lib
        .undo_edit_batch(41_000, &rep.batch_id, ConflictPolicy::Abort)
        .unwrap();
    assert_eq!(undo_rep.reverted_proposal_id.as_ref(), Some(&pid));
    assert_eq!(undo_rep.restored_variants, 2); // vc_keep + vc_del
    assert_eq!(undo_rep.removed_variants, 1); // vc_new
    assert_eq!(undo_rep.restored_fields, 14);

    // Proposal status in local.sqlite updated to Reverted!
    let prop_after_undo = lib.get_proposal(&pid).unwrap().unwrap();
    assert!(matches!(
        prop_after_undo.status,
        ProposalStatus::Reverted {
            ref batch_id,
            ref undo_batch_id,
            ..
        } if batch_id == &rep.batch_id && undo_batch_id == &undo_rep.undo_batch_id
    ));

    // Verify every single field was restored!
    let state = lib.load_state().unwrap();
    let asset1 = state.get_asset(a1).unwrap();
    assert_eq!(asset1.metadata.rating, Rating::new(2).unwrap());
    assert_eq!(asset1.metadata.flag, Flag::Reject);
    assert_eq!(
        asset1.metadata.color_label.as_ref().map(ColorLabel::as_str),
        Some("Blue")
    );
    assert_eq!(asset1.metadata.title.as_deref(), Some("Initial Title"));
    assert_eq!(asset1.metadata.description.as_deref(), Some("Old Desc"));
    assert!(asset1.metadata.tags.contains(&tag_keep));
    assert!(!asset1.metadata.tags.contains(&tag_add));

    let restored_auto = asset1.metadata.typed_tags.get(&k_prior_auto).unwrap();
    assert_eq!(
        restored_auto.value,
        TagValue::Keyword {
            value: "street".to_owned()
        }
    );
    assert!(matches!(
        restored_auto.provenance,
        TagProvenance::Auto { .. }
    ));
    assert!(!asset1.metadata.typed_tags.contains_key(&k_prior_rej));
    assert!(asset1.metadata.rejected_tags.contains_key(&k_prior_rej));
    assert!(!asset1.metadata.typed_tags.contains_key(&k_fresh));

    let col_ex = state.get_collection(&col_existing).unwrap();
    assert_eq!(col_ex.name, "Existing Album");
    assert!(matches!(
        &col_ex.kind,
        CollectionKind::Static { items } if items.len() == 1 && items[0].asset_id == a1
    ));
    assert!(state.get_collection(&col_new).is_none());

    assert_eq!(
        asset1.variants.get(&vc_keep).unwrap().edit_delta.contrast,
        Some(10.0)
    );
    assert!(!asset1.variants.contains_key(&vc_new));
    assert!(asset1.variants.contains_key(&vc_del));

    // Redo (undo the undo)!
    let redo_rep = lib
        .undo_edit_batch(42_000, &undo_rep.undo_batch_id, ConflictPolicy::Abort)
        .unwrap();
    assert_eq!(redo_rep.restored_variants, 2); // vc_keep + vc_new
    assert_eq!(redo_rep.removed_variants, 1); // vc_del
    assert_eq!(redo_rep.restored_fields, 14);
    let state_redo = lib.load_state().unwrap();
    let asset1_redo = state_redo.get_asset(a1).unwrap();
    assert_eq!(asset1_redo.metadata.rating, Rating::new(5).unwrap());
    assert_eq!(asset1_redo.metadata.flag, Flag::Pick);
    assert!(asset1_redo.variants.contains_key(&vc_new));
    assert!(!asset1_redo.variants.contains_key(&vc_del));
    assert!(state_redo.get_collection(&col_new).is_some());

    // Post-redo concurrent edit on rating triggers ConflictPolicy::{Abort, Skip, Force} in undo_batch!
    let (mut post_clock, post_ms) = lib.next_clock().unwrap();
    lib.append_events(&[CatalogEvent::new(
        post_clock.tick(post_ms + 1),
        CatalogOp::SetRating {
            asset_id: a1,
            rating: Rating::new(1).unwrap(),
        },
    )
    .unwrap()])
        .unwrap();
    let abort_undo =
        lib.undo_edit_batch(post_ms + 2, &redo_rep.undo_batch_id, ConflictPolicy::Abort);
    assert!(matches!(abort_undo, Err(CatalogError::Conflict(_))));

    let skip_undo = lib
        .undo_edit_batch(post_ms + 3, &redo_rep.undo_batch_id, ConflictPolicy::Skip)
        .unwrap();
    assert_eq!(
        skip_undo.register_skipped,
        vec![TargetRegisterKey::AssetRating { asset_id: a1 }]
    );
    let after_skip_undo = lib.load_state().unwrap();
    // Rating kept user's 1 star, while flag reverted back to Reject!
    assert_eq!(
        after_skip_undo.get_asset(a1).unwrap().metadata.rating,
        Rating::new(1).unwrap()
    );
    assert_eq!(
        after_skip_undo.get_asset(a1).unwrap().metadata.flag,
        Flag::Reject
    );
}

#[test]
fn batch_meta_backward_compat_and_workspace_doc_undo() {
    // Legacy BatchMeta JSON without new fields deserializes cleanly.
    let legacy_json = r#"{
        "batch_id": "b_100_abcdef012345",
        "actor_id": "macbook",
        "created_wall_ms": 100,
        "command": "mud edit apply",
        "target_count": 0
    }"#;
    let legacy: BatchMeta = serde_json::from_str(legacy_json).unwrap();
    assert!(legacy.prior_asset_fields.is_empty());
    assert!(legacy.prior_collections.is_empty());
    assert!(legacy.prior_workspace_docs.is_empty());
    assert_eq!(legacy.proposal_id, None);

    // BatchPriorWorkspaceDoc undo & conflict test.
    let actor = ActorId::parse("ws-actor").unwrap();
    let mut clock = HlcClock::new(actor.clone(), 50_000);
    let mut state = CatalogState::new("ws-undo").unwrap();

    let ts_init = clock.tick(50_000);
    let doc_v1 = WorkspaceDoc {
        namespace: "book.doc".to_owned(),
        doc_id: "b1".to_owned(),
        schema_version: 1,
        payload_json: r#"{"spreads":1}"#.to_owned(),
    };
    let doc_v2 = WorkspaceDoc {
        namespace: "book.doc".to_owned(),
        doc_id: "b1".to_owned(),
        schema_version: 1,
        payload_json: r#"{"spreads":4}"#.to_owned(),
    };
    let mut log = vec![
        CatalogEvent::new(
            ts_init.clone(),
            CatalogOp::UpsertWorkspaceDoc {
                namespace: doc_v1.namespace.clone(),
                doc_id: doc_v1.doc_id.clone(),
                schema_version: 1,
                payload_json: doc_v1.payload_json.clone(),
            },
        )
        .unwrap(),
    ];

    let batch_id = BatchId::parse("b_50100_112233445566").unwrap();
    let ts_meta = clock.tick(50_100);
    let ts_op = clock.tick(50_100);
    let meta = BatchMeta {
        batch_id: batch_id.clone(),
        actor_id: actor,
        created_wall_ms: 50_100,
        command: "book update".to_owned(),
        query: None,
        target_variant: None,
        reverted_batch_id: None,
        target_count: 1,
        prior_variants: Vec::new(),
        prior_asset_fields: Vec::new(),
        prior_collections: Vec::new(),
        prior_workspace_docs: vec![BatchPriorWorkspaceDoc {
            namespace: doc_v1.namespace.clone(),
            doc_id: doc_v1.doc_id.clone(),
            prior: Some(doc_v1.clone()),
            prior_rev: Some(ts_init),
            emitted_rev: Some(ts_op.clone()),
        }],
        proposal_id: None,
    };
    log.push(
        CatalogEvent::with_batch(
            ts_meta,
            batch_id.clone(),
            CatalogOp::RecordBatchMeta { meta },
        )
        .unwrap(),
    );
    log.push(
        CatalogEvent::with_batch(
            ts_op,
            batch_id.clone(),
            CatalogOp::UpsertWorkspaceDoc {
                namespace: doc_v2.namespace.clone(),
                doc_id: doc_v2.doc_id.clone(),
                schema_version: 1,
                payload_json: doc_v2.payload_json,
            },
        )
        .unwrap(),
    );
    state.apply_events(&log).unwrap();
    assert_eq!(
        state
            .get_workspace_doc("book.doc", "b1")
            .unwrap()
            .0
            .payload_json,
        r#"{"spreads":4}"#
    );

    let (undo_evs, undo_rep) = undo_batch(
        &mut state,
        &log,
        &mut clock,
        50_200,
        &batch_id,
        ConflictPolicy::Abort,
    )
    .unwrap();
    assert_eq!(undo_rep.restored_fields, 1);
    assert_eq!(
        state
            .get_workspace_doc("book.doc", "b1")
            .unwrap()
            .0
            .payload_json,
        r#"{"spreads":1}"#
    );
    log.extend(undo_evs);
    // Redo restores spreads=4.
    let (_, redo_rep) = undo_batch(
        &mut state,
        &log,
        &mut clock,
        50_300,
        &undo_rep.undo_batch_id,
        ConflictPolicy::Abort,
    )
    .unwrap();
    assert_eq!(redo_rep.restored_fields, 1);
    assert_eq!(
        state
            .get_workspace_doc("book.doc", "b1")
            .unwrap()
            .0
            .payload_json,
        r#"{"spreads":4}"#
    );
}

#[test]
fn crash_recovery_2db_reconciliation_on_open_and_idempotent_retry() {
    let tmp = TempDir::new().unwrap();
    let lib_path = tmp.path().join("library.sqlite");
    let pid = ProposalId::from_seed("crash-rec-1");
    let a1 = test_asset_id("crash-a1");
    let batch_id: BatchId;

    {
        let actor = ActorId::parse("crash-actor").unwrap();
        let lib = LibraryStore::init(
            &lib_path,
            LibraryInitOptions {
                actor_id: Some(actor.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        let mut clock = HlcClock::new(actor.clone(), 60_000);
        seed_asset(&lib, &mut clock, 60_000, a1, None);

        let prop = lib
            .stage_proposal(StagedProposal {
                proposal_id: pid.clone(),
                title: "Crash test".to_owned(),
                actor_id: actor.clone(),
                created_wall_ms: 60_100,
                status: ProposalStatus::Staged,
                source: sample_source(),
                base_revs: BTreeMap::new(),
                ops: vec![ProposedOp::SetRating {
                    asset_id: a1,
                    rating: Rating::new(5).unwrap(),
                }],
                notes: Vec::new(),
            })
            .unwrap();

        // Simulate crash: Step 1 commits RecordBatchMeta + SetRating directly to library.sqlite,
        // while local.sqlite still remains `Staged`.
        let mut state = lib.load_state().unwrap();
        let (mut events, report) = mudroom_catalog::plan_accept_proposal(
            &mut state,
            &mut clock,
            60_200,
            &prop,
            &actor,
            ConflictPolicy::Abort,
            &BTreeMap::new(),
        )
        .unwrap();
        batch_id = report.batch_id;
        lib.append_events(&events).unwrap();
        events.clear();
        assert_eq!(
            lib.get_proposal(&pid).unwrap().unwrap().status,
            ProposalStatus::Staged
        );
    }

    // Re-opening `LibraryStore::open` must automatically reconcile local.sqlite -> Applied!
    let reopened = LibraryStore::open(&lib_path).unwrap();
    let prop_after = reopened.get_proposal(&pid).unwrap().unwrap();
    assert!(matches!(
        prop_after.status,
        ProposalStatus::Applied { batch_id: ref bid, .. } if bid == &batch_id
    ));

    let (events_before_retry, _) = reopened.catalog_store().event_counts().unwrap();
    let retry_rep = reopened
        .accept_proposal(&pid, ConflictPolicy::Abort, &BTreeMap::new())
        .unwrap();
    assert!(retry_rep.idempotent_replay);
    assert_eq!(retry_rep.batch_id, batch_id);
    let (events_after_retry, _) = reopened.catalog_store().event_counts().unwrap();
    assert_eq!(events_before_retry, events_after_retry);

    // Also test direct in-process retry (step 1 committed to library.sqlite, step 2 crashed before re-open)
    // AND open reconciliation when already undone in library.sqlite.
    let pid2 = ProposalId::from_seed("crash-rec-2");
    let lib2_path = tmp.path().join("library2.sqlite");
    let undo_batch_id: BatchId;
    {
        let actor = ActorId::parse("crash-actor2").unwrap();
        let lib2 = LibraryStore::init(
            &lib2_path,
            LibraryInitOptions {
                actor_id: Some(actor.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        let mut clock = HlcClock::new(actor.clone(), 65_000);
        seed_asset(&lib2, &mut clock, 65_000, a1, None);
        let prop2 = lib2
            .stage_proposal(StagedProposal {
                proposal_id: pid2.clone(),
                title: "Crash retry without reopen".to_owned(),
                actor_id: actor.clone(),
                created_wall_ms: 65_100,
                status: ProposalStatus::Staged,
                source: sample_source(),
                base_revs: BTreeMap::new(),
                ops: vec![ProposedOp::SetFlag {
                    asset_id: a1,
                    flag: Flag::Pick,
                }],
                notes: Vec::new(),
            })
            .unwrap();
        let mut state = lib2.load_state().unwrap();
        let (events, rep2) = mudroom_catalog::plan_accept_proposal(
            &mut state,
            &mut clock,
            65_200,
            &prop2,
            &actor,
            ConflictPolicy::Abort,
            &BTreeMap::new(),
        )
        .unwrap();
        lib2.append_events(&events).unwrap();

        // Retry accept_proposal directly without re-opening: must reconcile cleanly & emit 0 dup events!
        let (ev_before, _) = lib2.catalog_store().event_counts().unwrap();
        let retry2 = lib2
            .accept_proposal(&pid2, ConflictPolicy::Abort, &BTreeMap::new())
            .unwrap();
        assert!(retry2.idempotent_replay);
        assert_eq!(retry2.batch_id, rep2.batch_id);
        let (ev_after, _) = lib2.catalog_store().event_counts().unwrap();
        assert_eq!(ev_before, ev_after);

        // Now test open reconciliation when a staged proposal was applied AND undone in library.sqlite
        // while local.sqlite still says Staged.
        let pid3 = ProposalId::from_seed("crash-rec-3-reverted");
        let prop3 = lib2
            .stage_proposal(StagedProposal {
                proposal_id: pid3.clone(),
                title: "Crash after undo".to_owned(),
                actor_id: actor.clone(),
                created_wall_ms: 66_000,
                status: ProposalStatus::Staged,
                source: sample_source(),
                base_revs: BTreeMap::new(),
                ops: vec![ProposedOp::SetRating {
                    asset_id: a1,
                    rating: Rating::new(4).unwrap(),
                }],
                notes: Vec::new(),
            })
            .unwrap();
        let mut state3 = lib2.load_state().unwrap();
        let (evs3, rep3) = mudroom_catalog::plan_accept_proposal(
            &mut state3,
            &mut clock,
            66_100,
            &prop3,
            &actor,
            ConflictPolicy::Abort,
            &BTreeMap::new(),
        )
        .unwrap();
        lib2.append_events(&evs3).unwrap();
        let log3 = lib2.pull_events_since(&BTreeMap::new()).unwrap();
        let (undo_evs3, undo_rep3) = undo_batch(
            &mut state3,
            &log3,
            &mut clock,
            66_200,
            &rep3.batch_id,
            ConflictPolicy::Abort,
        )
        .unwrap();
        undo_batch_id = undo_rep3.undo_batch_id;
        lib2.append_events(&undo_evs3).unwrap();
    }
    let reopened2 = LibraryStore::open(&lib2_path).unwrap();
    let prop3_after = reopened2
        .get_proposal(&ProposalId::from_seed("crash-rec-3-reverted"))
        .unwrap()
        .unwrap();
    assert!(matches!(
        prop3_after.status,
        ProposalStatus::Reverted { undo_batch_id: ref ubid, .. } if ubid == &undo_batch_id
    ));
}

#[test]
fn compute_proposal_diff_is_pure_and_coalesces_same_register_ops() {
    let actor = ActorId::parse("diff-actor").unwrap();
    let mut clock = HlcClock::new(actor.clone(), 70_000);
    let mut state = CatalogState::new("diff-pure").unwrap();
    let a1 = test_asset_id("diff-a1");
    state
        .apply_events(&[CatalogEvent::new(
            clock.tick(70_000),
            CatalogOp::UpsertAsset {
                asset_id: a1,
                byte_len: None,
                format: None,
                pair_key: None,
            },
        )
        .unwrap()])
        .unwrap();

    let mut prop = StagedProposal {
        proposal_id: ProposalId::from_seed("coalesce"),
        title: "Coalesce flags".to_owned(),
        actor_id: actor,
        created_wall_ms: 70_100,
        status: ProposalStatus::Staged,
        source: sample_source(),
        base_revs: BTreeMap::new(),
        ops: vec![
            ProposedOp::SetFlag {
                asset_id: a1,
                flag: Flag::Pick,
            },
            ProposedOp::SetFlag {
                asset_id: a1,
                flag: Flag::Reject,
            },
        ],
        notes: Vec::new(),
    };
    prop.snapshot_missing_base_revs(&state);
    let diff = compute_proposal_diff(&state, &prop);
    assert_eq!(diff.entries.len(), 1);
    assert_eq!(diff.counts.total_ops, 1);
    assert_eq!(diff.counts.picks, 0);
    assert_eq!(diff.counts.rejects, 1);
    assert_eq!(diff.entries[0].after, serde_json::json!("reject"));
}

#[test]
fn r1_p2_regressions_reconcile_applied_to_reverted_validation_force_keep_auto_and_skipped_collection()
 {
    let tmp = TempDir::new().unwrap();
    let lib_path = tmp.path().join("library_p2.sqlite");
    let pid_ext_undo = ProposalId::from_seed("p2-2-ext-undo");
    let a1 = test_asset_id("p2-a1");
    let long_col_name = "c".repeat(600);
    let col_long = CollectionId::parse("col_long_name").unwrap();

    // P2-2 + P2-3: existing empty title `Some("")`, >512 byte collection name, and external undo_batch
    // leaving local.sqlite at Applied until LibraryStore::open reconciles Applied -> Reverted.
    let undo_id: BatchId;
    {
        let actor = ActorId::parse("p2-actor").unwrap();
        let lib = LibraryStore::init(
            &lib_path,
            LibraryInitOptions {
                actor_id: Some(actor.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        let mut clock = HlcClock::new(actor.clone(), 80_000);
        seed_asset(&lib, &mut clock, 80_000, a1, Some(""));
        lib.append_events(&[CatalogEvent::new(
            clock.tick(80_100),
            CatalogOp::UpsertCollection {
                id: col_long.clone(),
                name: long_col_name.clone(),
                parent_id: None,
                role: CollectionRole::Album,
                sort_order: 1,
                smart_query: None,
            },
        )
        .unwrap()])
            .unwrap();

        lib.stage_proposal(StagedProposal {
            proposal_id: pid_ext_undo.clone(),
            title: "Empty prior title + long collection name".to_owned(),
            actor_id: actor,
            created_wall_ms: 80_200,
            status: ProposalStatus::Staged,
            source: sample_source(),
            base_revs: BTreeMap::new(),
            ops: vec![
                ProposedOp::SetTitle {
                    asset_id: a1,
                    title: Some("Updated Title".to_owned()),
                },
                ProposedOp::UpsertCollection {
                    id: col_long.clone(),
                    name: "Short Name".to_owned(),
                    parent_id: None,
                    role: CollectionRole::Album,
                    sort_order: 2,
                    smart_query: None,
                },
            ],
            notes: Vec::new(),
        })
        .unwrap();
        let rep = lib
            .accept_proposal(&pid_ext_undo, ConflictPolicy::Abort, &BTreeMap::new())
            .unwrap();
        assert_eq!(rep.applied_ops, 2);

        // Simulate external undo_batch on library.sqlite (without updating local.sqlite).
        let mut st = lib.load_state().unwrap();
        let log = lib.pull_events_since(&BTreeMap::new()).unwrap();
        let (mut undo_clock, undo_ms) = lib.next_clock().unwrap();
        let (undo_evs, undo_rep) = undo_batch(
            &mut st,
            &log,
            &mut undo_clock,
            undo_ms,
            &rep.batch_id,
            ConflictPolicy::Abort,
        )
        .unwrap();
        undo_id = undo_rep.undo_batch_id;
        lib.append_events(&undo_evs).unwrap();
        assert_eq!(st.get_collection(&col_long).unwrap().name, long_col_name);
        assert!(matches!(
            lib.get_proposal(&pid_ext_undo).unwrap().unwrap().status,
            ProposalStatus::Applied { .. }
        ));
    }
    let reopened = LibraryStore::open(&lib_path).unwrap();
    assert!(matches!(
        reopened.get_proposal(&pid_ext_undo).unwrap().unwrap().status,
        ProposalStatus::Reverted { undo_batch_id: ref ubid, .. } if ubid == &undo_id
    ));

    // P2-4(a): Force undo of `keep_auto: true` SetTypedTag after user wrote a Human override.
    let lib = LibraryStore::open_in_memory().unwrap();
    let actor = lib.actor_id().unwrap();
    let mut clock = HlcClock::new(actor.clone(), 90_000);
    seed_asset(&lib, &mut clock, 90_000, a1, None);
    let k_auto = TagKey::new("pass", "aesthetic").unwrap();
    let pid_auto = ProposalId::from_seed("p2-4a-force-auto");
    lib.stage_proposal(StagedProposal {
        proposal_id: pid_auto.clone(),
        title: "Keep auto tag".to_owned(),
        actor_id: actor.clone(),
        created_wall_ms: 90_100,
        status: ProposalStatus::Staged,
        source: sample_source(),
        base_revs: BTreeMap::new(),
        ops: vec![ProposedOp::SetTypedTag {
            asset_id: a1,
            key: k_auto.clone(),
            value: Some(TagValue::Number {
                value: 0.88,
                unit: None,
            }),
            provenance: TagProvenance::Auto {
                model: "vlm".to_owned(),
                model_version: "1".to_owned(),
                confidence: 0.88,
            },
            keep_auto: true,
        }],
        notes: Vec::new(),
    })
    .unwrap();
    let rep_auto = lib
        .accept_proposal(&pid_auto, ConflictPolicy::Abort, &BTreeMap::new())
        .unwrap();
    // User writes a Human tag on the same key later.
    let (mut post_clock, post_ms) = lib.next_clock().unwrap();
    lib.append_events(&[CatalogEvent::new(
        post_clock.tick(post_ms + 1),
        CatalogOp::SetTypedTag {
            asset_id: a1,
            key: k_auto.clone(),
            value: Some(TagValue::Number {
                value: 0.10,
                unit: None,
            }),
            provenance: TagProvenance::Human { actor_id: actor },
        },
    )
    .unwrap()])
        .unwrap();
    lib.undo_edit_batch(post_ms + 2, &rep_auto.batch_id, ConflictPolicy::Force)
        .unwrap();
    assert!(
        !lib.load_state()
            .unwrap()
            .get_asset(a1)
            .unwrap()
            .metadata
            .typed_tags
            .contains_key(&k_auto)
    );

    // P2-4(b): Skipped UpsertCollection prevents sibling AddCollectionItem from creating collection.
    let col_skip = CollectionId::parse("col_skipped").unwrap();
    let pid_col_skip = ProposalId::from_seed("p2-4b-col-skip");
    let mut base_revs = BTreeMap::new();
    // Inject a stale BaseRev for `col_skip` so `Skip` skips `UpsertCollection`.
    let stale_ts = mudroom_catalog::HlcTimestamp::new(1, 0, ActorId::parse("stale").unwrap());
    base_revs.insert(
        TargetRegisterKey::Collection {
            collection_id: col_skip.clone(),
        },
        BaseRev::Lww(stale_ts),
    );
    lib.stage_proposal(StagedProposal {
        proposal_id: pid_col_skip.clone(),
        title: "Skip collection + stale item".to_owned(),
        actor_id: lib.actor_id().unwrap(),
        created_wall_ms: 91_000,
        status: ProposalStatus::Staged,
        source: sample_source(),
        base_revs,
        ops: vec![
            ProposedOp::UpsertCollection {
                id: col_skip.clone(),
                name: "Should Skip".to_owned(),
                parent_id: None,
                role: CollectionRole::Album,
                sort_order: 1,
                smart_query: None,
            },
            ProposedOp::AddCollectionItem {
                collection_id: col_skip.clone(),
                item: VariantRef {
                    asset_id: a1,
                    variant_id: VariantId::master(),
                },
                order_key: 1.0,
            },
        ],
        notes: Vec::new(),
    })
    .unwrap();
    let rep_skip = lib
        .accept_proposal(&pid_col_skip, ConflictPolicy::Skip, &BTreeMap::new())
        .unwrap();
    assert_eq!(rep_skip.applied_ops, 0);
    assert_eq!(rep_skip.skipped_conflicts.len(), 1);
    assert_eq!(rep_skip.stale_targets.len(), 1);
    assert!(
        lib.load_state()
            .unwrap()
            .get_collection(&col_skip)
            .is_none()
    );
}
