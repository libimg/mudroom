(async () => {
  const input = globalThis.__mudWorkflowInput || {};
  const query = typeof input.query === "string" && input.query.trim() ? input.query : "all";
  const sharpnessMin = typeof input.sharpness_min === "number" ? input.sharpness_min : 0.35;
  const highlightClipMax =
    typeof input.highlight_clip_max_pct === "number" ? input.highlight_clip_max_pct : 8.0;
  const shadowCrushMax =
    typeof input.shadow_crush_max_pct === "number" ? input.shadow_crush_max_pct : 15.0;
  const tieDelta = typeof input.tie_delta === "number" ? input.tie_delta : 0.15;
  const burstWindowMs = typeof input.burst_window_ms === "number" ? input.burst_window_ms : 2000;

  const assets = await mud.query(query, { limit: input.limit ?? 100 });
  if (!Array.isArray(assets) || assets.length === 0) {
    return {
      proposal: null,
      picks: [],
      rejects: [],
      ties_asked: 0,
      abstained_ties: 0,
      burst_count: 0,
    };
  }

  const assetById = Object.create(null);
  const assetIds = [];
  for (const a of assets) {
    assetById[a.id] = a;
    assetIds.push(a.id);
  }

  const telemetry = await img.cullTelemetryBatch(assetIds, { max_edge: 512 });
  const onlineIds = assetIds.filter((id) => Boolean(telemetry[id]));
  if (onlineIds.length === 0) {
    return {
      proposal: null,
      picks: [],
      rejects: [],
      ties_asked: 0,
      abstained_ties: 0,
      burst_count: 0,
    };
  }
  const bursts = await mud.groupBursts(onlineIds, telemetry, { window_ms: burstWindowMs });

  const picks = [];
  const rejects = [];
  const ops = [];
  let tiesAsked = 0;
  let abstainedTies = 0;

  for (const burst of bursts) {
    const candidates = [];
    for (const id of burst.asset_ids) {
      const tel = telemetry[id];
      if (!tel) continue;
      const blurry = tel.sharpness.center_laplacian_var < sharpnessMin;
      const clipped =
        tel.exposure.clipped_highlight_any_pct > highlightClipMax ||
        tel.exposure.crushed_shadow_pct > shadowCrushMax;
      const score =
        tel.sharpness.center_laplacian_var * 0.7 +
        tel.sharpness.global_laplacian_var * 0.3 -
        (tel.exposure.clipped_highlight_any_pct * 0.02 +
          tel.exposure.crushed_shadow_pct * 0.01);
      candidates.push({ id, tel, blurry, clipped, score });
    }

    if (candidates.length === 0) continue;

    candidates.sort((a, b) => b.score - a.score);
    const clean = candidates.filter((c) => !c.blurry && !c.clipped);
    const rejectedInBurst = candidates.filter((c) => c.blurry || c.clipped);

    for (const bad of rejectedInBurst) {
      if (clean.length > 0 || bad.id !== candidates[0].id) {
        rejects.push(bad.id);
        ops.push({
          asset_id: bad.id,
          op_kind: "set_flag",
          value: { op: "set_flag", asset_id: bad.id, flag: "reject" },
        });
      }
    }

    const pool = clean.length > 0 ? clean : [candidates[0]];
    let winnerId = pool[0].id;
    let skippedTie = false;

    if (pool.length >= 2 && pool[0].score - pool[1].score <= tieDelta) {
      tiesAsked += 1;
      const topTwo = [pool[0], pool[1]];
      let sheetHandle = null;
      let tieRes;
      try {
        try {
          sheetHandle = await img.composeContactSheet(
            topTwo.map((c) => c.id),
            { cols: 2, cell_px: 256 }
          );
        } catch (_err) {
          sheetHandle = null;
        }
        tieRes = await ask({
          prompt:
            "Compare these two burst frames and pick the sharper, better-composed winner_asset_id.",
          media: sheetHandle ? [sheetHandle] : [],
          media_blake3s: topTwo.map((c) => c.id),
          context: {
            burst_id: burst.burst_id,
            candidates: topTwo.map((c) => ({
              asset_id: c.id,
              score: Number(c.score.toFixed(4)),
              center_sharpness: c.tel.sharpness.center_laplacian_var,
              clipped_highlight_pct: c.tel.exposure.clipped_highlight_any_pct,
            })),
          },
          untrusted_metadata: {
            filenames: topTwo.map((c) => assetById[c.id]?.filename ?? ""),
          },
          output_schema: {
            type: "object",
            required: ["winner_asset_id", "confidence"],
            additionalProperties: false,
            properties: {
              winner_asset_id: { type: "string", enum: topTwo.map((c) => c.id) },
              confidence: { type: "number", minimum: 0.0, maximum: 1.0 },
            },
          },
          fixture_key: `burst_tie:${burst.burst_id}`,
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

      if (!tieRes.abstained && tieRes.value && typeof tieRes.value.winner_asset_id === "string") {
        winnerId = tieRes.value.winner_asset_id;
      } else {
        abstainedTies += 1;
        // Graceful abstain fallback: keep sharpest candidate as pick without rejecting runner-up.
        skippedTie = true;
      }
    }

    picks.push(winnerId);
    ops.push({
      asset_id: winnerId,
      op_kind: "set_flag",
      value: { op: "set_flag", asset_id: winnerId, flag: "pick" },
    });

    for (const c of pool) {
      if (c.id === winnerId) continue;
      if (skippedTie && c.id === pool[1]?.id) continue;
      rejects.push(c.id);
      ops.push({
        asset_id: c.id,
        op_kind: "set_flag",
        value: { op: "set_flag", asset_id: c.id, flag: "reject" },
      });
    }
  }

  let proposal = null;
  if (ops.length > 0) {
    proposal = await proposals.stage({
      title: input.title ?? `Burst cull (${picks.length} pick(s), ${rejects.length} reject(s))`,
      ops,
      source_workflow: "burst-cull",
    });
  }

  return {
    proposal,
    picks,
    rejects,
    ties_asked: tiesAsked,
    abstained_ties: abstainedTies,
    burst_count: bursts.length,
  };
})();
