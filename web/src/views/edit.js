// @ts-check
import { beginWorking, el } from '../dom.js';
import { icon } from '../icons.js';
import { INITIAL_EDIT_DELTA } from '../state.js';
import { FieldRow, SegmentedBar, StatusBadge, ToolTabBar } from '../components/index.js';
import { HardwareFader } from '../components/fader.js';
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
let desktopEditTool = 'light';
/** @type {string} */
let mobileEditTab = 'adjust';
/** @type {string} */
let mobileParamKey = 'ev_delta';
/** @type {string} */
let selectedAspect = 'free';
/** @type {string} */
let lookPresetId = '';

const SVG_NS = 'http://www.w3.org/2000/svg';

/** @param {number} v */
const fmtSigned2 = (v) => (v > 0.005 ? `+${v.toFixed(2)}` : Math.abs(v) <= 0.005 ? '0.00' : v.toFixed(2));
/** @param {number} v */
const fmtSigned0 = (v) => {
  const n = Math.round(v);
  return n > 0 ? `+${n}` : `${n}`;
};
/** @param {number} v */
const fmtKelvin = (v) => `${Math.round(v)}K`;
/** @param {number} v */
const fmtDeg = (v) => `${v > 0.05 ? '+' : ''}${v.toFixed(1)}°`;

/**
 * @typedef {{
 *   key: string,
 *   label: string,
 *   short: string,
 *   group: 'wb' | 'tone' | 'presence' | 'crop',
 *   min: number,
 *   max: number,
 *   step: number,
 *   defVal: number,
 *   kind: 'bipolar' | 'temp' | 'tint' | 'sat',
 *   fmt: (v: number) => string,
 * }} ParamSpec
 */

/** @type {ParamSpec[]} */
const ADJUST_PARAMS = [
  { key: 'wb_temp_k', label: 'Temp', short: 'Temp', group: 'wb', min: 2000, max: 12000, step: 50, defVal: 5500, kind: 'temp', fmt: fmtKelvin },
  { key: 'wb_tint', label: 'Tint', short: 'Tint', group: 'wb', min: -100, max: 100, step: 1, defVal: 0, kind: 'tint', fmt: fmtSigned0 },
  { key: 'ev_delta', label: 'Exposure', short: 'Exp', group: 'tone', min: -5, max: 5, step: 0.05, defVal: 0, kind: 'bipolar', fmt: fmtSigned2 },
  { key: 'contrast', label: 'Contrast', short: 'Cont', group: 'tone', min: -100, max: 100, step: 1, defVal: 0, kind: 'bipolar', fmt: fmtSigned0 },
  { key: 'highlights', label: 'Highlights', short: 'High', group: 'tone', min: -100, max: 100, step: 1, defVal: 0, kind: 'bipolar', fmt: fmtSigned0 },
  { key: 'shadows', label: 'Shadows', short: 'Shad', group: 'tone', min: -100, max: 100, step: 1, defVal: 0, kind: 'bipolar', fmt: fmtSigned0 },
  { key: 'whites', label: 'Whites', short: 'Wht', group: 'tone', min: -100, max: 100, step: 1, defVal: 0, kind: 'bipolar', fmt: fmtSigned0 },
  { key: 'blacks', label: 'Blacks', short: 'Blk', group: 'tone', min: -100, max: 100, step: 1, defVal: 0, kind: 'bipolar', fmt: fmtSigned0 },
  { key: 'clarity', label: 'Clarity', short: 'Clar', group: 'presence', min: -100, max: 100, step: 1, defVal: 0, kind: 'bipolar', fmt: fmtSigned0 },
  { key: 'vibrance', label: 'Vibrance', short: 'Vib', group: 'presence', min: -100, max: 100, step: 1, defVal: 0, kind: 'sat', fmt: fmtSigned0 },
  { key: 'saturation', label: 'Saturation', short: 'Sat', group: 'presence', min: -100, max: 100, step: 1, defVal: 0, kind: 'sat', fmt: fmtSigned0 },
];

/** @type {ParamSpec} */
const ANGLE_PARAM = {
  key: 'rotation_deg',
  label: 'Straighten',
  short: 'Angle',
  group: 'crop',
  min: -45,
  max: 45,
  step: 0.5,
  defVal: 0,
  kind: 'bipolar',
  fmt: fmtDeg,
};

const LOOK_PRESETS = [
  { id: 'natural-p3', name: 'Natural', colors: ['#788392', '#b8b2a6', '#d9d3c7'] },
  { id: 'portra-warm', name: 'Portra Warm', colors: ['#c88d65', '#e4c29f', '#6d7b6b'] },
  { id: 'cinestill-cool', name: 'Cinestill', colors: ['#3c6e91', '#7ea8be', '#d27c68'] },
  { id: 'fuji-classic', name: 'Fuji Chrome', colors: ['#3d7c68', '#9ab498', '#c69e74'] },
  { id: 'tri-x-mono', name: 'Tri-X Mono', colors: ['#262628', '#7d7d82', '#dcdce0'] },
];

/**
 * Render the Edit View:
 * - Floating frosted optical Loupe HUD + Display-P3 <canvas> + live RGB Histogram
 * - Sculpted pro sliders (bipolar center-origin bars, spectral color ramps, Halide optical ticks)
 * - Darkroom tool switcher (Light, Curve, Crop, Looks, History) + Mobile Darkroom Deck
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
      canvas.style.transform = '';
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
    } else {
      canvas.style.filter = `brightness(${bright.toFixed(2)}) contrast(${cont.toFixed(2)}) saturate(${sat.toFixed(2)})`;
    }
    const rot = Number(store.editDelta.rotation_deg || 0);
    canvas.style.transform = Math.abs(rot) > 0.05 ? `rotate(${rot.toFixed(1)}deg)` : '';
  };

  /**
   * Milled hardware fader bound to store.editDelta.
   * @param {ParamSpec} spec
   * @param {{ large?: boolean, showTicks?: boolean }} [opts]
   */
  const makeProSlider = (spec, opts = {}) =>
    HardwareFader({
      spec,
      value: Number(store.editDelta[spec.key] ?? spec.defVal),
      large: opts.large,
      showTicks: opts.showTicks,
      onInput: (next) => {
        store.editDelta[spec.key] = next;
        const isMod = Math.abs(next - spec.defVal) > 1e-4;
        const pill = document.querySelector(`.param-pill[data-param="${spec.key}"]`);
        if (pill) {
          pill.classList.toggle('is-modified', isMod);
          const pv = pill.querySelector('.param-pill-val');
          if (pv) pv.textContent = isMod ? spec.fmt(next) : '';
        }
        previewClientFilter();
      },
      onChange: () => fetchPreview(false),
      onReset: () => fetchPreview(false),
    });

  const targetIds = store.getSelectedAssetIds();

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

  const makeAutoBtn = () =>
    el(
      'button',
      {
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
      },
      icon('sparkles', 11),
      el('span', null, 'Auto')
    );

  // Panel 1: Light & Color (WB, Tone, Presence)
  const renderLightPanel = () => {
    const wb = ADJUST_PARAMS.filter((p) => p.group === 'wb');
    const tone = ADJUST_PARAMS.filter((p) => p.group === 'tone');
    const pres = ADJUST_PARAMS.filter((p) => p.group === 'presence');
    return el(
      'div',
      { class: 'tool-panel col', 'data-testid': 'edit-card-light' },
      el('div', { class: 'tool-subhead' }, el('span', null, 'White Balance'), makeAutoBtn()),
      ...wb.map((p) => makeProSlider(p)),
      el('div', { class: 'tool-subhead', style: { marginTop: '6px' } }, el('span', null, 'Tone')),
      ...tone.map((p) => makeProSlider(p, { showTicks: p.key === 'ev_delta' })),
      el('div', { class: 'tool-subhead', style: { marginTop: '6px' } }, el('span', null, 'Presence')),
      ...pres.map((p) => makeProSlider(p))
    );
  };

  // Panel 2: Visual SVG Tone Curve
  const renderCurvePanel = () => {
    const pts = store.editDelta.tone_curve || INITIAL_EDIT_DELTA.tone_curve;
    const curveMidY = Number(pts[1]?.y ?? 0.25);
    const curveHiY = Number(pts[2]?.y ?? 0.75);

    const svg = document.createElementNS(SVG_NS, 'svg');
    svg.setAttribute('viewBox', '0 0 220 132');
    svg.setAttribute('class', 'curve-svg');
    svg.setAttribute('aria-label', 'Tone curve');

    for (const frac of [0.25, 0.5, 0.75]) {
      const gx = (220 * frac).toFixed(1);
      const gy = (132 * frac).toFixed(1);
      const vl = document.createElementNS(SVG_NS, 'line');
      vl.setAttribute('x1', gx); vl.setAttribute('y1', '0'); vl.setAttribute('x2', gx); vl.setAttribute('y2', '132');
      vl.setAttribute('class', 'curve-grid');
      const hl = document.createElementNS(SVG_NS, 'line');
      hl.setAttribute('x1', '0'); hl.setAttribute('y1', gy); hl.setAttribute('x2', '220'); hl.setAttribute('y2', gy);
      hl.setAttribute('class', 'curve-grid');
      svg.appendChild(vl);
      svg.appendChild(hl);
    }

    const diag = document.createElementNS(SVG_NS, 'line');
    diag.setAttribute('x1', '0'); diag.setAttribute('y1', '132'); diag.setAttribute('x2', '220'); diag.setAttribute('y2', '0');
    diag.setAttribute('class', 'curve-diag');
    svg.appendChild(diag);

    const areaPath = document.createElementNS(SVG_NS, 'path');
    areaPath.setAttribute('class', 'curve-area');
    svg.appendChild(areaPath);

    const curvePath = document.createElementNS(SVG_NS, 'path');
    curvePath.setAttribute('class', 'curve-line');
    svg.appendChild(curvePath);

    const dot1 = document.createElementNS(SVG_NS, 'circle');
    dot1.setAttribute('r', '4'); dot1.setAttribute('class', 'curve-dot');
    const dot2 = document.createElementNS(SVG_NS, 'circle');
    dot2.setAttribute('r', '4'); dot2.setAttribute('class', 'curve-dot');
    svg.appendChild(dot1);
    svg.appendChild(dot2);

    const updateCurveSvg = (/** @type {number} */ sY, /** @type {number} */ hY) => {
      const p1x = 55;
      const p1y = (1 - sY) * 132;
      const p2x = 165;
      const p2y = (1 - hY) * 132;
      const d = `M 0 132 C 26 132, 34 ${p1y.toFixed(1)}, ${p1x} ${p1y.toFixed(1)} S 140 ${p2y.toFixed(1)}, ${p2x} ${p2y.toFixed(1)} S 198 0, 220 0`;
      curvePath.setAttribute('d', d);
      areaPath.setAttribute('d', `${d} L 220 132 Z`);
      dot1.setAttribute('cx', String(p1x)); dot1.setAttribute('cy', p1y.toFixed(1));
      dot2.setAttribute('cx', String(p2x)); dot2.setAttribute('cy', p2y.toFixed(1));
    };
    updateCurveSvg(curveMidY, curveHiY);

    let sVal = curveMidY;
    let hVal = curveHiY;
    const makeCurveSlider = (/** @type {string} */ lbl, /** @type {number} */ cur, /** @type {number} */ min, /** @type {number} */ max, /** @type {number} */ def, /** @type {(v: number) => void} */ onV) => {
      const valEl = el('span', { class: 'pro-slider-val mono' }, cur.toFixed(2));
      const wrap = el('div', { class: 'pro-slider', 'data-kind': 'bipolar', 'data-modified': Math.abs(cur - def) > 0.005 ? 'true' : 'false' });
      const sync = (/** @type {number} */ v) => {
        const span = max - min;
        const pct = ((v - min) / span) * 100;
        const oPct = ((def - min) / span) * 100;
        wrap.style.setProperty('--cur-pct', `${pct.toFixed(2)}%`);
        wrap.style.setProperty('--origin-pct', `${oPct.toFixed(2)}%`);
        wrap.style.setProperty('--fill-start', `${Math.min(oPct, pct).toFixed(2)}%`);
        wrap.style.setProperty('--fill-end', `${Math.max(oPct, pct).toFixed(2)}%`);
        wrap.dataset.modified = Math.abs(v - def) > 0.005 ? 'true' : 'false';
        valEl.textContent = v.toFixed(2);
      };
      const inp = /** @type {HTMLInputElement} */ (el('input', {
        type: 'range',
        class: 'pro-slider-input',
        min: String(min),
        max: String(max),
        step: '0.01',
        value: String(cur),
        'aria-label': lbl,
        onInput: (/** @type {Event} */ e) => {
          const v = Number(/** @type {HTMLInputElement} */ (e.target).value);
          onV(v);
          sync(v);
          store.editDelta.tone_curve = [
            { x: 0, y: 0 },
            { x: 0.25, y: sVal },
            { x: 0.75, y: hVal },
            { x: 1, y: 1 },
          ];
          updateCurveSvg(sVal, hVal);
        },
        onChange: () => fetchPreview(false),
        onDblClick: () => {
          onV(def);
          inp.value = String(def);
          sync(def);
          store.editDelta.tone_curve = [
            { x: 0, y: 0 },
            { x: 0.25, y: sVal },
            { x: 0.75, y: hVal },
            { x: 1, y: 1 },
          ];
          updateCurveSvg(sVal, hVal);
          fetchPreview(false);
        },
      }));
      sync(cur);
      wrap.appendChild(el('div', { class: 'pro-slider-head' }, el('span', { class: 'pro-slider-label' }, lbl), valEl));
      wrap.appendChild(el('div', { class: 'pro-slider-track-wrap' }, el('div', { class: 'pro-slider-track' }, el('div', { class: 'pro-slider-fill' }), el('div', { class: 'pro-slider-origin' }), el('div', { class: 'pro-slider-thumb' })), inp));
      return wrap;
    };

    return el(
      'div',
      { class: 'tool-panel col', 'data-testid': 'edit-card-curve' },
      el('div', { class: 'tool-subhead' }, el('span', null, 'Parametric Tone Curve'), el('span', { class: 'muted mono' }, 'RGB')),
      svg,
      makeCurveSlider('Shadow Lift', curveMidY, 0.05, 0.6, 0.25, (v) => { sVal = v; }),
      makeCurveSlider('Highlight Lift', curveHiY, 0.4, 0.95, 0.75, (v) => { hVal = v; })
    );
  };

  // Panel 3: Crop & Straighten (Halide calibration ruler + aspect presets)
  const renderCropPanel = () =>
    el(
      'div',
      { class: 'tool-panel col', 'data-testid': 'edit-card-crop' },
      el('div', { class: 'tool-subhead' }, el('span', null, 'Aspect Ratio')),
      SegmentedBar({
        full: true,
        role: 'group',
        ariaLabel: 'Crop aspect ratio',
        value: selectedAspect,
        items: ['free', '1:1', '4:3', '3:2', '16:9'].map((asp) => ({ id: asp, label: asp === 'free' ? 'Free' : asp })),
        onSelect: (asp) => {
          selectedAspect = asp;
          if (!store.editOverlays.crop) store.editOverlays.crop = true;
          rerender();
        },
      }),
      makeProSlider(ANGLE_PARAM, { showTicks: true }),
      el(
        'div',
        { class: 'row', style: { marginTop: '4px' } },
        el(
          'button',
          {
            type: 'button',
            class: 'btn btn-sm btn-primary',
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
          },
          icon('crop', 13),
          el('span', null, 'Apply Crop & Angle')
        )
      )
    );

  // Panel 4: Looks & Styles
  const renderLooksPanel = () => {
    const lookInput = /** @type {HTMLInputElement} */ (
      el('input', {
        type: 'text',
        value: lookPresetId,
        placeholder: 'e.g. portra-warm',
        'data-testid': 'edit-look-id-input',
        onInput: () => { lookPresetId = lookInput.value; },
      })
    );
    return el(
      'div',
      { class: 'tool-panel col', 'data-testid': 'edit-card-looks' },
      el('div', { class: 'tool-subhead' }, el('span', null, 'Film & Color Profiles')),
      el(
        'div',
        { class: 'look-grid' },
        ...LOOK_PRESETS.map((p) =>
          el(
            'button',
            {
              type: 'button',
              class: `look-chip ${lookPresetId === p.id ? 'is-active' : ''}`,
              onClick: () => {
                lookPresetId = p.id;
                lookInput.value = p.id;
                rerender();
              },
            },
            el(
              'span',
              { class: 'look-swatch', 'aria-hidden': 'true' },
              ...p.colors.map((c) => el('span', { style: { background: c } }))
            ),
            el('span', { class: 'truncate' }, p.name)
          )
        )
      ),
      FieldRow('Look Profile', lookInput),
      el(
        'div',
        { class: 'row' },
        el(
          'button',
          {
            type: 'button',
            class: 'btn btn-sm btn-primary',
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
          },
          icon('sparkles', 13),
          el('span', null, 'Match Look from Hero')
        )
      )
    );
  };

  // Panel 5: History & Batch Undo
  const batches = store.editBatches || [];
  const renderHistoryPanel = () =>
    el(
      'div',
      { class: 'tool-panel col', 'data-testid': 'edit-card-history' },
      el('div', { class: 'tool-subhead' }, el('span', { class: 'num' }, `Edit Batches (${batches.length})`)),
      ...(batches.slice(0, 8).map((b) =>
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
            : StatusBadge({ text: 'Reverted', tone: 'muted' })
        )
      )),
      !batches.length ? el('div', { class: 'muted', style: { fontSize: '12px' } }, 'No edit batches recorded yet.') : null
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

  const makeActionButtons = (/** @type {boolean} */ compact = false) =>
    el(
      'div',
      { class: 'row', style: { flexShrink: '0', gap: '6px' } },
      el('button', { type: 'button', class: `btn ${compact ? 'btn-xs' : 'btn-sm'} btn-primary`, 'data-testid': 'edit-apply-batch-btn', onClick: (/** @type {MouseEvent} */ ev) => applyEditPatch(false, /** @type {HTMLElement} */ (ev.currentTarget)) }, icon('check', 12), el('span', { class: 'num' }, `Apply (${targetIds.length || assets.length})`)),
      el('button', { type: 'button', class: `btn ${compact ? 'btn-xs' : 'btn-sm'}`, 'data-testid': 'edit-preview-btn', onClick: () => fetchPreview(true) }, icon('eye', 12), el('span', null, 'Preview')),
      el('button', {
        type: 'button',
        class: `btn ${compact ? 'btn-xs' : 'btn-sm'} btn-ghost`,
        'data-testid': 'edit-reset-btn',
        onClick: () => {
          store.editDelta = { ...INITIAL_EDIT_DELTA };
          activePreviewUrl = null;
          serverPreviewDelta = { ev_delta: 0, contrast: 0, saturation: 0 };
          bakedCanvasDelta = { ev_delta: 0, contrast: 0, saturation: 0 };
          rerender();
        },
      }, icon('reset', 12), el('span', null, 'Reset'))
    );

  const filmstripItems = assets.slice(0, 60).map((a) => {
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
  });

  const filmstrip = el(
    'div',
    { class: 'filmstrip', 'data-testid': 'edit-filmstrip' },
    makeActionButtons(false),
    el('div', { class: 'filmstrip-sep', 'aria-hidden': 'true' }),
    ...filmstripItems
  );

  // Desktop Darkroom Tool Switcher
  const DESKTOP_TOOLS = [
    { id: 'light', label: 'Light', icon: 'edit', testId: 'edit-tool-light' },
    { id: 'curve', label: 'Curve', icon: 'curve', testId: 'edit-tool-curve' },
    { id: 'crop', label: 'Crop', icon: 'crop', testId: 'edit-tool-crop' },
    { id: 'looks', label: 'Looks', icon: 'sparkles', testId: 'edit-tool-looks' },
    { id: 'history', label: 'History', icon: 'undo', count: batches.length, testId: 'edit-tool-history' },
  ];

  const renderDesktopToolBody = () => {
    if (desktopEditTool === 'curve') return renderCurvePanel();
    if (desktopEditTool === 'crop') return renderCropPanel();
    if (desktopEditTool === 'looks') return renderLooksPanel();
    if (desktopEditTool === 'history') return renderHistoryPanel();
    return renderLightPanel();
  };

  const inspectorPanel = el(
    'aside',
    { class: 'edit-panel studio-rail studio-rail-end' },
    el(
      'div',
      { class: 'rail-section col', style: { gap: '8px' } },
      el('div', { class: 'rail-header' }, el('span', { class: 'rail-title' }, 'Histogram'), el('span', { class: 'muted mono', style: { fontSize: '10.5px' } }, 'Display-P3')),
      histCanvas
    ),
    ToolTabBar({
      items: DESKTOP_TOOLS,
      value: desktopEditTool,
      ariaLabel: 'Darkroom tools',
      onSelect: (id) => { desktopEditTool = id; rerender(); },
    }),
    el('div', { class: 'edit-tool-scroll' }, renderDesktopToolBody())
  );

  // Mobile Lightroom / Darkroom iOS Deck
  if (store.breakpoint === 'mobile') {
    const mobileTabs = SegmentedBar({
      role: 'tablist',
      ariaLabel: 'Edit panels',
      className: 'mobile-edit-tabs',
      testId: 'mobile-edit-tabs',
      value: mobileEditTab,
      items: [
        { id: 'adjust', label: 'Adjust' },
        { id: 'curve', label: 'Curve' },
        { id: 'crop', label: 'Crop' },
        { id: 'looks', label: 'Looks' },
        { id: 'scopes', label: 'Scopes' },
        { id: 'filmstrip', label: 'Film' },
        { id: 'history', label: 'History' },
      ],
      onSelect: (id) => { mobileEditTab = id; rerender(); },
    });

    const activeSpec = ADJUST_PARAMS.find((p) => p.key === mobileParamKey) || ADJUST_PARAMS[2];
    const adjustDeck = el(
      'div',
      { class: 'mobile-adjust-deck col', style: { gap: '8px' } },
      el(
        'div',
        { class: 'param-carousel', role: 'listbox', 'aria-label': 'Adjustment parameters' },
        ...ADJUST_PARAMS.map((p) => {
          const cur = Number(store.editDelta[p.key] ?? p.defVal);
          const isMod = Math.abs(cur - p.defVal) > 1e-4;
          return el(
            'button',
            {
              type: 'button',
              role: 'option',
              class: `param-pill ${mobileParamKey === p.key ? 'is-active' : ''} ${isMod ? 'is-modified' : ''}`,
              'aria-selected': mobileParamKey === p.key ? 'true' : 'false',
              'data-param': p.key,
              onClick: () => { mobileParamKey = p.key; rerender(); },
            },
            el('span', { class: 'param-pill-name' }, p.short),
            el('span', { class: 'param-pill-val mono' }, isMod ? p.fmt(cur) : '')
          );
        })
      ),
      makeProSlider(activeSpec, { large: true, showTicks: true }),
      el('div', { class: 'mobile-deck-actions' }, makeAutoBtn(), makeActionButtons(true))
    );

    const mobileDrawer =
      mobileEditTab === 'scopes'
        ? el('div', { class: 'mobile-deck-body' }, histCanvas)
        : mobileEditTab === 'filmstrip'
          ? el('div', { class: 'mobile-deck-body' }, filmstrip)
          : mobileEditTab === 'curve'
            ? el('div', { class: 'mobile-deck-body' }, renderCurvePanel())
            : mobileEditTab === 'crop'
              ? el('div', { class: 'mobile-deck-body' }, renderCropPanel())
              : mobileEditTab === 'looks'
                ? el('div', { class: 'mobile-deck-body' }, renderLooksPanel())
                : mobileEditTab === 'history'
                  ? el('div', { class: 'mobile-deck-body' }, renderHistoryPanel())
                  : adjustDeck;

    return el(
      'div',
      { class: 'edit-workspace edit-workspace-mobile', 'data-testid': 'view-edit' },
      loupe,
      mobileTabs,
      el('div', { class: 'mobile-edit-deck' }, mobileDrawer)
    );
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

