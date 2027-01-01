// @ts-check
import { beginWorking, closeModal, el, openModal, plural } from '../dom.js';
import { icon } from '../icons.js';
import { INITIAL_EDIT_DELTA } from '../state.js';
import { FieldRow, SegmentedBar, StatusBadge } from '../components/index.js';
import { ColorBalanceWheel, HardwareFader, ToolTabBar, drawRgbParade } from '../components/fader.js';
import { drawRgbHistogram, renderLoupeDetailView } from '../loupe.js';
import { renderAssetInspectorBody } from './catalog.js';
import { buildFaceRegionHandlers, getPeopleLoupeState, renderFacesInspector } from './people.js';

/** @type {string | null} */
let activePreviewAssetId = null;
/** @type {string | null} */
let activePreviewUrl = null;
/** @type {{ r?: number[], g?: number[], b?: number[], luma?: number[] } | number[] | null} */
let activeServerHistogram = null;
/** @type {{ ev_delta: number, contrast: number, saturation: number, rotation_deg: number, wb_temp_k: number, wb_tint: number }} */
let bakedCanvasDelta = { ev_delta: 0, contrast: 0, saturation: 0, rotation_deg: 0, wb_temp_k: 5500, wb_tint: 0 };
/** @type {{ ev_delta: number, contrast: number, saturation: number, rotation_deg: number, wb_temp_k: number, wb_tint: number }} */
let serverPreviewDelta = { ev_delta: 0, contrast: 0, saturation: 0, rotation_deg: 0, wb_temp_k: 5500, wb_tint: 0 };
/** @type {string | null} */
let probedAssetId = null;
/** @type {string | null} */
let heldSpeedKey = null;
/** @type {string | null} */
let speedHudText = null;
/** @type {string} */
let desktopEditTool = 'adjust';
/** @type {string} */
let lastEditVariant = 'master';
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
 *   refreshPeople?: () => Promise<void>,
 *   rerender: () => void,
 *   onOpenConflictCompare?: (assetId: string) => void,
 * }} ctx
 * @returns {HTMLElement}
 */
export function renderEditView(ctx) {
  const { store, bridge, refreshCatalog, refreshPeople, rerender, onOpenConflictCompare } = ctx;
  const assets = store.assets || [];
  const active = assets.find((a) => a.asset_id === store.activeAssetId) || assets[0] || null;
  if (active && !store.activeAssetId) store.activeAssetId = active.asset_id;
  if ((store.editVariant || 'master') !== lastEditVariant) {
    lastEditVariant = store.editVariant || 'master';
    probedAssetId = null;
    activePreviewUrl = null;
  }
  const zeroDelta = () => ({ ev_delta: 0, contrast: 0, saturation: 0, rotation_deg: 0, wb_temp_k: 5500, wb_tint: 0 });
  const deltaSnapshot = (/** @type {any} */ d) => ({
    ev_delta: Number(d?.ev_delta || 0),
    contrast: Number(d?.contrast || 0),
    saturation: Number(d?.saturation || 0),
    rotation_deg: Number(d?.rotation_deg || 0),
    wb_temp_k: Number(d?.wb_temp_k ?? 5500),
    wb_tint: Number(d?.wb_tint ?? 0),
  });
  const applyServerDelta = (/** @type {any} */ raw) => {
    if (!raw || typeof raw !== 'object') return false;
    const next = /** @type {any} */ ({ ...INITIAL_EDIT_DELTA });
    for (const [k, v] of Object.entries(raw)) {
      if (v !== null && v !== undefined && !(Array.isArray(v) && v.length === 0)) {
        next[k] = v;
      }
    }
    store.editDelta = next;
    bakedCanvasDelta = deltaSnapshot(next);
    return true;
  };
  const findPlanDelta = (/** @type {any} */ res, /** @type {'before' | 'after'} */ field) => {
    if (!active) return null;
    const items = res?.plan?.items || [];
    const variant = store.editVariant || 'master';
    const hit = items.find((/** @type {any} */ it) => it.asset_id === active.asset_id && (!it.variant_id || it.variant_id === variant))
      || items.find((/** @type {any} */ it) => it.asset_id === active.asset_id);
    return hit ? hit[field] || null : null;
  };

  if (active && activePreviewAssetId !== active.asset_id) {
    activePreviewAssetId = active.asset_id;
    activePreviewUrl = null;
    activeServerHistogram = null;
    store.editDelta = { ...INITIAL_EDIT_DELTA };
    bakedCanvasDelta = zeroDelta();
    serverPreviewDelta = zeroDelta();
    store.editVariant = 'master';
  }
  const activeVariants = active?.variants?.length ? active.variants : [{ variant_id: 'master', name: 'Master', is_master: true }];
  if (!activeVariants.some((/** @type {any} */ v) => v.variant_id === store.editVariant)) {
    store.editVariant = 'master';
  }
  if (active && probedAssetId !== active.asset_id) {
    probedAssetId = active.asset_id;
    const targetAssetId = active.asset_id;
    bridge.editApply({
      asset_ids: [targetAssetId],
      variant: store.editVariant || 'master',
      patch: {},
      dry_run: true,
    }).then((res) => {
      if (activePreviewAssetId !== targetAssetId) return;
      const before = findPlanDelta(res, 'before');
      if (before && Object.keys(before).length > 0 && applyServerDelta(before)) {
        rerender();
      }
    }).catch(() => {});
  }

  const histCanvas = /** @type {HTMLCanvasElement} */ (
    el('canvas', { class: 'histogram-canvas', width: '296', height: '84', 'data-testid': 'edit-histogram' })
  );
  const paradeCanvas = /** @type {HTMLCanvasElement} */ (
    el('canvas', { class: 'parade-canvas', width: '296', height: '96', 'data-testid': 'edit-parade' })
  );
  /** @type {HTMLCanvasElement | null} */
  let lastPaintedCanvas = null;
  /** @type {HTMLElement | null} */
  let modCountBadge = null;

  const fetchPreview = async (/** @type {boolean} */ showWorking = true) => {
    if (!active) return;
    const reqDelta = deltaSnapshot(store.editDelta);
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

  const buildFilterStr = (/** @type {any} */ d, /** @type {any} */ base) => {
    const relEv = Number(d.ev_delta || 0) - base.ev_delta;
    const bright = Math.max(0.2, Math.min(2.5, Math.pow(2, relEv)));
    const bakedCont = Math.max(0.2, 1 + base.contrast / 100);
    const curCont = Math.max(0.2, 1 + Number(d.contrast || 0) / 100);
    const cont = Math.max(0.2, Math.min(2.5, curCont / bakedCont));
    const bakedSat = Math.max(0.05, 1 + base.saturation / 100);
    const curSat = Math.max(0, 1 + Number(d.saturation || 0) / 100);
    const sat = Math.max(0, Math.min(2.5, curSat / bakedSat));
    const relTemp = Number(d.wb_temp_k ?? 5500) - (base.wb_temp_k ?? 5500);
    const relTint = Number(d.wb_tint ?? 0) - (base.wb_tint ?? 0);
    const parts = [];
    if (Math.abs(bright - 1) >= 0.005) parts.push(`brightness(${bright.toFixed(2)})`);
    if (Math.abs(cont - 1) >= 0.005) parts.push(`contrast(${cont.toFixed(2)})`);
    if (Math.abs(sat - 1) >= 0.005) parts.push(`saturate(${sat.toFixed(2)})`);
    if (relTemp > 100) parts.push(`sepia(${Math.min(0.42, (relTemp / 6500) * 0.42).toFixed(2)})`);
    const hueDeg = (relTemp < -100 ? Math.max(-22, (relTemp / 3500) * 18) : (relTemp > 100 ? -4 : 0)) + (Math.abs(relTint) >= 2 ? relTint * 0.25 : 0);
    if (Math.abs(hueDeg) >= 0.5) parts.push(`hue-rotate(${hueDeg.toFixed(1)}deg)`);
    return parts.join(' ');
  };

  const previewClientFilter = () => {
    const canvas = /** @type {HTMLCanvasElement | null} */ (document.querySelector('[data-testid="loupe-canvas"]'));
    if (!canvas) return;
    if (modCountBadge) {
      const primaries = ADJUST_PARAMS.filter((p) => p.group === 'tone' || p.group === 'presence');
      const cnt = primaries.filter((p) => Math.abs(Number(store.editDelta[p.key] ?? p.defVal) - p.defVal) > 1e-4).length;
      modCountBadge.textContent = cnt ? `${cnt} active` : 'Neutral';
    }
    if (store.editOverlays.beforeAfter) {
      canvas.style.filter = '';
      canvas.style.transform = '';
      drawRgbParade(paradeCanvas, lastPaintedCanvas || canvas);
      return;
    }
    canvas.style.filter = buildFilterStr(store.editDelta, bakedCanvasDelta);
    const relRot = Number(store.editDelta.rotation_deg || 0) - bakedCanvasDelta.rotation_deg;
    canvas.style.transform = Math.abs(relRot) > 0.05 ? `rotate(${relRot.toFixed(1)}deg)` : '';
    const paradeSrc = lastPaintedCanvas || canvas;
    drawRgbParade(paradeCanvas, paradeSrc, canvas.style.filter);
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

  const buildEditPatch = () => {
    const tc = store.editDelta.tone_curve;
    return {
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
      tone_curve: Array.isArray(tc) && tc.length >= 2
        ? { op: 'set', value: tc.map((p) => ({ x: Number(p.x), y: Number(p.y) })) }
        : { op: 'clear' },
    };
  };

  const applyEditPatch = async (/** @type {boolean} */ dryRun = false, /** @type {HTMLElement | null} */ btn = null) => {
    const w = beginWorking(dryRun ? 'Planning edit batch...' : 'Applying edit batch...', btn);
    try {
      const res = await bridge.editApply({
        asset_ids: targetIds,
        variant: store.editVariant || 'master',
        patch: buildEditPatch(),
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
            const res = await bridge.editAutoLevel({ asset_ids: targetIds, variant: store.editVariant || 'master', auto_wb: true });
            const bRes = await bridge.listEditBatches();
            store.editBatches = bRes.batches || [];
            const after = findPlanDelta(res, 'after');
            if (after) applyServerDelta(after);
            activePreviewUrl = null;
            activeServerHistogram = null;
            serverPreviewDelta = zeroDelta();
            await refreshCatalog();
            rerender();
            w.done('Auto-Level & WB applied', 'ok');
          } catch (err) { w.fail(err); }
        },
      },
      icon('sparkles', 14),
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

  // Bay 2: Collapsible Primaries Console (Tone + Presence)
  const renderPrimariesBay = () => {
    const primaries = ADJUST_PARAMS.filter((p) => p.group === 'tone' || p.group === 'presence');
    const modCount = primaries.filter((p) => Math.abs(Number(store.editDelta[p.key] ?? p.defVal) - p.defVal) > 1e-4).length;
    modCountBadge = el('span', { class: 'muted num', style: { fontSize: '11px' } }, modCount ? `${modCount} active` : 'Neutral');
    return el(
      'details',
      { class: 'resolve-bay', open: true, 'data-testid': 'edit-card-light' },
      el(
        'summary',
        { class: 'resolve-bay-head' },
        el(
          'span',
          {
            class: 'resolve-bay-title',
            'data-testid': 'edit-tool-light',
          },
          'Light'
        ),
        modCountBadge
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
    const W = 320;
    const H = 96;

    const svg = document.createElementNS(SVG_NS, 'svg');
    svg.setAttribute('viewBox', `0 0 ${W} ${H}`);
    svg.setAttribute('class', 'curve-svg');
    svg.setAttribute('aria-label', 'Tone curve');

    for (const frac of [0.25, 0.5, 0.75]) {
      const gx = (W * frac).toFixed(1);
      const gy = (H * frac).toFixed(1);
      const vl = document.createElementNS(SVG_NS, 'line');
      vl.setAttribute('x1', gx); vl.setAttribute('y1', '0'); vl.setAttribute('x2', gx); vl.setAttribute('y2', String(H));
      vl.setAttribute('class', 'curve-grid');
      const hl = document.createElementNS(SVG_NS, 'line');
      hl.setAttribute('x1', '0'); hl.setAttribute('y1', gy); hl.setAttribute('x2', String(W)); hl.setAttribute('y2', gy);
      hl.setAttribute('class', 'curve-grid');
      svg.appendChild(vl);
      svg.appendChild(hl);
    }

    const diag = document.createElementNS(SVG_NS, 'line');
    diag.setAttribute('x1', '0'); diag.setAttribute('y1', String(H)); diag.setAttribute('x2', String(W)); diag.setAttribute('y2', '0');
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
        [W * 0.25, (1 - sY) * H],
        [W * 0.75, (1 - hY) * H],
        [W, 0],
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
      areaPath.setAttribute('d', `${d} L ${W} ${H} Z`);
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
      el('div', { class: 'tool-subhead' }, el('span', null, 'Parametric Tone Curve'), el('span', { class: 'muted num' }, 'RGB')),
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
            class: 'btn btn-sm',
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
          icon('crop', 14),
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
            class: 'btn btn-sm',
            'data-testid': 'edit-match-look-btn',
            onClick: async (/** @type {MouseEvent} */ ev) => {
              if (!active) return;
              const w = beginWorking('Matching look across selection...', /** @type {HTMLElement} */ (ev.currentTarget));
              try {
                const res = await bridge.editMatchLook({
                  hero_asset_id: active.asset_id,
                  asset_ids: targetIds,
                  variant: store.editVariant || 'master',
                  look_profile_id: lookPresetId.trim() || undefined,
                  smooth_bursts: true,
                });
                const bRes = await bridge.listEditBatches();
                store.editBatches = bRes.batches || [];
                const after = findPlanDelta(res, 'after');
                if (after) applyServerDelta(after);
                activePreviewUrl = null;
                activeServerHistogram = null;
                serverPreviewDelta = zeroDelta();
                await refreshCatalog();
                rerender();
                w.done('Matched look across selection', 'ok');
              } catch (err) { w.fail(err); }
            },
          },
          icon('sparkles', 14),
          el('span', null, 'Match Look from Hero')
        )
      )
    );
  };

  const activeConflicts = (store.conflicts || []).filter((c) => active && c.asset_id === active.asset_id);
  const variantList = active?.variants?.length ? active.variants : [{ variant_id: 'master', name: 'Master', is_master: true }];
  const variantSel = (variantList.length > 1 || activeConflicts.length > 0)
    ? el(
        'select',
        {
          class: 'loupe-variant-select',
          style: { maxWidth: '170px', marginLeft: '6px' },
          'aria-label': 'Edit variant',
          'data-testid': 'edit-variant-select',
          onChange: (/** @type {Event} */ e) => {
            store.editVariant = /** @type {HTMLSelectElement} */ (e.target).value || 'master';
            probedAssetId = null;
            activePreviewUrl = null;
            rerender();
          },
        },
        ...variantList.map((/** @type {any} */ v) => {
          const baseLbl = v.name || v.variant_id;
          const lbl = v.variant_id === 'master' && activeConflicts.length > 0
            ? `${baseLbl} · ${plural(activeConflicts.length, 'alternate')}`
            : baseLbl;
          return el('option', { value: v.variant_id, selected: (store.editVariant || 'master') === v.variant_id }, lbl);
        })
      )
    : null;

  // Panel 5: History, Variant Conflicts & Batch Undo
  const batches = store.editBatches || [];
  const renderHistoryPanel = () =>
    el(
      'div',
      { class: 'tool-panel col', 'data-testid': 'edit-card-history' },
      activeConflicts.length > 0
        ? el(
            'div',
            { class: 'history-row', 'data-testid': 'edit-conflict-row' },
            StatusBadge({ text: `${plural(activeConflicts.length, 'Conflict')}`, tone: 'warn' }),
            el('button', {
              type: 'button',
              class: 'btn btn-xs btn-primary',
              'data-testid': 'edit-conflict-compare-btn',
              onClick: () => active && onOpenConflictCompare && onOpenConflictCompare(active.asset_id),
            }, 'Compare A / B')
          )
        : null,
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
                      const [bRes, probeRes] = await Promise.all([
                        bridge.listEditBatches(),
                        active
                          ? bridge.editApply({
                              asset_ids: [active.asset_id],
                              variant: store.editVariant || 'master',
                              patch: {},
                              dry_run: true,
                            }).catch(() => null)
                          : Promise.resolve(null),
                      ]);
                      store.editBatches = bRes.batches || [];
                      const curBefore = findPlanDelta(probeRes, 'before');
                      if (curBefore) applyServerDelta(curBefore);
                      activePreviewUrl = null;
                      activeServerHistogram = null;
                      serverPreviewDelta = zeroDelta();
                      await refreshCatalog();
                      rerender();
                      w.done(`Undid batch ${b.batch_id}`, 'ok');
                    } catch (err) { w.fail(err); }
                  },
                },
                icon('undo', 14),
                el('span', null, 'Undo')
              )
            : StatusBadge({ text: 'Reverted', tone: 'muted' })
        )
      )),
      !batches.length ? el('div', { class: 'muted', style: { fontSize: '12px' } }, 'No edit batches recorded yet.') : null
    );

  const { people, faceRegions, activeRegionId, addFaceMode } = getPeopleLoupeState(store, active);
  const faceHandlers = buildFaceRegionHandlers({
    store,
    bridge,
    active,
    people,
    refreshPeople: refreshPeople || (async () => {}),
    rerender,
  });

  const loupe = active
    ? renderLoupeDetailView({
        asset: active,
        bridge,
        zoomMode: store.loupeZoom,
        pan: store.loupePan,
        delta: store.editDelta,
        previewSrcOverride: activePreviewUrl,
        beforeAfter: store.editOverlays.beforeAfter,
        showClipping: store.editOverlays.clipping,
        showCrop: store.editOverlays.crop,
        cropAspect: selectedAspect,
        showFaces: store.editOverlays.faces,
        addFaceMode,
        speedHudText,
        faceRegions,
        selectedRegionId: activeRegionId,
        people,
        hideTopBar: true,
        ...faceHandlers,
        onZoomChange: (z) => {
          store.loupeZoom = z;
          if (z === 'fit') store.loupePan = { x: 0, y: 0 };
          rerender();
        },
        onPanChange: (p) => {
          store.loupePan = p;
        },
        onToggleOverlay: (key) => {
          /** @type {any} */ (store.editOverlays)[key] = !/** @type {any} */ (store.editOverlays)[key];
          rerender();
        },
        onImagePainted: (_canvas, img) => {
          if (store.editOverlays.clipping) {
            const snapCanvas = document.createElement('canvas');
            snapCanvas.width = _canvas.width;
            snapCanvas.height = _canvas.height;
            snapCanvas.getContext('2d')?.drawImage(_canvas, 0, 0);
            lastPaintedCanvas = snapCanvas;
          } else {
            lastPaintedCanvas = _canvas;
          }
          if (store.editOverlays.beforeAfter) {
            bakedCanvasDelta = zeroDelta();
          } else if (activePreviewUrl) {
            bakedCanvasDelta = { ...serverPreviewDelta };
          } else {
            bakedCanvasDelta = deltaSnapshot(store.editDelta);
          }
          drawRgbHistogram(histCanvas, img, activePreviewUrl && !store.editOverlays.beforeAfter ? activeServerHistogram : null);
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

  const openExportModal = () => {
    const ids = targetIds.length ? targetIds : (active ? [active.asset_id] : []);
    if (!ids.length) return;
    const destIn = /** @type {HTMLInputElement} */ (
      el('input', { type: 'text', placeholder: '/tmp/exported or file:///path/to/dir', 'data-testid': 'edit-export-dest-input' })
    );
    const savedPreset = (store.workspaceDocs || []).find((d) => d.namespace === 'edit' && d.doc_id === 'export-preset');
    const fmtSel = /** @type {HTMLSelectElement} */ (
      el(
        'select',
        { 'data-testid': 'edit-export-format-select' },
        el('option', { value: 'jpeg', selected: savedPreset?.payload?.format === 'jpeg' }, 'JPEG (8-bit sRGB)'),
        el('option', { value: 'png', selected: savedPreset?.payload?.format === 'png' }, 'PNG (8-bit sRGB)'),
        el('option', { value: 'tiff', selected: savedPreset?.payload?.format === 'tiff' }, 'TIFF (8-bit sRGB)')
      )
    );
    const applyChk = /** @type {HTMLInputElement} */ (
      el('input', { type: 'checkbox', checked: true, 'data-testid': 'edit-export-apply-chk' })
    );
    const outEl = el('div', { class: 'muted mono', 'data-testid': 'edit-export-summary' });
    openModal({
      title: `Export Edited File (${ids.length})`,
      testId: 'edit-export-modal',
      body: el(
        'div',
        { class: 'col' },
        el('label', { class: 'field' }, 'Destination Folder / URI', destIn),
        el('label', { class: 'field' }, 'Format', fmtSel),
        el('label', { class: 'check' }, applyChk, 'Apply current edits before export'),
        el(
          'div',
          { class: 'row' },
          el(
            'button',
            {
              type: 'button',
              class: 'btn btn-primary',
              'data-testid': 'edit-export-run-btn',
              onClick: async (/** @type {MouseEvent} */ ev) => {
                const rawDest = destIn.value.trim();
                if (!rawDest) {
                  outEl.textContent = 'Enter a destination directory or file:// URI';
                  return;
                }
                const variant = store.editVariant || 'master';
                const w = beginWorking('Exporting edited files...', /** @type {HTMLElement} */ (ev.currentTarget));
                try {
                  if (applyChk.checked) {
                    await bridge.editApply({
                      asset_ids: ids,
                      variant,
                      patch: buildEditPatch(),
                      dry_run: false,
                    });
                    const bRes = await bridge.listEditBatches();
                    store.editBatches = bRes.batches || [];
                  }
                  const res = await bridge.publishCatalog({
                    asset_ids: ids,
                    variant,
                    destination_uri: rawDest.startsWith('/') ? `file://${rawDest}` : rawDest,
                    format: fmtSel.value,
                    offline_policy: 'use_proxy',
                    force: true,
                    dry_run: false,
                  });
                  const count = res.report?.published ?? 0;
                  bridge.upsertWorkspaceDoc('edit', 'export-preset', { schema_version: 1, payload: { format: fmtSel.value } })
                    .then((doc) => {
                      const list = (store.workspaceDocs || []).filter((d) => !(d.namespace === 'edit' && d.doc_id === 'export-preset'));
                      list.push(doc);
                      store.workspaceDocs = list;
                    })
                    .catch(() => {});
                  outEl.textContent = `Exported ${plural(count, 'file')} as ${fmtSel.value.toUpperCase()} to ${rawDest}`;
                  w.done(`Exported ${plural(count, 'file')}`, 'ok');
                } catch (err) {
                  outEl.textContent = `Error: ${/** @type {Error} */ (err).message}`;
                  w.fail(err);
                }
              },
            },
            icon('export', 14),
            el('span', null, 'Export Files')
          ),
          el('button', { type: 'button', class: 'btn', onClick: () => closeModal() }, 'Close')
        ),
        outEl
      ),
    });
  };

  const makeActionButtons = (/** @type {boolean} */ compact = false) =>
    el(
      'div',
      compact ? { class: 'mobile-edit-actions' } : { class: 'row', style: { width: '100%', justifyContent: 'space-between', flexWrap: 'nowrap', gap: '6px' } },
      el('button', {
        type: 'button',
        class: `btn ${compact ? 'btn-xs' : 'btn-sm'} btn-ghost`,
        'data-testid': 'edit-reset-btn',
        onClick: () => {
          store.editDelta = { ...INITIAL_EDIT_DELTA };
          activePreviewUrl = null;
          activeServerHistogram = null;
          serverPreviewDelta = zeroDelta();
          bakedCanvasDelta = zeroDelta();
          rerender();
        },
      }, icon('reset', 14), el('span', null, 'Reset')),
      el('button', { type: 'button', class: `btn ${compact ? 'btn-xs' : 'btn-sm'}`, 'data-testid': 'edit-export-btn', onClick: openExportModal }, icon('export', 14), el('span', null, 'Export')),
      el('button', { type: 'button', class: `btn ${compact ? 'btn-xs' : 'btn-sm'} btn-primary`, 'data-testid': 'edit-apply-batch-btn', onClick: (/** @type {MouseEvent} */ ev) => applyEditPatch(false, /** @type {HTMLElement} */ (ev.currentTarget)) }, icon('check', 14), el('span', { class: 'num' }, `Apply (${targetIds.length || assets.length})`))
    );

  const filmstripItems = assets.slice(0, 60).map((a) => {
    const fImg = el('img', { src: bridge.mediaUrl('thumb', a.asset_id), alt: a.primary_filename || a.short_id, loading: 'lazy' });
    const fFb = el('span', { class: 'muted', style: { fontSize: '10px' }, hidden: true }, 'No preview');
    fImg.addEventListener('error', () => {
      fImg.hidden = true;
      fFb.hidden = false;
    });
    return el(
      'button',
      {
        type: 'button',
        class: `filmstrip-item ${a.asset_id === active?.asset_id ? 'active' : ''}`,
        'aria-label': a.primary_filename || a.short_id,
        onClick: () => {
          store.setSingleSelection(a.asset_id);
          rerender();
        },
      },
      fImg,
      fFb,
      (a.variant_conflicts || []).length > 0
        ? el('span', { class: 'conflict-dot', style: { position: 'absolute', top: '4px', right: '4px' }, title: 'Concurrent edit conflict' })
        : null
    );
  });

  const renderScopesBody = (/** @type {boolean} */ forceBoth = false) => {
    const mode = forceBoth ? 'split' : scopeMode;
    return el(
      'div',
      { class: 'scopes-body' },
      mode !== 'parade'
        ? el(
            'div',
            { class: 'scope-card' },
            el('div', { class: 'scope-label' }, el('span', null, 'RGB Histogram'), el('span', { class: 'num' }, 'Display-P3')),
            histCanvas
          )
        : null,
      mode !== 'hist'
        ? el(
            'div',
            { class: 'scope-card' },
            el('div', { class: 'scope-label' }, el('span', null, 'RGB Parade'), el('span', { class: 'num' }, 'IRE 0-100')),
            paradeCanvas
          )
        : null
    );
  };

  // Mobile Darkroom / Color-Page Deck
  if (store.breakpoint === 'mobile') {
    const extraTools = [
      { id: 'curve', label: 'Curve', testId: 'edit-tool-curve' },
      { id: 'looks', label: 'Looks', testId: 'edit-tool-looks' },
      { id: 'scopes', label: 'Scopes', testId: 'edit-tool-scopes' },
      { id: 'history', label: 'History', testId: 'edit-tool-history' },
      { id: 'info', label: 'Info', testId: 'edit-tool-info' },
      { id: 'faces', label: 'Faces', testId: 'edit-tool-faces' },
    ];
    const activeExtra = extraTools.find((t) => t.id === mobileEditTab);
    const openMobileToolsSheet = () => {
      openModal({
        title: 'Edit Tools',
        testId: 'edit-mobile-tools-modal',
        variant: 'sheet',
        body: el(
          'div',
          { class: 'col', style: { gap: '8px' } },
          ...extraTools.map((t) =>
            el(
              'button',
              {
                type: 'button',
                class: `btn ${mobileEditTab === t.id ? 'btn-primary' : ''}`,
                'data-testid': t.testId,
                onClick: () => {
                  mobileEditTab = t.id;
                  closeModal();
                  rerender();
                },
              },
              t.label
            )
          )
        ),
      });
    };

    const mobileTabs = SegmentedBar({
      role: 'tablist',
      ariaLabel: 'Edit panels',
      className: 'mobile-edit-tabs',
      testId: 'mobile-edit-tabs',
      value: activeExtra ? 'tools' : mobileEditTab,
      items: [
        { id: 'adjust', label: 'Adjust', testId: 'edit-mobile-tab-adjust' },
        { id: 'wheel', label: 'Wheel', testId: 'edit-mobile-tab-wheel' },
        { id: 'crop', label: 'Crop', testId: 'edit-mobile-tab-crop' },
        { id: 'tools', label: activeExtra ? `${activeExtra.label} \u25be` : 'Tools \u25be', testId: 'edit-mobile-tools-btn' },
      ],
      onSelect: (id) => {
        if (id === 'tools') {
          openMobileToolsSheet();
          return;
        }
        mobileEditTab = id;
        rerender();
      },
    });

    const activeSpec = ADJUST_PARAMS.find((p) => p.key === mobileParamKey) || ADJUST_PARAMS[2];
    const adjustDeck = el(
      'div',
      { class: 'mobile-adjust-deck col', style: { gap: '8px' } },
      el(
        'div',
        { class: 'mobile-adjust-head' },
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
              el('span', { class: 'param-pill-val num' }, isMod ? p.fmt(cur) : '')
            );
          })
        ),
        makeAutoBtn()
      ),
      makeProSlider(activeSpec, { large: true, showTicks: true })
    );

    const makeMobileWheelDeck = () => {
      const { wheelEl, tempFader, tintFader } = makeWheelAndFaders(true);
      return el(
        'div',
        { class: 'mobile-deck-body col', style: { gap: '6px' } },
        el('div', { class: 'row-between' }, el('span', { class: 'resolve-bay-title' }, 'White Balance'), makeAutoBtn()),
        wheelEl,
        tempFader,
        tintFader
      );
    };

    const mobileDrawer =
      mobileEditTab === 'wheel'
        ? makeMobileWheelDeck()
        : mobileEditTab === 'scopes'
          ? el('div', { class: 'mobile-deck-body col', style: { gap: '6px' } }, renderScopesBody(true))
          : mobileEditTab === 'curve'
            ? el('div', { class: 'mobile-deck-body' }, renderCurvePanel())
            : mobileEditTab === 'crop'
              ? el('div', { class: 'mobile-deck-body' }, renderCropPanel())
              : mobileEditTab === 'looks'
                ? el('div', { class: 'mobile-deck-body' }, renderLooksPanel())
                : mobileEditTab === 'history'
                  ? el('div', { class: 'mobile-deck-body' }, renderHistoryPanel())
                  : mobileEditTab === 'info'
                    ? el('div', { class: 'mobile-deck-body', 'data-testid': 'edit-card-info' }, renderAssetInspectorBody({ store, bridge, active, refreshCatalog, rerender, onOpenConflict: onOpenConflictCompare }))
                    : mobileEditTab === 'faces'
                      ? el('div', { class: 'mobile-deck-body' }, renderFacesInspector({ store, bridge, refreshPeople: refreshPeople || (async () => {}), refreshCatalog, rerender }))
                      : adjustDeck;

    const mobileFilmstrip = el(
      'div',
      { class: 'filmstrip', 'data-testid': 'edit-filmstrip' },
      ...filmstripItems
    );

    return el(
      'div',
      { class: 'edit-workspace edit-workspace-mobile', 'data-testid': 'view-edit' },
      loupe,
      mobileFilmstrip,
      mobileTabs,
      el('div', { class: 'mobile-edit-deck' }, mobileDrawer),
      makeActionButtons(true)
    );
  }

  const filmstrip = el(
    'div',
    { class: 'filmstrip', 'data-testid': 'edit-filmstrip' },
    ...filmstripItems
  );

  const editFooter = el(
    'div',
    { class: 'edit-footer', 'data-testid': 'edit-footer' },
    makeActionButtons(false)
  );

  // Desktop Unified 280px Right Grading Inspector (Tool Switcher at Top + Collapsible Adjust Sections)
  const isNarrowDesktop = (typeof window !== 'undefined' ? window.innerWidth : 1440) <= 1240;
  if (!isNarrowDesktop && desktopEditTool === 'scopes') desktopEditTool = 'adjust';
  const DESKTOP_TOOLS = [
    { id: 'adjust', label: 'Adjust', icon: 'edit', testId: 'edit-tool-adjust' },
    { id: 'curve', label: 'Curve', icon: 'curve', testId: 'edit-tool-curve' },
    { id: 'crop', label: 'Crop', icon: 'crop', testId: 'edit-tool-crop' },
    { id: 'looks', label: 'Looks', icon: 'sparkles', testId: 'edit-tool-looks' },
    { id: 'history', label: 'History', icon: 'undo', count: batches.length + activeConflicts.length, testId: 'edit-tool-history' },
    { id: 'info', label: 'Info', icon: 'info', testId: 'edit-tool-info' },
    { id: 'faces', label: 'Faces', icon: 'faces', testId: 'edit-tool-faces' },
    ...(isNarrowDesktop ? [{ id: 'scopes', label: 'Scopes', icon: 'scopes', testId: 'edit-tool-scopes' }] : []),
  ];

  const { wheelEl, tempFader, tintFader } = makeWheelAndFaders(false);
  const wbResetBtn = el(
    'button',
    {
      type: 'button',
      class: 'btn btn-xs btn-ghost',
      'data-testid': 'edit-wb-reset-btn',
      title: 'Reset White Balance (5500K / 0)',
      'aria-label': 'Reset White Balance',
      onClick: (/** @type {MouseEvent} */ e) => {
        e.preventDefault();
        e.stopPropagation();
        store.editDelta.wb_temp_k = 5500;
        store.editDelta.wb_tint = 0;
        wheelEl.sync?.(5500, 0);
        /** @type {any} */ (tempFader).syncValue?.(5500);
        /** @type {any} */ (tintFader).syncValue?.(0);
        previewClientFilter();
        fetchPreview(false);
      },
    },
    icon('reset', 14)
  );
  const balanceBay = el(
    'details',
    { class: 'resolve-bay', open: true, 'data-testid': 'edit-bay-balance' },
    el(
      'summary',
      { class: 'resolve-bay-head' },
      el('span', { class: 'resolve-bay-title' }, 'Balance'),
      el('div', { class: 'row', style: { gap: '4px', flexWrap: 'nowrap' }, onClick: (/** @type {MouseEvent} */ e) => e.stopPropagation() }, wbResetBtn, makeAutoBtn())
    ),
    el(
      'div',
      { class: 'resolve-bay-body' },
      wheelEl,
      el('div', { class: 'wheel-faders' }, tempFader, tintFader)
    )
  );

  const primariesBay = renderPrimariesBay();

  const scopesBay = !isNarrowDesktop
    ? el(
        'details',
        { class: 'resolve-bay resolve-bay-scopes', open: true, 'data-testid': 'edit-bay-scopes' },
        el(
          'summary',
          { class: 'resolve-bay-head' },
          el('span', { class: 'resolve-bay-title' }, 'Scopes'),
          el(
            'div',
            { onClick: (/** @type {MouseEvent} */ e) => e.stopPropagation() },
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
              },
            })
          )
        ),
        renderScopesBody(false)
      )
    : null;

  const renderDesktopInspectorBody = () => {
    if (desktopEditTool === 'curve') return el('div', { class: 'edit-tool-scroll' }, renderCurvePanel());
    if (desktopEditTool === 'crop') return el('div', { class: 'edit-tool-scroll' }, renderCropPanel());
    if (desktopEditTool === 'looks') return el('div', { class: 'edit-tool-scroll' }, renderLooksPanel());
    if (desktopEditTool === 'history') return el('div', { class: 'edit-tool-scroll' }, renderHistoryPanel());
    if (desktopEditTool === 'info') return el('div', { class: 'edit-tool-scroll', 'data-testid': 'edit-card-info' }, renderAssetInspectorBody({ store, bridge, active, refreshCatalog, rerender, onOpenConflict: onOpenConflictCompare }));
    if (desktopEditTool === 'faces') return el('div', { class: 'edit-tool-scroll' }, renderFacesInspector({ store, bridge, refreshPeople: refreshPeople || (async () => {}), refreshCatalog, rerender }));
    if (desktopEditTool === 'scopes') return el('div', { class: 'edit-tool-scroll' }, renderScopesBody(true));
    return el('div', { class: 'col', style: { gap: '0' } }, primariesBay, balanceBay, scopesBay);
  };

  const resolveConsole = el(
    'div',
    { class: 'resolve-console', 'data-testid': 'edit-resolve-console' },
    ToolTabBar({
      items: DESKTOP_TOOLS,
      value: desktopEditTool,
      ariaLabel: 'Edit inspector tools',
      onSelect: (id) => {
        desktopEditTool = id;
        rerender();
      },
    }),
    el('div', { class: 'edit-inspector-scroll' }, renderDesktopInspectorBody())
  );

  return el(
    'div',
    { class: 'edit-workspace', 'data-testid': 'view-edit' },
    loupe,
    filmstrip,
    resolveConsole,
    editFooter
  );
}

/**
 * Build Detail / Edit topbar left & right elements for `#app-header`.
 * @param {{ store: import('../state.js').AppStore, renderApp: () => void, onBack: () => void }} ctx
 * @returns {{ start: (HTMLElement | null)[], tools: (HTMLElement | null)[] }}
 */
export function renderEditHeader(ctx) {
  const { store, renderApp, onBack } = ctx;
  const assets = store.assets || [];
  const active = assets.find((a) => a.asset_id === store.activeAssetId) || assets[0] || null;
  const activeConflicts = (store.conflicts || []).filter((c) => active && c.asset_id === active.asset_id);
  const variantList = active?.variants?.length ? active.variants : [{ variant_id: 'master', name: 'Master', is_master: true }];
  const variantSel = (variantList.length > 1 || activeConflicts.length > 0)
    ? el(
        'select',
        {
          class: 'header-variant',
          'aria-label': 'Edit variant',
          'data-testid': 'edit-variant-select',
          onChange: (/** @type {Event} */ e) => {
            store.editVariant = /** @type {HTMLSelectElement} */ (e.target).value || 'master';
            renderApp();
          },
        },
        ...variantList.map((/** @type {any} */ v) => {
          const baseLbl = v.name || v.variant_id;
          const lbl = v.variant_id === 'master' && activeConflicts.length > 0
            ? `${baseLbl} \u00b7 ${plural(activeConflicts.length, 'alternate')}`
            : baseLbl;
          return el('option', { value: v.variant_id, selected: (store.editVariant || 'master') === v.variant_id }, lbl);
        })
      )
    : null;
  return {
    start: [
      el(
        'button',
        {
          type: 'button',
          class: 'nav-btn',
          title: 'Back to Library (Esc)',
          'data-testid': 'detail-back-btn',
          onClick: onBack,
        },
        icon('arrow-left', 14),
        el('span', null, 'Library')
      ),
      active ? el('span', { class: 'header-filename truncate', 'data-testid': 'detail-header-filename' }, active.primary_filename || active.short_id || active.asset_id) : null,
      variantSel,
    ],
    tools: active
      ? [
          el(
            'div',
            { class: 'seg-group', role: 'group', 'aria-label': 'Zoom level', 'data-testid': 'loupe-zoom-hud' },
            ...(['fit', '1:1', '2:1'].map((z) =>
              el(
                'button',
                {
                  type: 'button',
                  class: `seg-btn ${store.loupeZoom === z ? 'is-active' : ''}`,
                  'aria-pressed': store.loupeZoom === z ? 'true' : 'false',
                  dataset: { zoom: z },
                  onClick: () => {
                    store.loupeZoom = /** @type {any} */ (z);
                    if (z === 'fit') store.loupePan = { x: 0, y: 0 };
                    renderApp();
                  },
                },
                z.toUpperCase()
              )
            ))
          ),
        ]
      : [],
  };
}

/** @param {string} key @param {boolean} down */
export function setEditHeldKey(key, down) {
  const k = key.toLowerCase();
  if ('qwechsavr'.includes(k)) {
    heldSpeedKey = down ? k : null;
    if (!down) speedHudText = null;
  }
}

