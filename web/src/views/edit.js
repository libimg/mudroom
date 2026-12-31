// @ts-check
import { el, toast } from '../dom.js';
import { INITIAL_EDIT_DELTA } from '../state.js';
import { drawRgbHistogram, renderLoupeDetailView } from '../loupe.js';

/** @type {string | null} */
let activePreviewAssetId = null;
/** @type {string | null} */
let activePreviewUrl = null;
/** @type {number[] | null} */
let activeServerHistogram = null;
/** @type {string | null} */
let heldSpeedKey = null;
/** @type {string | null} */
let speedHudText = null;
/** @type {string} */
let mobileEditTab = 'adjust';

/**
 * Render the Edit View:
 * - Shared Loupe/Compare Display-P3 <canvas> + authoritative /api/edit/preview
 * - Live RGB Histogram + 5 collapsible inspector cards
 * - Bottom filmstrip + 1-to-N batch apply + undo-batch
 * @param {{
 *   store: import('../state.js').AppStore,
 *   bridge: import('../bridge.js').TransportBridge,
 *   refreshCatalog: () => Promise<void>,
 *   rerender: () => void,
 * }} ctx
 * @returns {HTMLElement}
 */
export function renderEditView(ctx) {
  const { store, bridge, refreshCatalog, rerender } = ctx;
  const assets = store.assets || [];
  const active = assets.find((a) => a.asset_id === store.activeAssetId) || assets[0] || null;
  if (active && !store.activeAssetId) store.activeAssetId = active.asset_id;
  if (active && activePreviewAssetId !== active.asset_id) {
    activePreviewAssetId = active.asset_id;
    activePreviewUrl = null;
    activeServerHistogram = null;
    const savedDelta = store.assetDetails[active.asset_id]?.variant_deltas?.[store.editVariant || 'master'];
    store.editDelta = { ...INITIAL_EDIT_DELTA, ...(savedDelta || {}) };
  }

  const histCanvas = /** @type {HTMLCanvasElement} */ (
    el('canvas', { class: 'histogram-canvas', width: '290', height: '76', 'data-testid': 'edit-histogram' })
  );

  const fetchPreview = async () => {
    if (!active) return;
    try {
      const res = await bridge.editPreviewJson({
        asset_id: active.asset_id,
        variant_id: store.editVariant || 'master',
        edit_delta: store.editDelta,
        max_edge_px: 1024,
      });
      if (res.data_b64 && res.content_type) {
        activePreviewUrl = `data:${res.content_type};base64,${res.data_b64}`;
      }
      if (Array.isArray(res.histogram)) {
        activeServerHistogram = res.histogram;
      }
      rerender();
    } catch {
      // Non-fatal fallback to fast client Display-P3 filter preview.
    }
  };

  const makeSlider = (/** @type {string} */ label, /** @type {string} */ key, /** @type {number} */ min, /** @type {number} */ max, /** @type {number} */ step, /** @type {number} */ defVal) => {
    const val = Number(store.editDelta[key] ?? defVal);
    const numSpan = el('span', { class: 'mono', style: { textAlign: 'right' } }, String(val));
    const range = /** @type {HTMLInputElement} */ (
      el('input', {
        type: 'range',
        min: String(min),
        max: String(max),
        step: String(step),
        value: String(val),
        'data-testid': `edit-slider-${key}`,
        onInput: (/** @type {Event} */ e) => {
          const next = Number(/** @type {HTMLInputElement} */ (e.target).value);
          store.editDelta[key] = next;
          numSpan.textContent = String(next);
        },
        onChange: () => {
          fetchPreview();
        },
        onDblClick: () => {
          store.editDelta[key] = defVal;
          fetchPreview();
        },
      })
    );
    return el('div', { class: 'slider-row' }, el('span', null, label), range, numSpan);
  };

  const targetIds = store.getSelectedAssetIds();
  const buildSelector = () =>
    targetIds.length > 0 ? { type: 'assets', asset_ids: targetIds } : { type: 'all' };

  const applyEditPatch = async (/** @type {boolean} */ dryRun = false) => {
    try {
      const patch = {
        ev: { op: 'set', value: Number(store.editDelta.ev_delta || 0) },
        wb_temp_k: { op: 'set', value: Number(store.editDelta.wb_temp_k || 5500) },
        wb_tint: { op: 'set', value: Number(store.editDelta.wb_tint || 0) },
        contrast: { op: 'set', value: Number(store.editDelta.contrast || 0) },
        highlights: { op: 'set', value: Number(store.editDelta.highlights || 0) },
        shadows: { op: 'set', value: Number(store.editDelta.shadows || 0) },
        whites: { op: 'set', value: Number(store.editDelta.whites || 0) },
        blacks: { op: 'set', value: Number(store.editDelta.blacks || 0) },
        clarity: { op: 'set', value: Number(store.editDelta.clarity || 0) },
        vibrance: { op: 'set', value: Number(store.editDelta.vibrance || 0) },
        saturation: { op: 'set', value: Number(store.editDelta.saturation || 0) },
        rotation_deg: { op: 'set', value: Number(store.editDelta.rotation_deg || 0) },
      };
      const res = await bridge.editApply({
        asset_ids: targetIds,
        variant: store.editVariant || 'master',
        patch,
        dry_run: dryRun,
      });
      const bRes = await bridge.listEditBatches();
      store.editBatches = bRes.batches || [];
      await refreshCatalog();
      rerender();
      toast(
        dryRun
          ? `Dry run: ${res.plan?.targets?.length ?? 0} targets`
          : `Applied edit batch (${res.report?.updated ?? targetIds.length} targets)`,
        'ok'
      );
    } catch (err) {
      toast(/** @type {Error} */ (err).message, 'err');
    }
  };

  // Card 1: Light & Color
  const card1 = el(
    'details',
    { class: 'inspector-card', open: true, 'data-testid': 'edit-card-light' },
    el('summary', null, '1. Light & Color', el('button', {
      type: 'button',
      class: 'btn btn-sm',
      'data-testid': 'edit-auto-level-btn',
      onClick: async (/** @type {MouseEvent} */ e) => {
        e.preventDefault();
        try {
          await bridge.editAutoLevel({ asset_ids: targetIds, variant: store.editVariant || 'master', auto_wb: true });
          const bRes = await bridge.listEditBatches();
          store.editBatches = bRes.batches || [];
          await refreshCatalog();
          toast('Auto-Level & WB applied', 'ok');
        } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
      },
    }, 'Auto Level')),
    makeSlider('Exposure', 'ev_delta', -5, 5, 0.05, 0),
    makeSlider('Temp (K)', 'wb_temp_k', 2000, 12000, 50, 5500),
    makeSlider('Tint', 'wb_tint', -100, 100, 1, 0),
    makeSlider('Contrast', 'contrast', -100, 100, 1, 0),
    makeSlider('Highlights', 'highlights', -100, 100, 1, 0),
    makeSlider('Shadows', 'shadows', -100, 100, 1, 0),
    makeSlider('Whites', 'whites', -100, 100, 1, 0),
    makeSlider('Blacks', 'blacks', -100, 100, 1, 0),
    makeSlider('Clarity', 'clarity', -100, 100, 1, 0),
    makeSlider('Vibrance', 'vibrance', -100, 100, 1, 0),
    makeSlider('Saturation', 'saturation', -100, 100, 1, 0)
  );

  // Card 2: Tone Curve
  const pts = store.editDelta.tone_curve || INITIAL_EDIT_DELTA.tone_curve;
  const curveMidY = Number(pts[1]?.y ?? 0.25);
  const card2 = el(
    'details',
    { class: 'inspector-card', 'data-testid': 'edit-card-curve' },
    el('summary', null, '2. Tone Curve'),
    el(
      'div',
      { class: 'slider-row' },
      el('span', null, 'Shadow Lift'),
      el('input', {
        type: 'range',
        min: '0.05',
        max: '0.6',
        step: '0.01',
        value: String(curveMidY),
        onInput: (/** @type {Event} */ e) => {
          const v = Number(/** @type {HTMLInputElement} */ (e.target).value);
          store.editDelta.tone_curve = [
            { x: 0, y: 0 },
            { x: 0.25, y: v },
            { x: 0.75, y: Math.min(0.95, 0.5 + v) },
            { x: 1, y: 1 },
          ];
        },
        onChange: () => fetchPreview(),
      }),
      el('span', { class: 'mono' }, curveMidY.toFixed(2))
    )
  );

  // Card 3: Crop & Straighten
  const card3 = el(
    'details',
    { class: 'inspector-card', 'data-testid': 'edit-card-crop' },
    el('summary', null, '3. Crop & Straighten'),
    makeSlider('Angle (deg)', 'rotation_deg', -45, 45, 0.5, 0),
    el(
      'div',
      { class: 'row', style: { marginTop: '6px' } },
      el('button', {
        type: 'button',
        class: 'btn btn-sm',
        'data-testid': 'edit-crop-apply-btn',
        onClick: async () => {
          if (!active) return;
          try {
            await bridge.editCrop({
              asset_id: active.asset_id,
              variant: store.editVariant || 'master',
              rotation_deg: Number(store.editDelta.rotation_deg || 0),
              auto_crop: true,
            });
            const bRes = await bridge.listEditBatches();
            store.editBatches = bRes.batches || [];
            await refreshCatalog();
            toast('Crop / straighten applied', 'ok');
          } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
        },
      }, 'Apply Crop & Angle')
    )
  );

  // Card 4: Looks & Styles
  const lookInput = /** @type {HTMLInputElement} */ (el('input', { type: 'text', placeholder: 'LookProfile ID (e.g. portra-warm)', 'data-testid': 'edit-look-id-input' }));
  const card4 = el(
    'details',
    { class: 'inspector-card', 'data-testid': 'edit-card-looks' },
    el('summary', null, '4. Looks & Styles'),
    el('label', { class: 'field', style: { marginTop: '6px' } }, 'LookProfile ID', lookInput),
    el(
      'div',
      { class: 'row', style: { marginTop: '6px' } },
      el('button', {
        type: 'button',
        class: 'btn btn-sm',
        'data-testid': 'edit-match-look-btn',
        onClick: async () => {
          if (!active) return;
          try {
            await bridge.editMatchLook({
              hero_asset_id: active.asset_id,
              asset_ids: targetIds,
              variant: store.editVariant || 'master',
              smooth_bursts: true,
            });
            const bRes = await bridge.listEditBatches();
            store.editBatches = bRes.batches || [];
            await refreshCatalog();
            toast('Matched look across selection', 'ok');
          } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
        },
      }, 'Match Look from Hero')
    )
  );

  // Card 5: History & Batch Undo
  const batches = store.editBatches || [];
  const card5 = el(
    'details',
    { class: 'inspector-card', open: true, 'data-testid': 'edit-card-history' },
    el('summary', null, `5. History & Batch Undo (${batches.length})`),
    el(
      'div',
      { class: 'col', style: { marginTop: '6px' } },
      ...(batches.slice(0, 6).map((b) =>
        el(
          'div',
          { class: 'row-between', 'data-testid': `edit-batch-row-${b.batch_id}` },
          el('span', { class: 'mono truncate', title: b.command }, `${b.batch_id} (${b.target_count})`),
          !b.reverted_batch_id
            ? el(
                'button',
                {
                  type: 'button',
                  class: 'btn btn-sm btn-danger',
                  'data-testid': `edit-undo-batch-${b.batch_id}`,
                  onClick: async () => {
                    try {
                      await bridge.editUndoBatch({ batch_id: b.batch_id, conflict_policy: 'skip' });
                      const bRes = await bridge.listEditBatches();
                      store.editBatches = bRes.batches || [];
                      await refreshCatalog();
                      toast(`Undid batch ${b.batch_id}`, 'ok');
                    } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
                  },
                },
                'Undo'
              )
            : el('span', { class: 'badge badge-muted' }, 'Reverted')
        )
      )),
      !batches.length ? el('div', { class: 'muted' }, 'No edit batches recorded yet.') : null
    )
  );

  const loupe = active
    ? renderLoupeDetailView({
        asset: active,
        bridge,
        delta: store.editDelta,
        previewSrcOverride: activePreviewUrl,
        beforeAfter: store.editOverlays.beforeAfter,
        showClipping: store.editOverlays.clipping,
        showCrop: store.editOverlays.crop,
        showFaces: store.editOverlays.faces,
        speedHudText,
        faceRegions: store.assetDetails[active.asset_id]?.face_regions || [],
        onToggleOverlay: (key) => {
          /** @type {any} */ (store.editOverlays)[key] = !/** @type {any} */ (store.editOverlays)[key];
          rerender();
        },
        onImagePainted: (_canvas, img) => {
          drawRgbHistogram(histCanvas, img, activeServerHistogram);
        },
      })
    : el('div', { class: 'card muted' }, 'Open or import photos to edit.');

  // Speed-Edit horizontal drag on loupe
  loupe.addEventListener('pointermove', (e) => {
    if (!heldSpeedKey || e.buttons !== 1) return;
    const map = /** @type {Record<string, [string, number]>} */ ({
      q: ['ev_delta', 0.02],
      w: ['wb_temp_k', 25],
      e: ['wb_tint', 0.5],
      c: ['contrast', 0.5],
      h: ['highlights', 0.5],
      s: ['shadows', 0.5],
      a: ['clarity', 0.5],
      v: ['vibrance', 0.5],
      r: ['rotation_deg', 0.25],
    });
    const hit = map[heldSpeedKey];
    if (!hit) return;
    const [k, step] = hit;
    store.editDelta[k] = Number((Number(store.editDelta[k] || 0) + e.movementX * step).toFixed(2));
    speedHudText = `[${heldSpeedKey.toUpperCase()}] ${k}: ${store.editDelta[k]}`;
    rerender();
  });

  const inspectorPanel = el(
    'aside',
    { class: 'edit-panel' },
    el('div', { class: 'card col' }, el('div', { class: 'card-title' }, 'RGB Histogram'), histCanvas),
    card1,
    card2,
    card3,
    card4,
    card5
  );

  const filmstrip = el(
    'div',
    { class: 'filmstrip', 'data-testid': 'edit-filmstrip' },
    el(
      'div',
      { class: 'row', style: { flexShrink: '0' } },
      el('button', { type: 'button', class: 'btn btn-sm btn-primary', 'data-testid': 'edit-apply-batch-btn', onClick: () => applyEditPatch(false) }, `Apply (${targetIds.length || assets.length})`),
      el('button', { type: 'button', class: 'btn btn-sm', 'data-testid': 'edit-preview-btn', onClick: () => fetchPreview() }, 'Render Preview'),
      el('button', {
        type: 'button',
        class: 'btn btn-sm',
        'data-testid': 'edit-reset-btn',
        onClick: () => {
          store.editDelta = { ...INITIAL_EDIT_DELTA };
          activePreviewUrl = null;
          rerender();
        },
      }, 'Reset')
    ),
    ...assets.slice(0, 60).map((a) => {
      const fImg = el('img', { src: bridge.mediaUrl('thumb', a.asset_id), alt: a.primary_filename || a.short_id, loading: 'lazy' });
      const fFb = el('span', { class: 'muted', style: { fontSize: '10px' }, hidden: true }, 'No preview');
      fImg.addEventListener('error', () => {
        fImg.hidden = true;
        fFb.hidden = false;
      });
      return el(
        'div',
        {
          class: `filmstrip-item ${a.asset_id === active?.asset_id ? 'active' : ''}`,
          onClick: () => {
            store.setSingleSelection(a.asset_id);
            rerender();
          },
        },
        fImg,
        fFb
      );
    })
  );

  if (store.breakpoint === 'mobile') {
    const mobileTabs = el(
      'div',
      { class: 'row' },
      ...['adjust', 'scopes', 'filmstrip', 'history'].map((t) =>
        el('button', { type: 'button', class: `btn btn-sm ${mobileEditTab === t ? 'btn-active' : ''}`, onClick: () => { mobileEditTab = t; rerender(); } }, t.toUpperCase())
      )
    );
    const mobileDrawer =
      mobileEditTab === 'scopes'
        ? el('div', { class: 'card' }, histCanvas)
        : mobileEditTab === 'filmstrip'
          ? filmstrip
          : mobileEditTab === 'history'
            ? card5
            : el('div', { class: 'col' }, card1, card2, card3, card4);
    return el('div', { class: 'edit-workspace', 'data-testid': 'view-edit' }, loupe, mobileTabs, mobileDrawer);
  }

  return el(
    'div',
    { class: 'edit-workspace', 'data-testid': 'view-edit' },
    el('div', { class: 'edit-main' }, loupe, inspectorPanel),
    filmstrip
  );
}

/** @param {string} key @param {boolean} down */
export function setEditHeldKey(key, down) {
  const k = key.toLowerCase();
  if ('qwechsavr'.includes(k)) {
    heldSpeedKey = down ? k : null;
    if (!down) speedHudText = null;
  }
}
