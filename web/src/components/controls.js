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
 * Unified machined hardware faceplate panel used across Library, I/O, Settings, and Catalog.
 * @param {{
 *   title?: string,
 *   subtitle?: string,
 *   right?: Node | null,
 *   testId?: string,
 *   className?: string,
 * }} opts
 * @param {...(Node | string | number | null | undefined | false)} children
 * @returns {HTMLElement}
 */
export function InstrumentPanel(opts, ...children) {
  const { title, subtitle, right = null, testId, className = '' } = opts || {};
  const header = title || right
    ? el(
        'div',
        { class: 'panel-header' },
        title
          ? el(
              'div',
              { class: 'col', style: { gap: '2px' } },
              el('h3', { class: 'panel-title' }, title),
              subtitle ? el('div', { class: 'muted', style: { fontSize: '12px' } }, subtitle) : null
            )
          : null,
        right
      )
    : null;
  return el(
    'div',
    { class: `tonal-panel col ${className}`.trim(), 'data-testid': testId || undefined },
    header,
    ...children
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
 * Unified icon+label instrument switcher bar.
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
        el('span', null, t.count ? `${t.label} (${t.count})` : t.label)
      )
    )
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
