use std::collections::BTreeMap;

use crate::generated::{
    AcceptProposalOptions, AcceptProposalReport, AssetId, AssetSummary, BatchId, BurstGroup,
    BurstGroupOptions, CapabilityLevel, ClusterOptions, ConflictPolicy, ConnectOptions,
    ContactSheetOptions, CullExposure, CullFlag, CullOptions, CullSharpness, CullTelemetry,
    DagDocument, DagRunResult, EditDelta, EditPatch, HeadroomBounds, HostRpcDispatcher,
    HostRpcError, HostRpcErrorCode, HostTransport, ImageHandle, LookDeltaResult,
    LookExtractOptions, LookProfile, ProposalDiff, ProposalDiffItem, ProposalId,
    ProposalListFilter, ProposalStatus, ProposalSummary, ProxyOptions, QueryOptions,
    ResourceBudget, SessionInfo, SheetHandle, SmoothDeltasOptions, SolveLookOptions,
    StageProposalInput, TimeLocationCluster, UndoBatchReport, WorkspaceDocRecord,
    dispatch_host_rpc,
};

/// Deterministic in-process mock host dispatcher for Phase 0 conformance verification.
#[derive(Debug, Default, Clone, Copy)]
pub struct MockHostDispatcher;

/// In-process [`HostTransport`] backed by [`MockHostDispatcher`].
#[derive(Debug, Default, Clone, Copy)]
pub struct InProcessTransport {
    dispatcher: MockHostDispatcher,
}

impl InProcessTransport {
    /// Creates a new in-process transport backed by `MockHostDispatcher`.
    pub const fn new() -> Self {
        Self {
            dispatcher: MockHostDispatcher,
        }
    }
}

impl HostTransport for InProcessTransport {
    fn call(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, HostRpcError> {
        dispatch_host_rpc(&self.dispatcher, method, params)
    }
}

fn check_not_found(id: &str, kind: &str) -> Result<(), HostRpcError> {
    if id.starts_with("missing_") || id.starts_with("missing:") {
        return Err(HostRpcError::new(
            HostRpcErrorCode::NotFound,
            format!("{kind} '{id}' not found"),
        ));
    }
    Ok(())
}

fn check_denied(id: &str, op: &str) -> Result<(), HostRpcError> {
    if id.starts_with("denied_") || id == "denied" {
        return Err(HostRpcError::new(
            HostRpcErrorCode::CapabilityDenied,
            format!("capability denied for {op} on '{id}'"),
        ));
    }
    Ok(())
}

fn check_conflict(id: &str, op: &str) -> Result<(), HostRpcError> {
    if id.starts_with("conflict_") {
        return Err(HostRpcError::new(
            HostRpcErrorCode::Conflict,
            format!("conflict detected during {op} on '{id}'"),
        ));
    }
    Ok(())
}

fn check_budget(budget: Option<&ResourceBudget>, id_hint: &str) -> Result<(), HostRpcError> {
    if id_hint.starts_with("oversized_") {
        return Err(HostRpcError::new(
            HostRpcErrorCode::BudgetExceeded,
            format!("resource budget exceeded for '{id_hint}'"),
        ));
    }
    if let Some(b) = budget
        && (b.max_bytes == Some(1) || b.max_pixels == Some(1) || b.max_wall_ms == Some(1))
    {
        return Err(HostRpcError::new(
            HostRpcErrorCode::BudgetExceeded,
            "requested resource budget is below minimum required allocation",
        ));
    }
    Ok(())
}

impl HostRpcDispatcher for MockHostDispatcher {
    fn mud_connect(&self, options: Option<ConnectOptions>) -> Result<SessionInfo, HostRpcError> {
        let capability = options
            .as_ref()
            .and_then(|o| o.capability)
            .unwrap_or(CapabilityLevel::StageOnly);
        if let Some(lib_path) = options.as_ref().and_then(|o| o.library_path.as_deref()) {
            if lib_path.trim().is_empty() {
                return Err(HostRpcError::new(
                    HostRpcErrorCode::InvalidArgument,
                    "library_path must not be empty",
                ));
            }
            check_denied(lib_path, "mud.connect")?;
        }
        Ok(SessionInfo {
            session_id: "sess_0001".to_string(),
            library_id: "lib_default".to_string(),
            capability,
            protocol_version: 1,
        })
    }

    fn mud_query(
        &self,
        query: String,
        options: Option<QueryOptions>,
    ) -> Result<Vec<AssetSummary>, HostRpcError> {
        if query.trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "query must not be empty",
            ));
        }
        check_not_found(&query, "query scope")?;
        if options.as_ref().and_then(|o| o.limit) == Some(0) {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "query limit must be >= 1",
            ));
        }
        let mut items = vec![
            AssetSummary {
                id: AssetId::from("asset_01"),
                filename: "DSC0001.ARW".to_string(),
                capture_time_ms: 1_798_785_600_000,
                pixel_width: 7008,
                pixel_height: 4672,
                rating: 4,
                flag: CullFlag::Pick,
            },
            AssetSummary {
                id: AssetId::from("asset_02"),
                filename: "DSC0002.ARW".to_string(),
                capture_time_ms: 1_798_785_600_450,
                pixel_width: 7008,
                pixel_height: 4672,
                rating: 0,
                flag: CullFlag::None,
            },
        ];
        if let Some(limit) = options.and_then(|o| o.limit) {
            items.truncate(limit as usize);
        }
        Ok(items)
    }

    fn mud_group_bursts(
        &self,
        asset_ids: Vec<AssetId>,
        telemetry: BTreeMap<AssetId, CullTelemetry>,
        options: Option<BurstGroupOptions>,
    ) -> Result<Vec<BurstGroup>, HostRpcError> {
        if asset_ids.is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "asset_ids must not be empty",
            ));
        }
        if options.as_ref().and_then(|o| o.window_ms) == Some(0) {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "window_ms must be >= 1",
            ));
        }
        for id in &asset_ids {
            check_not_found(id.as_ref(), "asset")?;
            if !telemetry.contains_key(id) {
                return Err(HostRpcError::new(
                    HostRpcErrorCode::NotFound,
                    format!("telemetry missing for asset '{id}'"),
                ));
            }
        }
        let anchor = asset_ids[0].clone();
        Ok(vec![BurstGroup {
            burst_id: "burst_001".to_string(),
            asset_ids,
            anchor_asset_id: anchor,
        }])
    }

    fn mud_cluster_by_time_and_location(
        &self,
        asset_ids: Vec<AssetId>,
        options: Option<ClusterOptions>,
    ) -> Result<Vec<TimeLocationCluster>, HostRpcError> {
        if asset_ids.is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "asset_ids must not be empty",
            ));
        }
        if let Some(gap) = options.as_ref().and_then(|o| o.gap_hours)
            && gap <= 0.0
        {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "gap_hours must be > 0",
            ));
        }
        for id in &asset_ids {
            check_not_found(id.as_ref(), "asset")?;
        }
        Ok(vec![TimeLocationCluster {
            cluster_id: "cluster_001".to_string(),
            asset_ids,
            start_ms: 1_798_785_600_000,
            end_ms: 1_798_786_200_000,
        }])
    }

    fn mud_resolve_edit_patch(
        &self,
        delta: EditDelta,
        patch: EditPatch,
    ) -> Result<EditPatch, HostRpcError> {
        if patch.variant_id.trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "patch.variant_id must not be empty",
            ));
        }
        let merged = EditDelta {
            exposure_ev: Some(
                patch.delta.exposure_ev.unwrap_or(0.0) + delta.exposure_ev.unwrap_or(0.0),
            ),
            contrast: patch.delta.contrast.or(delta.contrast),
            highlights: patch.delta.highlights.or(delta.highlights),
            shadows: patch.delta.shadows.or(delta.shadows),
            temperature_k: patch.delta.temperature_k.or(delta.temperature_k),
            tint: patch.delta.tint.or(delta.tint),
            saturation: patch.delta.saturation.or(delta.saturation),
            params: patch.delta.params.or(delta.params),
        };
        Ok(EditPatch {
            variant_id: patch.variant_id,
            delta: merged,
            notes: patch.notes,
        })
    }

    fn mud_workspace_docs_get(
        &self,
        namespace: String,
        doc_id: String,
    ) -> Result<WorkspaceDocRecord, HostRpcError> {
        if namespace.trim().is_empty() || doc_id.trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "namespace and doc_id must not be empty",
            ));
        }
        check_not_found(&doc_id, "workspace doc")?;
        Ok(WorkspaceDocRecord {
            namespace,
            doc_id,
            version: 1,
            payload: serde_json::json!({ "status": "ok" }),
            updated_at_ms: 1_798_785_600_000,
        })
    }

    fn mud_workspace_docs_upsert(
        &self,
        namespace: String,
        doc_id: String,
        payload: serde_json::Value,
    ) -> Result<WorkspaceDocRecord, HostRpcError> {
        if namespace.trim().is_empty() || doc_id.trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "namespace and doc_id must not be empty",
            ));
        }
        check_denied(&namespace, "mud.workspace_docs_upsert")?;
        check_conflict(&doc_id, "mud.workspace_docs_upsert")?;
        Ok(WorkspaceDocRecord {
            namespace,
            doc_id,
            version: 2,
            payload,
            updated_at_ms: 1_798_785_601_000,
        })
    }

    fn img_render_proxy(
        &self,
        asset_id: AssetId,
        options: Option<ProxyOptions>,
    ) -> Result<ImageHandle, HostRpcError> {
        if asset_id.as_ref().trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "asset_id must not be empty",
            ));
        }
        check_not_found(asset_id.as_ref(), "asset")?;
        check_budget(None, asset_id.as_ref())?;
        if options.as_ref().and_then(|o| o.max_edge) == Some(0) {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "max_edge must be >= 1",
            ));
        }
        if options
            .as_ref()
            .and_then(|o| o.max_edge)
            .is_some_and(|e| e > 16384)
        {
            return Err(HostRpcError::new(
                HostRpcErrorCode::BudgetExceeded,
                "max_edge exceeds host proxy ceiling (16384)",
            ));
        }
        Ok(ImageHandle::from(format!("img_{}", asset_id.as_ref())))
    }

    fn img_cull_telemetry(
        &self,
        image: ImageHandle,
        options: Option<CullOptions>,
        budget: Option<ResourceBudget>,
    ) -> Result<CullTelemetry, HostRpcError> {
        if image.as_ref().trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "image handle must not be empty",
            ));
        }
        check_not_found(image.as_ref(), "image handle")?;
        check_budget(budget.as_ref(), image.as_ref())?;
        if options.as_ref().and_then(|o| o.max_edge) == Some(0) {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "max_edge must be >= 1",
            ));
        }
        Ok(CullTelemetry {
            sharpness: CullSharpness {
                global_laplacian_var: 0.42,
                center_laplacian_var: 0.85,
            },
            exposure: CullExposure {
                clipped_highlight_any_pct: 1.5,
                crushed_shadow_pct: 0.5,
                mean_luma: 0.48,
            },
            phash_hex: "0011223344556677".to_string(),
            dhash_hex: "8899aabbccddeeff".to_string(),
        })
    }

    fn img_cull_telemetry_batch(
        &self,
        asset_ids: Vec<AssetId>,
        options: Option<CullOptions>,
    ) -> Result<BTreeMap<AssetId, CullTelemetry>, HostRpcError> {
        if asset_ids.is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "asset_ids must not be empty",
            ));
        }
        if options.as_ref().and_then(|o| o.max_edge) == Some(0) {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "max_edge must be >= 1",
            ));
        }
        let mut map = BTreeMap::new();
        for (idx, aid) in asset_ids.into_iter().enumerate() {
            check_not_found(aid.as_ref(), "asset")?;
            check_budget(None, aid.as_ref())?;
            let score = 0.75 + (idx as f64) * 0.05;
            map.insert(
                aid,
                CullTelemetry {
                    sharpness: CullSharpness {
                        global_laplacian_var: 0.4,
                        center_laplacian_var: score,
                    },
                    exposure: CullExposure {
                        clipped_highlight_any_pct: 1.0,
                        crushed_shadow_pct: 0.25,
                        mean_luma: 0.5,
                    },
                    phash_hex: "0011223344556677".to_string(),
                    dhash_hex: "8899aabbccddeeff".to_string(),
                },
            );
        }
        Ok(map)
    }

    fn img_compose_contact_sheet(
        &self,
        asset_ids: Vec<AssetId>,
        options: Option<ContactSheetOptions>,
    ) -> Result<SheetHandle, HostRpcError> {
        if asset_ids.is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "asset_ids must not be empty",
            ));
        }
        if options.as_ref().and_then(|o| o.cols) == Some(0) {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "cols must be >= 1",
            ));
        }
        if options
            .as_ref()
            .and_then(|o| o.cell_px)
            .is_some_and(|c| c > 4096)
        {
            return Err(HostRpcError::new(
                HostRpcErrorCode::BudgetExceeded,
                "cell_px exceeds host contact sheet ceiling (4096)",
            ));
        }
        for aid in &asset_ids {
            check_not_found(aid.as_ref(), "asset")?;
            check_budget(None, aid.as_ref())?;
        }
        Ok(SheetHandle::from(format!("sheet_{}", asset_ids.len())))
    }

    fn img_extract_look_profile(
        &self,
        image: ImageHandle,
        options: Option<LookExtractOptions>,
    ) -> Result<LookProfile, HostRpcError> {
        if image.as_ref().trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "image handle must not be empty",
            ));
        }
        check_not_found(image.as_ref(), "image handle")?;
        check_budget(None, image.as_ref())?;
        if options.as_ref().and_then(|o| o.sample_count) == Some(0) {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "sample_count must be >= 1",
            ));
        }
        Ok(LookProfile {
            profile_id: format!("look_{}", image.as_ref()),
            mean_luma: 0.45,
            contrast_ratio: 1.25,
            warmth_bias: 0.1,
            saturation_mean: 0.6,
        })
    }

    fn img_solve_look_batch(
        &self,
        target_profile: LookProfile,
        asset_ids: Vec<AssetId>,
        options: Option<SolveLookOptions>,
    ) -> Result<Vec<LookDeltaResult>, HostRpcError> {
        if asset_ids.is_empty() || target_profile.profile_id.trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "target_profile.profile_id and asset_ids must not be empty",
            ));
        }
        let strength = options.as_ref().and_then(|o| o.strength).unwrap_or(1.0);
        if !(0.0..=2.0).contains(&strength) {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "strength must be in 0.0..=2.0",
            ));
        }
        let mut out = Vec::with_capacity(asset_ids.len());
        for aid in asset_ids {
            check_not_found(aid.as_ref(), "asset")?;
            check_budget(None, aid.as_ref())?;
            out.push(LookDeltaResult {
                asset_id: aid,
                delta: EditDelta {
                    exposure_ev: Some(0.25 * strength),
                    contrast: Some(0.1 * strength),
                    highlights: None,
                    shadows: None,
                    temperature_k: Some(5500.0),
                    tint: None,
                    saturation: None,
                    params: None,
                },
                residual_distance: 0.02,
            });
        }
        Ok(out)
    }

    fn img_smooth_edit_deltas(
        &self,
        deltas: Vec<EditDelta>,
        options: Option<SmoothDeltasOptions>,
    ) -> Result<Vec<EditDelta>, HostRpcError> {
        if deltas.is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "deltas must not be empty",
            ));
        }
        let damping = options.as_ref().and_then(|o| o.damping).unwrap_or(0.5);
        if !(0.0..=1.0).contains(&damping) {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "damping must be in 0.0..=1.0",
            ));
        }
        Ok(deltas
            .into_iter()
            .map(|mut d| {
                if let Some(ev) = d.exposure_ev {
                    d.exposure_ev = Some(ev * damping);
                }
                d
            })
            .collect())
    }

    fn img_look_distance(&self, a: LookProfile, b: LookProfile) -> Result<f64, HostRpcError> {
        if a.contrast_ratio <= 0.0 || b.contrast_ratio <= 0.0 {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "contrast_ratio must be > 0",
            ));
        }
        let dl = a.mean_luma - b.mean_luma;
        let dc = a.contrast_ratio - b.contrast_ratio;
        let dw = a.warmth_bias - b.warmth_bias;
        let ds = a.saturation_mean - b.saturation_mean;
        Ok((dl * dl + dc * dc + dw * dw + ds * ds).sqrt())
    }

    fn img_clamp_safe_headroom(
        &self,
        mut delta: EditDelta,
        bounds: Option<HeadroomBounds>,
    ) -> Result<EditDelta, HostRpcError> {
        let min_ev = bounds
            .as_ref()
            .and_then(|b| b.min_exposure_ev)
            .unwrap_or(-2.0);
        let max_ev = bounds
            .as_ref()
            .and_then(|b| b.max_exposure_ev)
            .unwrap_or(2.0);
        if min_ev > max_ev {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "min_exposure_ev must be <= max_exposure_ev",
            ));
        }
        let max_c = bounds.as_ref().and_then(|b| b.max_contrast).unwrap_or(1.0);
        if let Some(ev) = delta.exposure_ev {
            delta.exposure_ev = Some(ev.clamp(min_ev, max_ev));
        }
        if let Some(c) = delta.contrast {
            delta.contrast = Some(c.clamp(-max_c, max_c));
        }
        Ok(delta)
    }

    fn img_run_dag(
        &self,
        dag: DagDocument,
        inputs: BTreeMap<String, ImageHandle>,
        budget: Option<ResourceBudget>,
    ) -> Result<DagRunResult, HostRpcError> {
        if dag.nodes.is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "dag.nodes must not be empty",
            ));
        }
        check_budget(budget.as_ref(), "")?;
        for handle in inputs.values() {
            check_not_found(handle.as_ref(), "input image handle")?;
            check_budget(None, handle.as_ref())?;
        }
        let mut outputs = BTreeMap::new();
        for node in &dag.nodes {
            outputs.insert(
                node.id.clone(),
                ImageHandle::from(format!("dag_out_{}", node.id)),
            );
        }
        Ok(DagRunResult {
            outputs,
            elapsed_ms: 4,
        })
    }

    fn img_release_handle(&self, handle_id: String) -> Result<bool, HostRpcError> {
        if handle_id.trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "handle_id must not be empty",
            ));
        }
        check_not_found(&handle_id, "handle")?;
        Ok(true)
    }

    fn proposals_stage(&self, input: StageProposalInput) -> Result<ProposalSummary, HostRpcError> {
        if input.title.trim().is_empty() || input.ops.is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "proposal title and ops must not be empty",
            ));
        }
        check_denied(&input.title, "proposals.stage")?;
        check_conflict(&input.title, "proposals.stage")?;
        Ok(ProposalSummary {
            proposal_id: ProposalId::from("prop_0001"),
            title: input.title,
            status: ProposalStatus::Staged,
            op_count: input.ops.len() as u32,
            created_at_ms: 1_798_785_602_000,
        })
    }

    fn proposals_list(
        &self,
        filter: Option<ProposalListFilter>,
    ) -> Result<Vec<ProposalSummary>, HostRpcError> {
        if filter.as_ref().and_then(|f| f.limit) == Some(0) {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "limit must be >= 1",
            ));
        }
        let want_status = filter.as_ref().and_then(|f| f.status);
        let mut items = vec![ProposalSummary {
            proposal_id: ProposalId::from("prop_0001"),
            title: "Cull batch".to_string(),
            status: ProposalStatus::Staged,
            op_count: 2,
            created_at_ms: 1_798_785_602_000,
        }];
        if let Some(st) = want_status {
            items.retain(|p| p.status == st);
        }
        Ok(items)
    }

    fn proposals_diff(&self, proposal_id: ProposalId) -> Result<ProposalDiff, HostRpcError> {
        if proposal_id.as_ref().trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "proposal_id must not be empty",
            ));
        }
        check_not_found(proposal_id.as_ref(), "proposal")?;
        Ok(ProposalDiff {
            proposal_id,
            title: "Cull batch".to_string(),
            items: vec![ProposalDiffItem {
                asset_id: Some(AssetId::from("asset_01")),
                register_key: "cull|flag".to_string(),
                before: serde_json::json!("none"),
                after: serde_json::json!("pick"),
                has_conflict: false,
            }],
            conflict_count: 0,
        })
    }

    fn proposals_accept(
        &self,
        proposal_id: ProposalId,
        options: Option<AcceptProposalOptions>,
    ) -> Result<AcceptProposalReport, HostRpcError> {
        if proposal_id.as_ref().trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "proposal_id must not be empty",
            ));
        }
        check_not_found(proposal_id.as_ref(), "proposal")?;
        check_denied(proposal_id.as_ref(), "proposals.accept")?;
        let policy = options
            .as_ref()
            .and_then(|o| o.conflict_policy)
            .unwrap_or(ConflictPolicy::Abort);
        if policy == ConflictPolicy::Abort {
            check_conflict(proposal_id.as_ref(), "proposals.accept")?;
        }
        Ok(AcceptProposalReport {
            proposal_id,
            batch_id: BatchId::from("batch_0001"),
            applied_count: 2,
            skipped_count: 0,
            conflict_count: 0,
        })
    }

    fn proposals_discard(&self, proposal_id: ProposalId) -> Result<ProposalSummary, HostRpcError> {
        if proposal_id.as_ref().trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "proposal_id must not be empty",
            ));
        }
        check_not_found(proposal_id.as_ref(), "proposal")?;
        check_denied(proposal_id.as_ref(), "proposals.discard")?;
        Ok(ProposalSummary {
            proposal_id,
            title: "Cull batch".to_string(),
            status: ProposalStatus::Discarded,
            op_count: 2,
            created_at_ms: 1_798_785_602_000,
        })
    }

    fn edit_undo_batch(
        &self,
        batch_id: BatchId,
        conflict_policy: Option<ConflictPolicy>,
    ) -> Result<UndoBatchReport, HostRpcError> {
        if batch_id.as_ref().trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "batch_id must not be empty",
            ));
        }
        check_not_found(batch_id.as_ref(), "batch")?;
        check_denied(batch_id.as_ref(), "edit.undo_batch")?;
        if conflict_policy.unwrap_or(ConflictPolicy::Abort) == ConflictPolicy::Abort {
            check_conflict(batch_id.as_ref(), "edit.undo_batch")?;
        }
        Ok(UndoBatchReport {
            reverted_batch_id: batch_id,
            undo_batch_id: BatchId::from("batch_undo_0001"),
            restored_variants: 2,
            removed_variants: 0,
            restored_fields: 1,
            conflict_count: 0,
            skipped_count: 0,
        })
    }
}
