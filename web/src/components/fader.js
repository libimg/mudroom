// @ts-check
import { el } from '../dom.js';
import { icon } from '../icons.js';

/**
 * @typedef {{
 *   key: string,
 *   label: string,
 *   short?: string,
 *   group?: 'wb' | 'tone' | 'presence' | 'crop',
 *   min: number,
 *   max: number,
 *   step: number,
 *   defVal: number,
 *   kind: 'bipolar' | 'temp' | 'tint' | 'sat',
 *   fmt: (v: number) => string,
 * }} FaderSpec
 */

/**
 * Unified icon+label instrument switcher bar (lazy-loaded with Edit).
 * @param {{
 *   items: { id: string, label: string, icon: string, count?: number, testId?: string }[],
 *   value: string,
 *   onSelect: (id: string) => void,
 *   ariaLabel?: string,
 * }} opts
 * @returns {HTMLElement}
 */
export function ToolTabBar(opts) {
  const { items, value, onSelect, ariaLabel = 'Tools' } = opts;
  return el(
    'div',
    { class: 'edit-tool-bar', role: 'tablist', 'aria-label': ariaLabel },
    ...items.map((t) =>
      el(
        'button',
        {
          type: 'button',
          role: 'tab',
          class: `edit-tool-btn ${value === t.id ? 'is-active' : ''}`,
          'aria-selected': value === t.id ? 'true' : 'false',
          'data-testid': t.testId || undefined,
          onClick: () => onSelect(t.id),
        },
        icon(t.icon, 14),
        el('span', null, t.count ? `${t.label} ${t.count}` : t.label)
      )
    )
  );
}

/**
 * Precision milled hardware fader (Darkroom / Halide aesthetic).
 * Supports 0ms client scrubbing, bipolar center detent fill, spectral color ramps,
 * millimeter ruler ticks, keyboard arrows, and double-click/dot reset.
 * @param {{
 *   spec: FaderSpec,
 *   value: number,
 *   onInput: (val: number) => void,
 *   onChange?: () => void,
 *   onReset?: (defVal: number) => void,
 *   large?: boolean,
 *   showTicks?: boolean,
 *   testId?: string,
 * }} opts
 * @returns {HTMLElement}
 */
export function HardwareFader(opts) {
  const { spec, value, onInput, onChange, onReset, large = false, showTicks = false, testId } = opts;
  const { key, label, min, max, step, defVal, kind, fmt } = spec;
  const span = Math.max(1e-6, max - min);
  const toPct = (/** @type {number} */ v) => Math.max(0, Math.min(100, ((v - min) / span) * 100));
  const originPct = toPct(defVal);

  const valSpan = el('span', { class: 'pro-slider-val mono' }, fmt(value));
  const wrap = el('div', {
    class: `pro-slider ${large ? 'pro-slider-lg' : ''}`.trim(),
    'data-kind': kind,
    'data-modified': Math.abs(value - defVal) > 1e-4 ? 'true' : 'false',
  });

  /** @type {HTMLElement | null} */
  let labelBtn = null;
  const syncVisual = (/** @type {number} */ nextVal) => {
    const curPct = toPct(nextVal);
    const fillStart = Math.min(originPct, curPct);
    const fillEnd = Math.max(originPct, curPct);
    wrap.style.setProperty('--cur-pct', `${curPct.toFixed(2)}%`);
    wrap.style.setProperty('--origin-pct', `${originPct.toFixed(2)}%`);
    wrap.style.setProperty('--fill-start', `${fillStart.toFixed(2)}%`);
    wrap.style.setProperty('--fill-end', `${fillEnd.toFixed(2)}%`);
    const isMod = Math.abs(nextVal - defVal) > 1e-4;
    wrap.dataset.modified = isMod ? 'true' : 'false';
    valSpan.textContent = fmt(nextVal);
    if (labelBtn) labelBtn.setAttribute('aria-label', isMod ? `${label}, double-click to reset` : label);
  };

  /** @type {HTMLInputElement} */
  let range;
  const triggerReset = () => {
    range.value = String(defVal);
    syncVisual(defVal);
    onInput(defVal);
    if (onReset) onReset(defVal);
    else if (onChange) onChange();
  };

  range = /** @type {HTMLInputElement} */ (
    el('input', {
      type: 'range',
      class: 'pro-slider-input',
      min: String(min),
      max: String(max),
      step: String(step),
      value: String(value),
      'aria-label': label,
      'data-testid': testId || `edit-slider-${key}`,
      onInput: (/** @type {Event} */ e) => {
        const next = Number(/** @type {HTMLInputElement} */ (e.target).value);
        syncVisual(next);
        onInput(next);
      },
      onChange: () => {
        if (onChange) onChange();
      },
      onDblClick: triggerReset,
    })
  );

  labelBtn = el(
    'button',
    {
      type: 'button',
      class: 'pro-slider-label',
      title: `Double-click label or slider to reset ${label}`,
    },
    label
  );

  const head = el(
    'div',
    { class: 'pro-slider-head', onDblClick: triggerReset },
    labelBtn,
    valSpan
  );

  const isRamp = kind === 'temp' || kind === 'tint' || kind === 'sat';
  const track = el(
    'div',
    { class: 'pro-slider-track' },
    isRamp ? el('div', { class: 'pro-slider-ramp' }) : el('div', { class: 'pro-slider-fill' }),
    min < defVal && defVal < max ? el('div', { class: 'pro-slider-origin' }) : null,
    el('div', { class: 'pro-slider-thumb' })
  );

  const ticks = showTicks
    ? el(
        'div',
        { class: 'pro-slider-ticks', 'aria-hidden': 'true' },
        ...Array.from({ length: 21 }, (_, idx) =>
          el('span', { class: `tick ${idx % 5 === 0 ? 'tick-major' : ''} ${idx === 10 ? 'tick-center' : ''}` })
        )
      )
    : null;

  syncVisual(value);
  wrap.appendChild(head);
  wrap.appendChild(el('div', { class: 'pro-slider-track-wrap' }, track, range));
  if (ticks) wrap.appendChild(ticks);
  /** @type {any} */ (wrap).syncValue = (/** @type {number} */ v) => {
    range.value = String(v);
    syncVisual(v);
  };
  return wrap;
}

const SVG_NS = 'http://www.w3.org/2000/svg';
let wheelSeq = 0;

/**
 * Interactive 2D Color Balance Wheel (Temp x Tint) modeled on DaVinci Resolve Primary Wheels.
 * Maps horizontal axis to `wb_temp_k` (2000K..12000K, center 5500K) and vertical axis to
 * `wb_tint` (-100..+100, center 0). Bi-directionally syncable via `el.sync(tempK, tint)`.
 * @param {{
 *   tempK: number,
 *   tint: number,
 *   onInput: (tempK: number, tint: number) => void,
 *   onChange?: () => void,
 *   onReset?: () => void,
 *   compact?: boolean,
 * }} opts
 * @returns {HTMLElement & { sync?: (tempK: number, tint: number) => void }}
 */
export function ColorBalanceWheel(opts) {
  const { tempK, tint, onInput, onChange, onReset, compact = false } = opts;
  const cx = 80;
  const cy = 80;
  const radius = 64;
  const uid = ++wheelSeq;

  const toNorm = (/** @type {number} */ k, /** @type {number} */ t) => {
    const nx = k >= 5500 ? (k - 5500) / 6500 : (k - 5500) / 3500;
    const ny = -t / 100;
    return [Math.max(-1, Math.min(1, nx)), Math.max(-1, Math.min(1, ny))];
  };

  const fromNorm = (/** @type {number} */ nx, /** @type {number} */ ny) => {
    const rawK = nx >= 0 ? 5500 + nx * 6500 : 5500 + nx * 3500;
    const k = Math.max(2000, Math.min(12000, Math.round(rawK / 50) * 50));
    const t = Math.max(-100, Math.min(100, Math.round(-ny * 100)));
    return [k, t];
  };

  const mkSvg = (/** @type {string} */ tag, /** @type {Record<string, string>} */ attrs = {}) => {
    const n = document.createElementNS(SVG_NS, tag);
    for (const [k, v] of Object.entries(attrs)) n.setAttribute(k, v);
    return n;
  };

  const svg = mkSvg('svg', {
    viewBox: '0 0 160 160',
    class: 'color-wheel-svg',
    'aria-hidden': 'true',
  });

  const defs = mkSvg('defs');
  const idX = `cw-x-${uid}`;
  const idY = `cw-y-${uid}`;
  const idRad = `cw-rad-${uid}`;
  const gradCoolWarm = mkSvg('linearGradient', { id: idX, x1: '0%', y1: '50%', x2: '100%', y2: '50%' });
  gradCoolWarm.appendChild(mkSvg('stop', { offset: '0%', 'stop-color': '#3f7ec9', 'stop-opacity': '0.58' }));
  gradCoolWarm.appendChild(mkSvg('stop', { offset: '50%', 'stop-color': '#808088', 'stop-opacity': '0.08' }));
  gradCoolWarm.appendChild(mkSvg('stop', { offset: '100%', 'stop-color': '#d88642', 'stop-opacity': '0.58' }));

  const gradGreenMag = mkSvg('linearGradient', { id: idY, x1: '50%', y1: '0%', x2: '50%', y2: '100%' });
  gradGreenMag.appendChild(mkSvg('stop', { offset: '0%', 'stop-color': '#c45ca0', 'stop-opacity': '0.52' }));
  gradGreenMag.appendChild(mkSvg('stop', { offset: '50%', 'stop-color': '#808088', 'stop-opacity': '0.05' }));
  gradGreenMag.appendChild(mkSvg('stop', { offset: '100%', 'stop-color': '#4aa874', 'stop-opacity': '0.52' }));

  const gradCenter = mkSvg('radialGradient', { id: idRad, cx: '50%', cy: '50%', r: '50%' });
  gradCenter.appendChild(mkSvg('stop', { offset: '0%', 'stop-color': '#232327', 'stop-opacity': '0.42' }));
  gradCenter.appendChild(mkSvg('stop', { offset: '78%', 'stop-color': '#232327', 'stop-opacity': '0.08' }));
  gradCenter.appendChild(mkSvg('stop', { offset: '100%', 'stop-color': '#111113', 'stop-opacity': '0.28' }));

  defs.appendChild(gradCoolWarm);
  defs.appendChild(gradGreenMag);
  defs.appendChild(gradCenter);
  svg.appendChild(defs);

  // Outer bezel + color field discs
  svg.appendChild(mkSvg('circle', { cx: String(cx), cy: String(cy), r: String(radius + 6), class: 'color-wheel-bezel' }));
  svg.appendChild(mkSvg('circle', { cx: String(cx), cy: String(cy), r: String(radius), fill: `url(#${idX})` }));
  svg.appendChild(mkSvg('circle', { cx: String(cx), cy: String(cy), r: String(radius), fill: `url(#${idY})` }));
  svg.appendChild(mkSvg('circle', { cx: String(cx), cy: String(cy), r: String(radius), fill: `url(#${idRad})`, class: 'color-wheel-rim' }));

  // Crosshair axes & cardinal ticks
  svg.appendChild(mkSvg('line', { x1: String(cx - radius), y1: String(cy), x2: String(cx + radius), y2: String(cy), class: 'color-wheel-axis' }));
  svg.appendChild(mkSvg('line', { x1: String(cx), y1: String(cy - radius), x2: String(cx), y2: String(cy + radius), class: 'color-wheel-axis' }));
  svg.appendChild(mkSvg('circle', { cx: String(cx), cy: String(cy), r: '2.2', class: 'color-wheel-center' }));

  const vecLine = mkSvg('line', { x1: String(cx), y1: String(cy), x2: String(cx), y2: String(cy), class: 'color-wheel-vec' });
  const puckOuter = mkSvg('circle', { cx: String(cx), cy: String(cy), r: '7', class: 'color-wheel-puck' });
  const puckInner = mkSvg('circle', { cx: String(cx), cy: String(cy), r: '2', class: 'color-wheel-puck-dot' });
  svg.appendChild(vecLine);
  svg.appendChild(puckOuter);
  svg.appendChild(puckInner);

  const kReadout = el('span', { class: 'mono num color-wheel-val' }, `${Math.round(tempK)}K`);
  const tReadout = el('span', { class: 'mono num color-wheel-val' }, `${tint > 0 ? `+${Math.round(tint)}` : Math.round(tint)}`);

  let curK = tempK;
  let curT = tint;

  const paintPuck = (/** @type {number} */ k, /** @type {number} */ t) => {
    curK = k;
    curT = t;
    let [nx, ny] = toNorm(k, t);
    const len = Math.hypot(nx, ny);
    if (len > 1) {
      nx /= len;
      ny /= len;
    }
    const px = (cx + nx * (radius - 4)).toFixed(1);
    const py = (cy + ny * (radius - 4)).toFixed(1);
    vecLine.setAttribute('x2', px);
    vecLine.setAttribute('y2', py);
    puckOuter.setAttribute('cx', px);
    puckOuter.setAttribute('cy', py);
    puckInner.setAttribute('cx', px);
    puckInner.setAttribute('cy', py);
    const mod = Math.abs(k - 5500) >= 25 || Math.abs(t) >= 1;
    wrap.dataset.modified = mod ? 'true' : 'false';
    kReadout.textContent = `${Math.round(k)}K`;
    const rTint = Math.round(t);
    tReadout.textContent = rTint > 0 ? `+${rTint}` : `${rTint}`;
  };

  let dragging = false;
  const applyPointer = (/** @type {PointerEvent} */ e) => {
    const rect = wheelHit.getBoundingClientRect();
    const rx = ((e.clientX - rect.left) / Math.max(1, rect.width)) * 160;
    const ry = ((e.clientY - rect.top) / Math.max(1, rect.height)) * 160;
    let nx = (rx - cx) / (radius - 4);
    let ny = (ry - cy) / (radius - 4);
    const len = Math.hypot(nx, ny);
    if (len > 1) {
      nx /= len;
      ny /= len;
    }
    const [nextK, nextT] = fromNorm(nx, ny);
    paintPuck(nextK, nextT);
    onInput(nextK, nextT);
  };

  const wheelHit = el(
    'div',
    {
      class: `color-wheel-hit ${compact ? 'is-compact' : ''}`.trim(),
      role: 'group',
      tabindex: '0',
      'aria-label': '2D Color Balance Wheel (Temp and Tint)',
      'data-testid': 'edit-color-wheel',
      title: 'Drag to adjust Temp (X) & Tint (Y). Double-click to reset.',
      onPointerDown: (/** @type {PointerEvent} */ e) => {
        if (e.button !== 0 && e.pointerType === 'mouse') return;
        e.preventDefault();
        wheelHit.focus({ preventScroll: true });
        dragging = true;
        wheelHit.setPointerCapture(e.pointerId);
        applyPointer(e);
      },
      onPointerMove: (/** @type {PointerEvent} */ e) => {
        if (!dragging) return;
        applyPointer(e);
      },
      onPointerUp: (/** @type {PointerEvent} */ e) => {
        if (!dragging) return;
        dragging = false;
        if (wheelHit.hasPointerCapture(e.pointerId)) wheelHit.releasePointerCapture(e.pointerId);
        if (onChange) onChange();
      },
      onPointerCancel: () => {
        dragging = false;
      },
      onDblClick: () => {
        paintPuck(5500, 0);
        onInput(5500, 0);
        if (onReset) onReset();
        else if (onChange) onChange();
      },
      onKeyDown: (/** @type {KeyboardEvent} */ e) => {
        const mult = e.shiftKey ? 5 : 1;
        let nextK = curK;
        let nextT = curT;
        if (e.key === 'ArrowRight') nextK = Math.min(12000, curK + 100 * mult);
        else if (e.key === 'ArrowLeft') nextK = Math.max(2000, curK - 100 * mult);
        else if (e.key === 'ArrowUp') nextT = Math.min(100, curT + 2 * mult);
        else if (e.key === 'ArrowDown') nextT = Math.max(-100, curT - 2 * mult);
        else return;
        e.preventDefault();
        paintPuck(nextK, nextT);
        onInput(nextK, nextT);
        if (onChange) onChange();
      },
    },
    svg
  );

  const readouts = el(
    'div',
    { class: 'color-wheel-readouts' },
    el('span', { class: 'color-wheel-chip' }, el('span', { class: 'muted' }, 'T '), kReadout),
    el('span', { class: 'color-wheel-chip' }, el('span', { class: 'muted' }, 'G/M '), tReadout)
  );

  const wrap = /** @type {HTMLElement & { sync?: (k: number, t: number) => void }} */ (
    el('div', { class: 'color-wheel-wrap', 'data-modified': 'false' }, wheelHit, readouts)
  );
  paintPuck(tempK, tint);
  wrap.sync = paintPuck;
  return wrap;
}

/**
 * Draw a real DaVinci Resolve RGB Parade scope onto a <canvas> from the active preview source.
 * @param {HTMLCanvasElement} canvas
 * @param {HTMLImageElement | HTMLCanvasElement | null} source
 * @param {string} [cssFilter]
 */
export function drawRgbParade(canvas, source, cssFilter = '') {
  const ctx = canvas.getContext('2d');
  if (!ctx) return;
  const w = canvas.width || 300;
  const h = canvas.height || 92;
  ctx.clearRect(0, 0, w, h);

  const isLight = document.documentElement.dataset.theme === 'light';
  const colW = w / 3;

  // IRE horizontal graticule & 3-column separators
  ctx.strokeStyle = isLight ? 'rgba(22, 23, 26, 0.10)' : 'rgba(255, 255, 255, 0.08)';
  ctx.lineWidth = 1;
  for (const frac of [0.25, 0.5, 0.75]) {
    const y = Math.round(h * frac) + 0.5;
    ctx.beginPath();
    ctx.moveTo(0, y);
    ctx.lineTo(w, y);
    ctx.stroke();
  }
  for (const c of [1, 2]) {
    const x = Math.round(colW * c) + 0.5;
    ctx.beginPath();
    ctx.moveTo(x, 0);
    ctx.lineTo(x, h);
    ctx.stroke();
  }

  if (source) {
    try {
      const sw = 72;
      const sh = 48;
      const tmp = document.createElement('canvas');
      tmp.width = sw;
      tmp.height = sh;
      const tctx = tmp.getContext('2d');
      if (tctx) {
        if (cssFilter) tctx.filter = cssFilter;
        tctx.drawImage(source, 0, 0, sw, sh);
        const data = tctx.getImageData(0, 0, sw, sh).data;
        const colors = [
          isLight ? 'rgba(196, 52, 46, 0.55)' : 'rgba(232, 86, 78, 0.55)',
          isLight ? 'rgba(38, 136, 74, 0.55)' : 'rgba(78, 198, 118, 0.55)',
          isLight ? 'rgba(48, 108, 196, 0.55)' : 'rgba(86, 152, 238, 0.58)',
        ];
        const envColors = [
          isLight ? 'rgba(196, 52, 46, 0.22)' : 'rgba(232, 86, 78, 0.20)',
          isLight ? 'rgba(38, 136, 74, 0.22)' : 'rgba(78, 198, 118, 0.20)',
          isLight ? 'rgba(48, 108, 196, 0.22)' : 'rgba(86, 152, 238, 0.22)',
        ];
        const plotH = h - 6;
        for (let ch = 0; ch < 3; ch++) {
          const xBase = ch * colW + 2;
          const usableW = colW - 4;
          for (let sx = 0; sx < sw; sx++) {
            let minV = 255;
            let maxV = 0;
            let sumV = 0;
            for (let sy = 0; sy < sh; sy++) {
              const v = data[(sy * sw + sx) * 4 + ch];
              if (v < minV) minV = v;
              if (v > maxV) maxV = v;
              sumV += v;
            }
            const dx = xBase + (sx / (sw - 1)) * usableW;
            const yTop = h - 3 - (maxV / 255) * plotH;
            const yBot = h - 3 - (minV / 255) * plotH;
            const yAvg = h - 3 - ((sumV / sh) / 255) * plotH;
            ctx.fillStyle = envColors[ch];
            ctx.fillRect(dx, yTop, 1.4, Math.max(1.5, yBot - yTop));
            ctx.fillStyle = colors[ch];
            ctx.fillRect(dx, yAvg - 1, 1.6, 2.2);
          }
        }
      }
    } catch {
      // Unloaded or cross-origin fallback: retain graticule baseline.
    }
  }

  // Channel corner tags (R / G / B) with >= 4.5:1 WCAG AA contrast
  ctx.font = '600 9px ui-monospace, monospace';
  const tags = [
    ['R', isLight ? '#a82c28' : '#f07870'],
    ['G', isLight ? '#1d633a' : '#6ed090'],
    ['B', isLight ? '#23569c' : '#78b2f8'],
  ];
  for (let i = 0; i < 3; i++) {
    ctx.fillStyle = tags[i][1];
    ctx.fillText(tags[i][0], i * colW + 5, 11);
  }
}
