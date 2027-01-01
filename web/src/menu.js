// @ts-check
import { el } from './dom.js';

/** @type {(() => void) | null} */
let activeClose = null;

export function closeContextMenu() {
  if (activeClose) activeClose();
}

/**
 * Open a compact viewport-clamped context menu at the pointer location.
 * @param {MouseEvent} e
 * @param {Array<null | false | undefined | 'sep' | { label: string, shortcut?: string, danger?: boolean, confirm?: boolean, onSelect: () => void | Promise<void> }>} items
 */
export function openContextMenu(e, items) {
  e.preventDefault();
  e.stopPropagation();
  closeContextMenu();
  const list = items.filter(Boolean);
  if (!list.length) return;

  const prevFocus = /** @type {HTMLElement | null} */ (document.activeElement);
  const menu = el('div', { class: 'ctx-menu', role: 'menu', tabindex: '-1', 'data-testid': 'context-menu' });
  const close = (restoreFocus = false) => {
    menu.remove();
    window.removeEventListener('pointerdown', onOut, true);
    window.removeEventListener('keydown', onKey, true);
    window.removeEventListener('scroll', onScroll, true);
    window.removeEventListener('blur', onBlur);
    window.removeEventListener('resize', onResize);
    if (activeClose === close) activeClose = null;
    if (restoreFocus && prevFocus?.isConnected && typeof prevFocus.focus === 'function') prevFocus.focus();
  };
  const onBlur = () => close(false);
  const onResize = () => close(false);
  /** @param {Event} ev */
  const onScroll = (ev) => {
    if (!menu.contains(/** @type {Node} */ (ev.target))) close(false);
  };
  /** @param {Event} ev */
  const onOut = (ev) => {
    if (!menu.contains(/** @type {Node} */ (ev.target))) close(false);
  };
  /** @param {KeyboardEvent} ev */
  const onKey = (ev) => {
    const btns = /** @type {HTMLButtonElement[]} */ (Array.from(menu.querySelectorAll('.ctx-item')));
    if (ev.key === 'Escape' || ev.key === 'Tab') {
      ev.preventDefault();
      ev.stopImmediatePropagation();
      close(true);
    } else if (ev.key === 'ArrowDown' || ev.key === 'ArrowUp' || ev.key === 'Home' || ev.key === 'End') {
      ev.preventDefault();
      ev.stopImmediatePropagation();
      if (!btns.length) return;
      const cur = btns.indexOf(/** @type {HTMLButtonElement} */ (document.activeElement));
      const idx = ev.key === 'Home' ? 0 : ev.key === 'End' ? btns.length - 1
        : ev.key === 'ArrowDown' ? (cur + 1) % btns.length : (cur <= 0 ? btns.length - 1 : cur - 1);
      btns[idx].focus();
    }
  };
  menu.addEventListener('keydown', (/** @type {KeyboardEvent} */ ev) => {
    if (ev.key !== 'Tab') ev.stopPropagation();
  });

  for (const it of list) {
    if (it === 'sep') {
      menu.appendChild(el('div', { class: 'ctx-sep', role: 'separator' }));
      continue;
    }
    let armed = false;
    const lbl = el('span', null, it.label);
    const btn = el(
      'button',
      {
        type: 'button',
        role: 'menuitem',
        class: `ctx-item ${it.danger ? 'is-danger' : ''}`.trim(),
        onClick: async (/** @type {MouseEvent} */ ev) => {
          ev.stopPropagation();
          if (it.confirm && !armed) {
            armed = true;
            btn.classList.add('is-danger');
            lbl.textContent = `Confirm ${it.label}?`;
            return;
          }
          close(false);
          await it.onSelect();
        },
      },
      lbl,
      it.shortcut ? el('span', { class: 'ctx-kbd' }, it.shortcut) : null
    );
    menu.appendChild(btn);
  }

  document.body.appendChild(menu);
  const r = menu.getBoundingClientRect();
  menu.style.left = `${Math.max(8, Math.min(e.clientX, window.innerWidth - r.width - 8))}px`;
  menu.style.top = `${Math.max(8, Math.min(e.clientY, window.innerHeight - r.height - 8))}px`;
  activeClose = close;
  window.addEventListener('pointerdown', onOut, true);
  window.addEventListener('keydown', onKey, true);
  window.addEventListener('scroll', onScroll, true);
  window.addEventListener('blur', onBlur);
  window.addEventListener('resize', onResize);
  const firstBtn = /** @type {HTMLElement | null} */ (menu.querySelector('.ctx-item'));
  (firstBtn || menu).focus();
}
