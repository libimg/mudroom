// @ts-check
import { beginWorking, el } from '../dom.js';
import { icon } from '../icons.js';
import { INITIAL_EDIT_DELTA } from '../state.js';
import { FieldRow, SegmentedBar, StatusBadge } from '../components/index.js';
import { ColorBalanceWheel, HardwareFader, ToolTabBar, drawRgbParade } from '../components/fader.js';
import { drawRgbHistogram, renderLoupeDetailView } from '../loupe.js';

/** @type {string | null} */
let activePreviewAssetId = null;
/** @type {string | null} */
let activePreviewUrl = null;
/** @type {{ r?: number[], g?: number[], b?: number[], luma?: number[] } | number[] | null} */
let activeServerHistogram = null;
/** @type {{ ev_delta: number, contrast: number, saturation: number, rotation_deg: number }} */
let bakedCanvasDelta = { ev_delta: 0, contrast: 0, saturation: 0, rotation_deg: 0 };
/** @type {{ ev_delta: number, contrast: number, saturation: number, rotation_deg: number }} */
let serverPreviewDelta = { ev_delta: 0, contrast: 0, saturation: 0, rotation_deg: 0 };
/** @type {string | null} */
let heldSpeedKey = null;
/** @type {string | null} */
let speedHudText = null;
/** @type {string} */
let desktopEditTool = 'curve';
/** @type {'split' | 'hist' | 'parade'} */
let scopeMode = 'split';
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

/** @typedef {import('../components/fader.js').FaderSpec} ParamSpec */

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
  { id: 'natural-p3', name: 'Natural', colors: ['#788392', '#b8b2a6', '#d9d3c7'], delta: { wb_temp_k: 5500, wb_tint: 0, contrast: 0, clarity: 0, vibrance: 0, saturation: 0 } },
  { id: 'portra-warm', name: 'Portra Warm', colors: ['#c88d65', '#e4c29f', '#6d7b6b'], delta: { wb_temp_k: 5850, wb_tint: 4, contrast: 6, clarity: -4, vibrance: 10, saturation: 0 } },
  { id: 'cinestill-cool', name: 'Cinestill', colors: ['#3c6e91', '#7ea8be', '#d27c68'], delta: { wb_temp_k: 4950, wb_tint: -5, contrast: 12, clarity: 6, vibrance: 8, saturation: -4 } },
  { id: 'fuji-classic', name: 'Fuji Chrome', colors: ['#3d7c68', '#9ab498', '#c69e74'], delta: { wb_temp_k: 5400, wb_tint: -6, contrast: 10, clarity: 4, vibrance: 12, saturation: -6 } },
  { id: 'tri-x-mono', name: 'Tri-X Mono', colors: ['#262628', '#7d7d82', '#dcdce0'], delta: { wb_temp_k: 5500, wb_tint: 0, contrast: 22, clarity: 16, vibrance: 0, saturation: -100 } },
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
      rotation_deg: Number(store.editDelta.rotation_deg || 0),
    };
    serverPreviewDelta = { ev_delta: 0, contrast: 0, saturation: 0, rotation_deg: 0 };
  }

  const histCanvas = /** @type {HTMLCanvasElement} */ (
    el('canvas', { class: 'histogram-canvas', width: '296', height: '84', 'data-testid': 'edit-histogram' })
  );
  const paradeCanvas = /** @type {HTMLCanvasElement} */ (
    el('canvas', { class: 'parade-canvas', width: '296', height: '96', 'data-testid': 'edit-parade' })
  );
  /** @type {HTMLImageElement | null} */
  let lastPaintedImg = null;
  /** @type {HTMLCanvasElement | null} */
  let lastPaintedCanvas = null;

  const fetchPreview = async (/** @type {boolean} */ showWorking = true) => {
    if (!active) return;
    const reqDelta = {
      ev_delta: Number(store.editDelta.ev_delta || 0),
      contrast: Number(store.editDelta.contrast || 0),
      saturation: Number(store.editDelta.saturation || 0),
      rotation_deg: Number(store.editDelta.rotation_deg || 0),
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
      if (res.histogram && (Array.isArray(res.histogram) || Array.isArray(res.histogram.r))) {
        activeServerHistogram = res.histogram;
      }
      if (w) w.done('Preview rendered', 'ok');
      rerender();
    } catch {
      if (w) w.done('Using instant client preview', 'info');
    }
  };

  const syncMobilePill = (/** @type {string} */ key, /** @type {number} */ next, /** @type {ParamSpec | undefined} */ spec) => {
    if (!spec) return;
    const isMod = Math.abs(next - spec.defVal) > 1e-4;
    const pill = document.querySelector(`.param-pill[data-param="${key}"]`);
    if (pill) {
      pill.classList.toggle('is-modified', isMod);
      const pv = pill.querySelector('.param-pill-val');
      if (pv) pv.textContent = isMod ? spec.fmt(next) : '';
    }
  };

  const previewClientFilter = () => {
    const canvas = /** @type {HTMLCanvasElement | null} */ (document.querySelector('[data-testid="loupe-canvas"]'));
    if (!canvas) return;
    if (store.editOverlays.beforeAfter) {
      canvas.style.filter = '';
      canvas.style.transform = '';
      drawRgbParade(paradeCanvas, lastPaintedCanvas || canvas);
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
    const relRot = Number(store.editDelta.rotation_deg || 0) - base.rotation_deg;
    canvas.style.transform = Math.abs(relRot) > 0.05 ? `rotate(${relRot.toFixed(1)}deg)` : '';
    drawRgbParade(paradeCanvas, lastPaintedImg || lastPaintedCanvas || canvas, canvas.style.filter);
  };

  /**
   * Milled hardware fader bound to store.editDelta.
   * @param {ParamSpec} spec
   * @param {{ large?: boolean, showTicks?: boolean, onAfterInput?: (next: number) => void }} [opts]
   */
  const makeProSlider = (spec, opts = {}) =>
    HardwareFader({
      spec,
      value: Number(store.editDelta[spec.key] ?? spec.defVal),
      large: opts.large,
      showTicks: opts.showTicks,
      onInput: (next) => {
        store.editDelta[spec.key] = next;
        syncMobilePill(spec.key, next, spec);
        if (opts.onAfterInput) opts.onAfterInput(next);
        previewClientFilter();
      },
      onChange: () => fetchPreview(false),
      onReset: () => {
        if (opts.onAfterInput) opts.onAfterInput(spec.defVal);
        fetchPreview(false);
      },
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
            const [bRes, det] = await Promise.all([
              bridge.listEditBatches(),
              active ? bridge.assetDetail(active.asset_id).catch(() => null) : Promise.resolve(null),
            ]);
            store.editBatches = bRes.batches || [];
            if (active && det) {
              store.assetDetails[active.asset_id] = det;
              const saved = det.variant_deltas?.[store.editVariant || 'master'];
              if (saved) store.editDelta = { ...INITIAL_EDIT_DELTA, ...saved };
            }
            activePreviewUrl = null;
            await refreshCatalog();
            rerender();
            w.done('Auto-Level & WB applied', 'ok');
          } catch (err) { w.fail(err); }
        },
      },
      icon('sparkles', 11),
      el('span', null, 'Auto')
    );

  // Bay 1: Interactive 2D Color Balance Wheel + Synced Temp/Tint Faders
  const makeWheelAndFaders = (/** @type {boolean} */ compact = false) => {
    const wbTemp = ADJUST_PARAMS[0];
    const wbTint = ADJUST_PARAMS[1];
    /** @type {any} */
    let wheelEl = null;
    const tempFader = makeProSlider(wbTemp, {
      onAfterInput: (k) => wheelEl?.sync?.(k, Number(store.editDelta.wb_tint ?? 0)),
    });
    const tintFader = makeProSlider(wbTint, {
      onAfterInput: (t) => wheelEl?.sync?.(Number(store.editDelta.wb_temp_k ?? 5500), t),
    });
    wheelEl = ColorBalanceWheel({
      compact,
      tempK: Number(store.editDelta.wb_temp_k ?? 5500),
      tint: Number(store.editDelta.wb_tint ?? 0),
      onInput: (nextK, nextT) => {
        store.editDelta.wb_temp_k = nextK;
        store.editDelta.wb_tint = nextT;
        /** @type {any} */ (tempFader).syncValue?.(nextK);
        /** @type {any} */ (tintFader).syncValue?.(nextT);
        syncMobilePill('wb_temp_k', nextK, wbTemp);
        syncMobilePill('wb_tint', nextT, wbTint);
        previewClientFilter();
      },
      onChange: () => fetchPreview(false),
      onReset: () => fetchPreview(false),
    });
    return { wheelEl, tempFader, tintFader };
  };

  // Bay 2: 2-Column Primaries Console (Tone + Presence)
  const renderPrimariesBay = () => {
    const primaries = ADJUST_PARAMS.filter((p) => p.group === 'tone' || p.group === 'presence');
    const modCount = primaries.filter((p) => Math.abs(Number(store.editDelta[p.key] ?? p.defVal) - p.defVal) > 1e-4).length;
    return el(
      'section',
      { class: 'resolve-bay', 'data-testid': 'edit-card-light' },
      el(
        'div',
        { class: 'resolve-bay-head' },
        el(
          'button',
          {
            type: 'button',
            class: 'resolve-bay-title resolve-bay-btn',
            'data-testid': 'edit-tool-light',
            title: 'Focus Primaries Exposure',
            onClick: () => {
              const evSlider = /** @type {HTMLElement | null} */ (document.querySelector('[data-testid="edit-slider-ev_delta"]'));
              evSlider?.focus();
            },
          },
          'Primaries'
        ),
        el('span', { class: 'muted mono', style: { fontSize: '10px' } }, modCount ? `${modCount} active` : 'Neutral')
      ),
      el(
        'div',
        { class: 'resolve-bay-body' },
        el(
          'div',
          { class: 'primaries-grid' },
          ...primaries.map((p) => makeProSlider(p))
        )
      )
    );
  };

  // Panel 2: Visual SVG Tone Curve
  const renderCurvePanel = () => {
    const pts = store.editDelta.tone_curve || INITIAL_EDIT_DELTA.tone_curve;
    const curveMidY = Number(pts[1]?.y ?? 0.25);
    const curveHiY = Number(pts[2]?.y ?? 0.75);
    const H = 96;

    const svg = document.createElementNS(SVG_NS, 'svg');
    svg.setAttribute('viewBox', `0 0 220 ${H}`);
    svg.setAttribute('class', 'curve-svg');
    svg.setAttribute('aria-label', 'Tone curve');

    for (const frac of [0.25, 0.5, 0.75]) {
      const gx = (220 * frac).toFixed(1);
      const gy = (H * frac).toFixed(1);
      const vl = document.createElementNS(SVG_NS, 'line');
      vl.setAttribute('x1', gx); vl.setAttribute('y1', '0'); vl.setAttribute('x2', gx); vl.setAttribute('y2', String(H));
      vl.setAttribute('class', 'curve-grid');
      const hl = document.createElementNS(SVG_NS, 'line');
      hl.setAttribute('x1', '0'); hl.setAttribute('y1', gy); hl.setAttribute('x2', '220'); hl.setAttribute('y2', gy);
      hl.setAttribute('class', 'curve-grid');
      svg.appendChild(vl);
      svg.appendChild(hl);
    }

    const diag = document.createElementNS(SVG_NS, 'line');
    diag.setAttribute('x1', '0'); diag.setAttribute('y1', String(H)); diag.setAttribute('x2', '220'); diag.setAttribute('y2', '0');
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
      const k = /** @type {[number, number][]} */ ([
        [0, H],
        [55, (1 - sY) * H],
        [165, (1 - hY) * H],
        [220, 0],
      ]);
      const clampY = (/** @type {number} */ y) => Math.max(0, Math.min(H, y));
      let d = `M ${k[0][0]} ${k[0][1].toFixed(1)}`;
      for (let i = 0; i < k.length - 1; i++) {
        const p0 = i > 0 ? k[i - 1] : [2 * k[0][0] - k[1][0], 2 * k[0][1] - k[1][1]];
        const p1 = k[i];
        const p2 = k[i + 1];
        const p3 = i + 2 < k.length ? k[i + 2] : [2 * k[3][0] - k[2][0], 2 * k[3][1] - k[2][1]];
        const c1x = p1[0] + (p2[0] - p0[0]) / 6;
        const c1y = clampY(p1[1] + (p2[1] - p0[1]) / 6);
        const c2x = p2[0] - (p3[0] - p1[0]) / 6;
        const c2y = clampY(p2[1] - (p3[1] - p1[1]) / 6);
        d += ` C ${c1x.toFixed(1)} ${c1y.toFixed(1)}, ${c2x.toFixed(1)} ${c2y.toFixed(1)}, ${p2[0]} ${p2[1].toFixed(1)}`;
      }
      curvePath.setAttribute('d', d);
      areaPath.setAttribute('d', `${d} L 220 ${H} Z`);
      dot1.setAttribute('cx', String(k[1][0])); dot1.setAttribute('cy', k[1][1].toFixed(1));
      dot2.setAttribute('cx', String(k[2][0])); dot2.setAttribute('cy', k[2][1].toFixed(1));
    };
    updateCurveSvg(curveMidY, curveHiY);

    let sVal = curveMidY;
    let hVal = curveHiY;
    const syncCurve = () => {
      store.editDelta.tone_curve = [
        { x: 0, y: 0 },
        { x: 0.25, y: sVal },
        { x: 0.75, y: hVal },
        { x: 1, y: 1 },
      ];
      updateCurveSvg(sVal, hVal);
    };

    return el(
      'div',
      { class: 'tool-panel col', 'data-testid': 'edit-card-curve' },
      el('div', { class: 'tool-subhead' }, el('span', null, 'Parametric Tone Curve'), el('span', { class: 'muted mono' }, 'RGB')),
      svg,
      HardwareFader({
        spec: { key: 'curve_shadow', label: 'Shadow Lift', min: 0.05, max: 0.6, step: 0.01, defVal: 0.25, kind: 'bipolar', fmt: (v) => v.toFixed(2) },
        value: curveMidY,
        testId: 'edit-slider-curve_shadow',
        onInput: (v) => { sVal = v; syncCurve(); },
        onChange: () => fetchPreview(false),
        onReset: (v) => { sVal = v; syncCurve(); fetchPreview(false); },
      }),
      HardwareFader({
        spec: { key: 'curve_highlight', label: 'Highlight Lift', min: 0.4, max: 0.95, step: 0.01, defVal: 0.75, kind: 'bipolar', fmt: (v) => v.toFixed(2) },
        value: curveHiY,
        testId: 'edit-slider-curve_highlight',
        onInput: (v) => { hVal = v; syncCurve(); },
        onChange: () => fetchPreview(false),
        onReset: (v) => { hVal = v; syncCurve(); fetchPreview(false); },
      })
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
                const aspParts = selectedAspect !== 'free' ? selectedAspect.split(':').map(Number) : [];
                const aspect = aspParts.length === 2 && aspParts[0] > 0 && aspParts[1] > 0 ? /** @type {[number, number]} */ (aspParts) : undefined;
                await bridge.editCrop({
                  asset_id: active.asset_id,
                  variant: store.editVariant || 'master',
                  rotation_deg: Number(store.editDelta.rotation_deg || 0),
                  auto_crop: true,
                  aspect,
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
                Object.assign(store.editDelta, p.delta);
                rerender();
                previewClientFilter();
                fetchPreview(false);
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
                  look_profile_id: lookPresetId.trim() || undefined,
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
                      const [bRes, det] = await Promise.all([
                        bridge.listEditBatches(),
                        active ? bridge.assetDetail(active.asset_id).catch(() => null) : Promise.resolve(null),
                      ]);
                      store.editBatches = bRes.batches || [];
                      if (active && det) {
                        store.assetDetails[active.asset_id] = det;
                        const saved = det.variant_deltas?.[store.editVariant || 'master'];
                        store.editDelta = { ...INITIAL_EDIT_DELTA, ...(saved || {}) };
                      }
                      activePreviewUrl = null;
                      await refreshCatalog();
                      rerender();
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
        cropAspect: selectedAspect,
        showFaces: store.editOverlays.faces,
        speedHudText,
        faceRegions: store.assetDetails[active.asset_id]?.face_regions || [],
        onToggleOverlay: (key) => {
          /** @type {any} */ (store.editOverlays)[key] = !/** @type {any} */ (store.editOverlays)[key];
          rerender();
        },
        onImagePainted: (_canvas, img) => {
          lastPaintedImg = img;
          lastPaintedCanvas = _canvas;
          if (store.editOverlays.beforeAfter) {
            bakedCanvasDelta = { ev_delta: 0, contrast: 0, saturation: 0, rotation_deg: 0 };
          } else if (activePreviewUrl) {
            bakedCanvasDelta = { ...serverPreviewDelta };
          } else {
            bakedCanvasDelta = {
              ev_delta: Number(store.editDelta.ev_delta || 0),
              contrast: Number(store.editDelta.contrast || 0),
              saturation: Number(store.editDelta.saturation || 0),
              rotation_deg: Number(store.editDelta.rotation_deg || 0),
            };
          }
          drawRgbHistogram(histCanvas, img, store.editOverlays.beforeAfter ? null : activeServerHistogram);
          drawRgbParade(paradeCanvas, _canvas);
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
          serverPreviewDelta = { ev_delta: 0, contrast: 0, saturation: 0, rotation_deg: 0 };
          bakedCanvasDelta = { ev_delta: 0, contrast: 0, saturation: 0, rotation_deg: 0 };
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

  const renderScopesBody = (/** @type {boolean} */ forceBoth = false) => {
    const mode = forceBoth ? 'split' : scopeMode;
    return el(
      'div',
      { class: 'scopes-body' },
      mode !== 'parade'
        ? el(
            'div',
            { class: 'scope-card' },
            el('div', { class: 'scope-label' }, el('span', null, 'RGB Histogram'), el('span', { class: 'mono' }, 'Display-P3')),
            histCanvas
          )
        : null,
      mode !== 'hist'
        ? el(
            'div',
            { class: 'scope-card' },
            el('div', { class: 'scope-label' }, el('span', null, 'RGB Parade'), el('span', { class: 'mono' }, 'IRE 0-100')),
            paradeCanvas
          )
        : null
    );
  };

  // Mobile Darkroom / Color-Page Deck
  if (store.breakpoint === 'mobile') {
    const mobileTabs = SegmentedBar({
      role: 'tablist',
      ariaLabel: 'Edit panels',
      className: 'mobile-edit-tabs',
      testId: 'mobile-edit-tabs',
      value: mobileEditTab,
      items: [
        { id: 'adjust', label: 'Adjust' },
        { id: 'wheel', label: 'Wheel' },
        { id: 'curve', label: 'Curve' },
        { id: 'crop', label: 'Crop' },
        { id: 'looks', label: 'Looks' },
        { id: 'scopes', label: 'Scopes' },
        { id: 'filmstrip', label: 'Film' },
        { id: 'history', label: 'History' },
      ],
      onSelect: (id) => {
        mobileEditTab = id;
        rerender();
        if (id === 'scopes' && lastPaintedImg) {
          drawRgbHistogram(histCanvas, lastPaintedImg, store.editOverlays.beforeAfter ? null : activeServerHistogram);
          drawRgbParade(paradeCanvas, lastPaintedCanvas || lastPaintedImg);
        }
      },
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

    const makeMobileWheelDeck = () => {
      const { wheelEl, tempFader, tintFader } = makeWheelAndFaders(true);
      return el(
        'div',
        { class: 'mobile-deck-body col', style: { gap: '6px' } },
        wheelEl,
        tempFader,
        tintFader,
        el('div', { class: 'mobile-deck-actions' }, makeAutoBtn(), makeActionButtons(true))
      );
    };

    const mobileDrawer =
      mobileEditTab === 'wheel'
        ? makeMobileWheelDeck()
        : mobileEditTab === 'scopes'
          ? el('div', { class: 'mobile-deck-body col', style: { gap: '6px' } }, renderScopesBody(true))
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

  // Desktop DaVinci Resolve Horizontal Multi-Bay Grading Console
  const isNarrowDesktop = (typeof window !== 'undefined' ? window.innerWidth : 1440) <= 1240;
  const DESKTOP_TOOLS = [
    { id: 'curve', label: 'Curve', icon: 'curve', testId: 'edit-tool-curve' },
    { id: 'crop', label: 'Crop', icon: 'crop', testId: 'edit-tool-crop' },
    { id: 'looks', label: 'Looks', icon: 'sparkles', testId: 'edit-tool-looks' },
    { id: 'history', label: 'History', icon: 'undo', count: batches.length, testId: 'edit-tool-history' },
    ...(isNarrowDesktop ? [{ id: 'scopes', label: 'Scopes', icon: 'eye', testId: 'edit-tool-scopes' }] : []),
  ];

  const { wheelEl, tempFader, tintFader } = makeWheelAndFaders(false);
  const balanceBay = el(
    'section',
    { class: 'resolve-bay', 'data-testid': 'edit-bay-balance' },
    el(
      'div',
      { class: 'resolve-bay-head' },
      el('span', { class: 'resolve-bay-title' }, 'Balance'),
      makeAutoBtn()
    ),
    el(
      'div',
      { class: 'resolve-bay-body' },
      wheelEl,
      el('div', { class: 'wheel-faders' }, tempFader, tintFader)
    )
  );

  const primariesBay = renderPrimariesBay();

  const renderDesktopToolBody = () => {
    if (desktopEditTool === 'crop') return renderCropPanel();
    if (desktopEditTool === 'looks') return renderLooksPanel();
    if (desktopEditTool === 'history') return renderHistoryPanel();
    if (desktopEditTool === 'scopes') return renderScopesBody(true);
    return renderCurvePanel();
  };

  const toolsBay = el(
    'section',
    { class: 'resolve-bay', 'data-testid': 'edit-bay-tools' },
    ToolTabBar({
      items: DESKTOP_TOOLS,
      value: desktopEditTool,
      ariaLabel: 'Color-page tools',
      onSelect: (id) => {
        desktopEditTool = id;
        rerender();
        if (id === 'scopes' && lastPaintedImg) {
          drawRgbHistogram(histCanvas, lastPaintedImg, store.editOverlays.beforeAfter ? null : activeServerHistogram);
          drawRgbParade(paradeCanvas, lastPaintedCanvas || lastPaintedImg);
        }
      },
    }),
    el('div', { class: 'edit-tool-scroll' }, renderDesktopToolBody())
  );

  const scopesBay = el(
    'section',
    { class: 'resolve-bay resolve-bay-scopes', 'data-testid': 'edit-bay-scopes' },
    el(
      'div',
      { class: 'resolve-bay-head' },
      el('span', { class: 'resolve-bay-title' }, 'Scopes'),
      SegmentedBar({
        role: 'group',
        ariaLabel: 'Scope mode',
        value: scopeMode,
        items: [
          { id: 'split', label: 'Both' },
          { id: 'hist', label: 'Hist' },
          { id: 'parade', label: 'Parade' },
        ],
        onSelect: (id) => {
          scopeMode = /** @type {any} */ (id);
          rerender();
          if (lastPaintedImg) {
            drawRgbHistogram(histCanvas, lastPaintedImg, store.editOverlays.beforeAfter ? null : activeServerHistogram);
            drawRgbParade(paradeCanvas, lastPaintedCanvas || lastPaintedImg);
          }
        },
      })
    ),
    renderScopesBody(false)
  );

  const resolveConsole = el(
    'div',
    { class: 'resolve-console', 'data-testid': 'edit-resolve-console' },
    balanceBay,
    primariesBay,
    toolsBay,
    scopesBay
  );

  return el(
    'div',
    { class: 'edit-workspace', 'data-testid': 'view-edit' },
    loupe,
    filmstrip,
    resolveConsole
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

