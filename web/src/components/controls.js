// @ts-check
import { el } from '../dom.js';
import { icon } from '../icons.js';

/**
 * Unified machined segmented switch used across Catalog, I/O, Edit, and Loupe.
 * @param {{
 *   items: { id: string, label: string, icon?: string, danger?: boolean, testId?: string, title?: string, num?: boolean }[],
 *   value: string,
 *   onSelect: (id: string) => void | Promise<void>,
 *   full?: boolean,
 *   role?: 'tablist' | 'group',
 *   ariaLabel?: string,
 *   className?: string,
 *   testId?: string,
 * }} opts
 * @returns {HTMLElement}
 */
export function SegmentedBar(opts) {
  const { items, value, onSelect, full = false, role = 'group', ariaLabel, className = '', testId } = opts;
  const isTabs = role === 'tablist';
  return el(
    'div',
    {
      class: `seg-group ${full ? 'seg-full' : ''} ${className}`.trim(),
      role,
      'aria-label': ariaLabel || undefined,
      'data-testid': testId || undefined,
    },
    ...items.map((it) => {
      const active = value === it.id;
      return el(
        'button',
        {
          type: 'button',
          role: isTabs ? 'tab' : undefined,
          class: `seg-btn ${active ? 'is-active' : ''} ${it.danger ? 'is-danger' : ''}`.trim(),
          'aria-selected': isTabs ? (active ? 'true' : 'false') : undefined,
          'aria-pressed': !isTabs ? (active ? 'true' : 'false') : undefined,
          title: it.title || undefined,
          'data-testid': it.testId || undefined,
          onClick: () => onSelect(it.id),
        },
        it.icon ? icon(it.icon, 13) : null,
        el('span', it.num ? { class: 'num' } : null, it.label)
      );
    })
  );
}

/**
 * Unified tally LED + status chip.
 * @param {{ text: string, tone?: 'ok' | 'warn' | 'err' | 'accent' | 'muted', className?: string, testId?: string, id?: string }} opts
 * @returns {HTMLElement}
 */
export function StatusBadge(opts) {
  const { text, tone = 'muted', className = '', testId, id } = opts;
  return el(
    'span',
    {
      id: id || undefined,
      class: `status-chip status-${tone} ${className}`.trim(),
      'data-testid': testId || undefined,
    },
    text
  );
}

/**
 * Unified labeled field row.
 * @param {string} label
 * @param {HTMLElement} control
 * @returns {HTMLElement}
 */
export function FieldRow(label, control) {
  return el('label', { class: 'field' }, label, control);
}

let edRowSeq = 0;

/**
 * Accessible horizontal editorial row (`180px label · control`).
 * Associates `<label for>` for single form controls or uses `<span>` for composite groups.
 * @param {string} label
 * @param {HTMLElement} control
 * @param {boolean} [top]
 * @returns {HTMLElement}
 */
export function EdRow(label, control, top = false) {
  const tag = control.tagName;
  const isFormControl = tag === 'INPUT' || tag === 'SELECT' || tag === 'TEXTAREA';
  let labelEl;
  if (isFormControl) {
    if (!control.id) control.id = `ed-ctrl-${++edRowSeq}`;
    labelEl = el('label', { class: 'ed-row-label', for: control.id }, label);
  } else {
    labelEl = el('span', { class: 'ed-row-label' }, label);
  }
  return el('div', { class: `ed-row ${top ? 'ed-row-top' : ''}`.trim() },
    labelEl,
    el('div', { class: 'ed-row-control' }, control)
  );
}
