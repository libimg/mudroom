// @ts-check
import { beginWorking, el, toast } from '../dom.js';
import { icon } from '../icons.js';
import { INITIAL_EDIT_DELTA } from '../state.js';
import { drawRgbHistogram, renderLoupeDetailView } from '../loupe.js';

/** @type {string | null} */
let activePreviewAssetId = null;
/** @type {string | null} */
let activePreviewUrl = null;
/** @type {number[] | null} */
let activeServerHistogram = null;
/** @type {{ ev_delta: number, contrast: number, saturation: number }} */
let bakedCanvasDelta = { ev_delta: 0, contrast: 0, saturation: 0 };
/** @type {{ ev_delta: number, contrast: number, saturation: number }} */
let serverPreviewDelta = { ev_delta: 0, contrast: 0, saturation: 0 };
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
    bakedCanvasDelta = {
      ev_delta: Number(store.editDelta.ev_delta || 0),
      contrast: Number(store.editDelta.contrast || 0),
      saturation: Number(store.editDelta.saturation || 0),
    };
    serverPreviewDelta = { ev_delta: 0, contrast: 0, saturation: 0 };
  }

  const histCanvas = /** @type {HTMLCanvasElement} */ (
    el('canvas', { class: 'histogram-canvas', width: '290', height: '76', 'data-testid': 'edit-histogram' })
  );

  const fetchPreview = async (/** @type {boolean} */ showWorking = true) => {
    if (!active) return;
    const reqDelta = {
      ev_delta: Number(store.editDelta.ev_delta || 0),
      contrast: Number(store.editDelta.contrast || 0),
      saturation: Number(store.editDelta.saturation || 0),
    };
    const w = showWorking ? beginWorking('Rendering Display-P3 preview...') : null;
    try {
      const res = await bridge.editPreviewJson({
        asset_id: active.asset_id,
        variant_id: store.editVariant || 'master',
        edit_delta: store.editDelta,
        max_edge_px: 1024,
      });
      if (res.data_b64 && res.content_type) {
        activePreviewUrl = `data:${res.content_type};base64,${res.data_b64}`;
        serverPreviewDelta = reqDelta;
        bakedCanvasDelta = reqDelta;
      }
      if (Array.isArray(res.histogram)) {
        activeServerHistogram = res.histogram;
      }
      if (w) w.done('Preview rendered', 'ok');
      rerender();
    } catch {
      if (w) w.done('Using instant client preview', 'info');
    }
  };

  const previewClientFilter = () => {
    const canvas = /** @type {HTMLCanvasElement | null} */ (document.querySelector('[data-testid="loupe-canvas"]'));
    if (!canvas) return;
    if (store.editOverlays.beforeAfter) {
      canvas.style.filter = '';
      return;
    }
    const base = bakedCanvasDelta;
    const relEv = Number(store.editDelta.ev_delta || 0) - base.ev_delta;
    const bright = Math.max(0.2, Math.min(2.5, Math.pow(2, relEv)));
    const bakedCont = Math.max(0.2, 1 + base.contrast / 100);
    const curCont = Math.max(0.2, 1 + Number(store.editDelta.contrast || 0) / 100);
    const cont = Math.max(0.2, Math.min(2.5, curCont / bakedCont));
    const bakedSat = Math.max(0.05, 1 + base.saturation / 100);
    const curSat = Math.max(0, 1 + Number(store.editDelta.saturation || 0) / 100);
    const sat = Math.max(0, Math.min(2.5, curSat / bakedSat));
    if (Math.abs(bright - 1) < 0.005 && Math.abs(cont - 1) < 0.005 && Math.abs(sat - 1) < 0.005) {
      canvas.style.filter = '';
      return;
    }
    canvas.style.filter = `brightness(${bright.toFixed(2)}) contrast(${cont.toFixed(2)}) saturate(${sat.toFixed(2)})`;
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
          previewClientFilter();
        },
        onChange: () => {
          fetchPreview(false);
        },
        onDblClick: () => {
          store.editDelta[key] = defVal;
          range.value = String(defVal);
          numSpan.textContent = String(defVal);
          previewClientFilter();
          fetchPreview(false);
        },
      })
    );
    return el('div', { class: 'slider-row' }, el('span', null, label), range, numSpan);
  };

  const targetIds = store.getSelectedAssetIds();
  const buildSelector = () =>
    targetIds.length > 0 ? { type: 'assets', asset_ids: targetIds } : { type: 'all' };

  const applyEditPatch = async (/** @type {boolean} */ dryRun = false, /** @type {HTMLElement | null} */ btn = null) => {
    const w = beginWorking(dryRun ? 'Planning edit batch...' : 'Applying edit batch...', btn);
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
      w.done(
        dryRun
          ? `Dry run: ${res.plan?.targets?.length ?? 0} targets`
          : `Applied edit batch (${res.report?.updated ?? targetIds.length} targets)`,
        'ok'
      );
    } catch (err) {
      w.fail(err);
    }
  };

  // Section 1: Light & Color
  const card1 = el(
    'details',
    { class: 'inspector-accordion', open: true, 'data-testid': 'edit-card-light' },
    el('summary', null,
      el('span', { class: 'acc-title' }, icon('chevron', 13, { className: 'acc-chevron' }), el('span', null, 'Light & Color')),
      el('button', {
        type: 'button',
        class: 'btn btn-xs',
        'data-testid': 'edit-auto-level-btn',
        onClick: async (/** @type {MouseEvent} */ e) => {
          e.preventDefault();
          const w = beginWorking('Computing Auto-Level & WB...', /** @type {HTMLElement} */ (e.currentTarget));
          try {
            await bridge.editAutoLevel({ asset_ids: targetIds, variant: store.editVariant || 'master', auto_wb: true });
            const bRes = await bridge.listEditBatches();
            store.editBatches = bRes.batches || [];
            await refreshCatalog();
            w.done('Auto-Level & WB applied', 'ok');
          } catch (err) { w.fail(err); }
        },
      }, icon('sparkles', 11), el('span', null, 'Auto'))
    ),
    el('div', { class: 'acc-body' },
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
    )
  );

  // Section 2: Tone Curve
  const pts = store.editDelta.tone_curve || INITIAL_EDIT_DELTA.tone_curve;
  const curveMidY = Number(pts[1]?.y ?? 0.25);
  const card2 = el(
    'details',
    { class: 'inspector-accordion', 'data-testid': 'edit-card-curve' },
    el('summary', null, el('span', { class: 'acc-title' }, icon('chevron', 13, { className: 'acc-chevron' }), el('span', null, 'Tone Curve'))),
    el('div', { class: 'acc-body' },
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
          onChange: () => fetchPreview(false),
        }),
        el('span', { class: 'mono' }, curveMidY.toFixed(2))
      )
    )
  );

  // Section 3: Crop & Straighten
  const card3 = el(
    'details',
    { class: 'inspector-accordion', 'data-testid': 'edit-card-crop' },
    el('summary', null, el('span', { class: 'acc-title' }, icon('chevron', 13, { className: 'acc-chevron' }), el('span', null, 'Crop & Straighten'))),
    el('div', { class: 'acc-body' },
      makeSlider('Angle (deg)', 'rotation_deg', -45, 45, 0.5, 0),
      el(
        'div',
        { class: 'row', style: { marginTop: '8px' } },
        el('button', {
          type: 'button',
          class: 'btn btn-sm',
          'data-testid': 'edit-crop-apply-btn',
          onClick: async (/** @type {MouseEvent} */ ev) => {
            if (!active) return;
            const w = beginWorking('Applying crop & angle...', /** @type {HTMLElement} */ (ev.currentTarget));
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
              w.done('Crop / straighten applied', 'ok');
            } catch (err) { w.fail(err); }
          },
        }, icon('crop', 13), el('span', null, 'Apply Crop & Angle'))
      )
    )
  );

  // Section 4: Looks & Styles
  const lookInput = /** @type {HTMLInputElement} */ (el('input', { type: 'text', placeholder: 'e.g. portra-warm', 'data-testid': 'edit-look-id-input' }));
  const card4 = el(
    'details',
    { class: 'inspector-accordion', 'data-testid': 'edit-card-looks' },
    el('summary', null, el('span', { class: 'acc-title' }, icon('chevron', 13, { className: 'acc-chevron' }), el('span', null, 'Looks & Styles'))),
    el('div', { class: 'acc-body col', style: { gap: '8px' } },
      el('label', { class: 'field' }, 'Look Profile', lookInput),
      el(
        'div',
        { class: 'row' },
        el('button', {
          type: 'button',
          class: 'btn btn-sm',
          'data-testid': 'edit-match-look-btn',
          onClick: async (/** @type {MouseEvent} */ ev) => {
            if (!active) return;
            const w = beginWorking('Matching look across selection...', /** @type {HTMLElement} */ (ev.currentTarget));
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
              w.done('Matched look across selection', 'ok');
            } catch (err) { w.fail(err); }
          },
        }, icon('sparkles', 13), el('span', null, 'Match Look from Hero'))
      )
    )
  );

  // Section 5: History & Batch Undo
  const batches = store.editBatches || [];
  const card5 = el(
    'details',
    { class: 'inspector-accordion', open: true, 'data-testid': 'edit-card-history' },
    el('summary', null, el('span', { class: 'acc-title num' }, icon('chevron', 13, { className: 'acc-chevron' }), el('span', null, `History (${batches.length})`))),
    el(
      'div',
      { class: 'acc-body col', style: { gap: '6px' } },
      ...(batches.slice(0, 6).map((b) =>
        el(
          'div',
          { class: 'history-row', 'data-testid': `edit-batch-row-${b.batch_id}` },
          el('span', { class: 'mono truncate', style: { fontSize: '11px', minWidth: '0' }, title: b.command }, `${b.batch_id} (${b.target_count})`),
          !b.reverted_batch_id
            ? el(
                'button',
                {
                  type: 'button',
                  class: 'btn btn-xs btn-danger',
                  'data-testid': `edit-undo-batch-${b.batch_id}`,
                  onClick: async (/** @type {MouseEvent} */ ev) => {
                    const w = beginWorking(`Undoing batch ${b.batch_id}...`, /** @type {HTMLElement} */ (ev.currentTarget));
                    try {
                      await bridge.editUndoBatch({ batch_id: b.batch_id, conflict_policy: 'skip' });
                      const bRes = await bridge.listEditBatches();
                      store.editBatches = bRes.batches || [];
                      await refreshCatalog();
                      w.done(`Undid batch ${b.batch_id}`, 'ok');
                    } catch (err) { w.fail(err); }
                  },
                },
                icon('undo', 11),
                el('span', null, 'Undo')
              )
            : el('span', { class: 'status-chip status-muted' }, 'Reverted')
        )
      )),
      !batches.length ? el('div', { class: 'muted', style: { fontSize: '12px' } }, 'No edit batches recorded yet.') : null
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
          if (store.editOverlays.beforeAfter) {
            bakedCanvasDelta = { ev_delta: 0, contrast: 0, saturation: 0 };
          } else if (activePreviewUrl) {
            bakedCanvasDelta = { ...serverPreviewDelta };
          } else {
            bakedCanvasDelta = {
              ev_delta: Number(store.editDelta.ev_delta || 0),
              contrast: Number(store.editDelta.contrast || 0),
              saturation: Number(store.editDelta.saturation || 0),
            };
          }
          drawRgbHistogram(histCanvas, img, activeServerHistogram);
        },
      })
    : el('div', { class: 'empty-state muted' }, 'Open or import photos to edit.');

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
    { class: 'edit-panel studio-rail studio-rail-end' },
    el('div', { class: 'rail-section col' }, el('div', { class: 'rail-header' }, el('span', { class: 'rail-title' }, 'Histogram')), histCanvas),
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
      { class: 'row', style: { flexShrink: '0', gap: '6px' } },
      el('button', { type: 'button', class: 'btn btn-sm btn-primary', 'data-testid': 'edit-apply-batch-btn', onClick: (/** @type {MouseEvent} */ ev) => applyEditPatch(false, /** @type {HTMLElement} */ (ev.currentTarget)) }, icon('check', 13), el('span', { class: 'num' }, `Apply (${targetIds.length || assets.length})`)),
      el('button', { type: 'button', class: 'btn btn-sm', 'data-testid': 'edit-preview-btn', onClick: () => fetchPreview(true) }, icon('eye', 13), el('span', null, 'Preview')),
      el('button', {
        type: 'button',
        class: 'btn btn-sm btn-ghost',
        'data-testid': 'edit-reset-btn',
        onClick: () => {
          store.editDelta = { ...INITIAL_EDIT_DELTA };
          activePreviewUrl = null;
          serverPreviewDelta = { ev_delta: 0, contrast: 0, saturation: 0 };
          bakedCanvasDelta = { ev_delta: 0, contrast: 0, saturation: 0 };
          rerender();
        },
      }, icon('reset', 13), el('span', null, 'Reset'))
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
    const labels = /** @type {Record<string, string>} */ ({ adjust: 'Adjust', scopes: 'Scopes', filmstrip: 'Filmstrip', history: 'History' });
    const mobileTabs = el(
      'div',
      { class: 'seg-group mobile-edit-tabs', role: 'tablist', 'aria-label': 'Edit panels' },
      ...['adjust', 'scopes', 'filmstrip', 'history'].map((t) =>
        el('button', { type: 'button', role: 'tab', class: `seg-btn ${mobileEditTab === t ? 'is-active' : ''}`, 'aria-selected': mobileEditTab === t ? 'true' : 'false', onClick: () => { mobileEditTab = t; rerender(); } }, labels[t])
      )
    );
    const mobileDrawer =
      mobileEditTab === 'scopes'
        ? el('div', { class: 'rail-section' }, histCanvas)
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
