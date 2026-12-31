// @ts-check
import { icon } from './icons.js';

/**
 * Safe DOM element builder. Never interpolates raw HTML; all strings become text nodes.
 * @param {string} tag
 * @param {Record<string, any> | null} [attrs]
 * @param {...(Node | string | number | null | undefined | false)} children
 * @returns {HTMLElement}
 */
export function el(tag, attrs = null, ...children) {
  const node = document.createElement(tag);
  if (attrs) {
    for (const [key, val] of Object.entries(attrs)) {
      if (val === null || val === undefined || val === false) continue;
      if (key === 'class' || key === 'className') {
        node.className = String(val);
      } else if (key === 'dataset' && typeof val === 'object') {
        for (const [dk, dv] of Object.entries(val)) {
          if (dv !== undefined && dv !== null) node.dataset[dk] = String(dv);
        }
      } else if (key === 'style' && typeof val === 'object') {
        Object.assign(node.style, val);
      } else if (key.startsWith('on') && typeof val === 'function') {
        node.addEventListener(key.slice(2).toLowerCase(), val);
      } else if (
        key === 'disabled' ||
        key === 'checked' ||
        key === 'hidden' ||
        key === 'open' ||
        key === 'selected' ||
        key === 'multiple' ||
        key === 'required' ||
        key === 'readOnly'
      ) {
        /** @type {any} */ (node)[key] = Boolean(val);
      } else if (key === 'value') {
        /** @type {any} */ (node).value = String(val);
      } else if (key === 'draggable') {
        node.draggable = Boolean(val);
      } else {
        node.setAttribute(key, val === true ? '' : String(val));
      }
    }
  }
  for (const child of children) {
    if (child === null || child === undefined || child === false) continue;
    if (child instanceof Node) {
      node.appendChild(child);
    } else {
      node.appendChild(document.createTextNode(String(child)));
    }
  }
  return node;
}

/**
 * @param {HTMLElement | null} node
 * @param {...(Node | string | number | null | undefined | false)} children
 */
export function mount(node, ...children) {
  if (!node) return;
  node.replaceChildren();
  for (const child of children) {
    if (child === null || child === undefined || child === false) continue;
    node.appendChild(child instanceof Node ? child : document.createTextNode(String(child)));
  }
}

/**
 * @param {number} count
 * @param {string} singular
 * @param {string} [pluralWord]
 * @returns {string}
 */
export function plural(count, singular, pluralWord) {
  return `${count} ${count === 1 ? singular : pluralWord || `${singular}s`}`;
}

let activeWorkingCount = 0;

/** @param {number} delta */
function bumpActivityRail(delta) {
  activeWorkingCount = Math.max(0, activeWorkingCount + delta);
  const rail = document.getElementById('activity-rail');
  if (rail) rail.hidden = activeWorkingCount === 0;
}

/**
 * @param {string} msg
 * @param {'info' | 'ok' | 'warn' | 'err' | 'working'} [kind]
 * @param {number} [durationMs]
 */
export function toast(msg, kind = 'info', durationMs = 2200, allowDuplicate = false) {
  const root = document.getElementById('toast-root');
  if (!root) return null;
  const last = /** @type {HTMLElement | null} */ (root.lastElementChild);
  if (!allowDuplicate && last && last.dataset.msg === msg && last.classList.contains(kind)) {
    return last;
  }
  while (root.children.length >= 2 && root.firstElementChild) {
    root.firstElementChild.remove();
  }
  const item = el('div', { class: `toast ${kind}`, 'data-msg': msg }, msg);
  root.appendChild(item);
  if (durationMs > 0) {
    window.setTimeout(() => {
      item.remove();
    }, durationMs);
  }
  return item;
}

/**
 * Begin a calm in-place working indicator (global hairline rail + morphing toast).
 * @param {string} workingMsg
 * @param {HTMLElement | null} [triggerEl]
 */
export function beginWorking(workingMsg, triggerEl = null) {
  bumpActivityRail(1);
  if (triggerEl) {
    triggerEl.dataset.working = 'true';
    triggerEl.setAttribute('aria-busy', 'true');
  }
  const item = toast(workingMsg, 'working', 0, true);
  let finished = false;
  const settle = () => {
    if (finished) return;
    finished = true;
    bumpActivityRail(-1);
    if (triggerEl) {
      delete triggerEl.dataset.working;
      triggerEl.removeAttribute('aria-busy');
    }
  };
  return {
    /** @param {string} nextMsg @param {'info' | 'ok' | 'warn' | 'err'} [kind] */
    done(nextMsg, kind = 'ok') {
      settle();
      if (item && item.isConnected) {
        item.className = `toast ${kind}`;
        item.dataset.msg = nextMsg;
        item.textContent = nextMsg;
        window.setTimeout(() => item.remove(), 2200);
      } else {
        toast(nextMsg, kind);
      }
    },
    /** @param {unknown} err */
    fail(err) {
      const msg = err instanceof Error ? err.message : String(err || 'Operation failed');
      this.done(msg, 'err');
    },
  };
}

/** @param {KeyboardEvent} e */
function onModalEscape(e) {
  if (e.key === 'Escape') closeModal();
}

/**
 * @param {{ title: string, body: HTMLElement | Node[], testId?: string }} opts
 */
export function openModal(opts) {
  const root = document.getElementById('modal-root');
  if (!root) return;
  const card = el(
    'div',
    { class: 'modal-card', role: 'dialog', 'aria-modal': 'true', 'data-testid': opts.testId || 'modal-dialog' },
    el(
      'div',
      { class: 'row-between' },
      el('h3', { style: { margin: '0', fontSize: '15px', fontWeight: '600' } }, opts.title),
      el(
        'button',
        {
          type: 'button',
          class: 'btn btn-ghost btn-icon',
          'aria-label': 'Close modal',
          onClick: () => closeModal(),
        },
        icon('x', 15)
      )
    ),
    ...(Array.isArray(opts.body) ? opts.body : [opts.body])
  );
  root.onclick = (e) => {
    if (e.target === root) closeModal();
  };
  window.removeEventListener('keydown', onModalEscape);
  window.addEventListener('keydown', onModalEscape);
  root.replaceChildren(card);
  root.hidden = false;
}

export function closeModal() {
  const root = document.getElementById('modal-root');
  if (!root) return;
  root.hidden = true;
  root.onclick = null;
  window.removeEventListener('keydown', onModalEscape);
  root.replaceChildren();
}

/**
 * @param {number | null | undefined} bytes
 * @returns {string}
 */
export function formatBytes(bytes) {
  const n = Number(bytes || 0);
  if (!Number.isFinite(n) || n <= 0) return '0 B';
  const units = ['B', 'KB', 'MB', 'GB', 'TB'];
  let idx = 0;
  let val = n;
  while (val >= 1024 && idx < units.length - 1) {
    val /= 1024;
    idx += 1;
  }
  return `${val >= 10 || idx === 0 ? val.toFixed(0) : val.toFixed(1)} ${units[idx]}`;
}

/**
 * @param {string | null | undefined} label
 * @returns {string}
 */
export function colorLabelHex(label) {
  switch ((label || '').trim().toLowerCase()) {
    case 'red': return '#eb5757';
    case 'orange': return '#f2994a';
    case 'yellow': return '#f2c94c';
    case 'green': return '#27ae60';
    case 'blue': return '#2f80ed';
    case 'pink': return '#eb6cb2';
    case 'purple':
    case 'magenta': return '#9b51e0';
    default: return '';
  }
}
