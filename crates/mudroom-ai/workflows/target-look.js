(async () => {
  const input = globalThis.__mudWorkflowInput || {};
  const query = typeof input.query === "string" && input.query.trim() ? input.query : "all";
  const strength = typeof input.strength === "number" ? input.strength : 1.0;
  const outlierDistanceThreshold =
    typeof input.outlier_distance_threshold === "number"
      ? input.outlier_distance_threshold
      : 0.25;
  const outlierExposureThreshold =
    typeof input.outlier_exposure_threshold === "number"
      ? input.outlier_exposure_threshold
      : 1.25;
  const variantId = typeof input.variant_id === "string" ? input.variant_id : "target_look";

  const assets = await mud.query(query, { limit: input.limit ?? 100 });
  if (!Array.isArray(assets) || assets.length === 0) {
    return {
      proposal: null,
      ref_asset_id: null,
      target_count: 0,
      outliers_asked: 0,
      abstained_outliers: 0,
      ops: [],
    };
  }

  const assetById = Object.create(null);
  for (const a of assets) {
    assetById[a.id] = a;
  }

  const refAssetId =
    typeof input.ref_asset_id === "string" && input.ref_asset_id.trim()
      ? input.ref_asset_id
      : assets[0].id;
  let targetIds = assets.map((a) => a.id).filter((id) => id !== refAssetId);
  if (targetIds.length === 0) {
    targetIds = [refAssetId];
  }

  const refHandle = await img.renderProxy(refAssetId, { max_edge: 512 });
  let targetProfile;
  try {
    targetProfile = await img.extractLookProfile(refHandle, { max_edge: 512 });
  } finally {
    await img.releaseHandle(refHandle);
  }

  const solved = await img.solveLookBatch(targetProfile, targetIds, {
    strength,
    preserve_wb: input.preserve_wb ?? true,
  });
  const smoothed = await img.smoothEditDeltas(
    solved.map((item) => item.delta),
    { window_size: input.window_size ?? 3, damping: input.damping ?? 0.7 }
  );

  const ops = [];
  let outliersAsked = 0;
  let abstainedOutliers = 0;

  for (let i = 0; i < solved.length; i += 1) {
    const item = solved[i];
    let delta = { ...(smoothed[i] || item.delta) };
    const isOutlier =
      item.residual_distance > outlierDistanceThreshold ||
      Math.abs(delta.exposure_ev ?? 0) > outlierExposureThreshold;

    if (isOutlier) {
      outliersAsked += 1;
      let sheetHandle = null;
      let refineRes;
      try {
        try {
          sheetHandle = await img.composeContactSheet([refAssetId, item.asset_id], {
            cols: 2,
            cell_px: 256,
          });
        } catch (_err) {
          sheetHandle = null;
        }
        refineRes = await ask({
          prompt:
            "Refine this outlier look-match delta with a conservative refine_scale (0.25..1.5) and optional exposure_bias_ev (-1.0..1.0).",
          media: sheetHandle ? [sheetHandle] : [],
          media_blake3s: [refAssetId, item.asset_id],
          context: {
            asset_id: item.asset_id,
            residual_distance: item.residual_distance,
            proposed_delta: delta,
            target_profile_id: targetProfile.profile_id,
          },
          untrusted_metadata: {
            filename: assetById[item.asset_id]?.filename ?? "",
          },
          output_schema: {
            type: "object",
            required: ["refine_scale", "exposure_bias_ev"],
            additionalProperties: false,
            properties: {
              refine_scale: { type: "number", minimum: 0.25, maximum: 1.5 },
              exposure_bias_ev: { type: "number", minimum: -1.0, maximum: 1.0 },
            },
          },
          fixture_key: `target_look_outlier:${item.asset_id}`,
        });
      } finally {
        if (sheetHandle) {
          try {
            await img.releaseHandle(sheetHandle);
          } catch (_err) {
            // Ignore cleanup failure on session teardown.
          }
        }
      }

      if (!refineRes.abstained && refineRes.value) {
        const scale = refineRes.value.refine_scale;
        const bias = refineRes.value.exposure_bias_ev;
        if (typeof delta.exposure_ev === "number") {
          delta.exposure_ev = delta.exposure_ev * scale + bias;
        } else {
          delta.exposure_ev = bias;
        }
        if (typeof delta.contrast === "number") {
          delta.contrast = delta.contrast * scale;
        }
      } else {
        abstainedOutliers += 1;
      }
    }

    const safeDelta = await img.clampSafeHeadroom(
      delta,
      input.bounds ?? { min_exposure_ev: -2.0, max_exposure_ev: 2.0, max_contrast: 1.0 }
    );

    ops.push({
      asset_id: item.asset_id,
      op_kind: "upsert_variant",
      value: {
        op: "upsert_variant",
        asset_id: item.asset_id,
        variant_id: variantId,
        delta: safeDelta,
      },
    });
  }

  let proposal = null;
  if (ops.length > 0) {
    proposal = await proposals.stage({
      title: input.title ?? `Target look match (${ops.length} asset(s) from ${refAssetId})`,
      ops,
      source_workflow: "target-look",
    });
  }

  return {
    proposal,
    ref_asset_id: refAssetId,
    target_count: solved.length,
    outliers_asked: outliersAsked,
    abstained_outliers: abstainedOutliers,
    ops,
  };
})();
