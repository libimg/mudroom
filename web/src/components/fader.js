// @ts-check
import { el } from '../dom.js';

/**
 * @typedef {{
 *   key: string,
 *   label: string,
 *   short?: string,
 *   min: number,
 *   max: number,
 *   step: number,
 *   defVal: number,
 *   kind: 'bipolar' | 'temp' | 'tint' | 'sat',
 *   fmt: (v: number) => string,
 * }} FaderSpec
 */

/**
 * Precision milled hardware fader (OP-1 Field / Darkroom / Halide aesthetic).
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

  const syncVisual = (/** @type {number} */ nextVal) => {
    const curPct = toPct(nextVal);
    const fillStart = kind === 'bipolar' ? Math.min(originPct, curPct) : 0;
    const fillEnd = kind === 'bipolar' ? Math.max(originPct, curPct) : curPct;
    wrap.style.setProperty('--cur-pct', `${curPct.toFixed(2)}%`);
    wrap.style.setProperty('--origin-pct', `${originPct.toFixed(2)}%`);
    wrap.style.setProperty('--fill-start', `${fillStart.toFixed(2)}%`);
    wrap.style.setProperty('--fill-end', `${fillEnd.toFixed(2)}%`);
    const isMod = Math.abs(nextVal - defVal) > 1e-4;
    wrap.dataset.modified = isMod ? 'true' : 'false';
    valSpan.textContent = fmt(nextVal);
  };

  const range = /** @type {HTMLInputElement} */ (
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
      onDblClick: () => {
        range.value = String(defVal);
        syncVisual(defVal);
        onInput(defVal);
        if (onReset) onReset(defVal);
        else if (onChange) onChange();
      },
    })
  );

  const triggerReset = () => {
    range.value = String(defVal);
    syncVisual(defVal);
    onInput(defVal);
    if (onReset) onReset(defVal);
    else if (onChange) onChange();
  };

  const resetDot = el('button', {
    type: 'button',
    class: 'pro-reset-dot',
    title: `Reset ${label}`,
    'aria-label': `Reset ${label}`,
    onClick: triggerReset,
  });

  const head = el(
    'div',
    { class: 'pro-slider-head', onDblClick: triggerReset },
    el('span', { class: 'pro-slider-label' }, el('span', null, label), resetDot),
    valSpan
  );

  const track = el(
    'div',
    { class: 'pro-slider-track' },
    kind === 'temp' || kind === 'tint' || kind === 'sat' ? el('div', { class: 'pro-slider-ramp' }) : null,
    el('div', { class: 'pro-slider-fill' }),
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
  return wrap;
}
