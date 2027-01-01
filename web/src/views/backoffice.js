// @ts-check
import { el } from '../dom.js';
import { icon } from '../icons.js';
import { SegmentedBar } from '../components/index.js';

/** @type {{ id: import('../state.js').BackOfficeTab, label: string, testId: string }[]} */
const TABS = [
  { id: 'setup', label: 'Setup', testId: 'bo-tab-setup' },
  { id: 'locations', label: 'Locations', testId: 'io-subtab-locations' },
  { id: 'watchers', label: 'Watchers', testId: 'io-subtab-watchers' },
  { id: 'ingest', label: 'Ingest', testId: 'io-subtab-ingest' },
  { id: 'repos', label: 'Sync', testId: 'io-subtab-repos' },
  { id: 'settings', label: 'Settings', testId: 'bo-tab-settings' },
];

/**
 * Render the Settings & Back Office sheet/drawer (`Setup | Locations | Watchers | Ingest | Sync | Settings`).
 * @param {{
 *   store: import('../state.js').AppStore,
 *   bridge: import('../bridge.js').TransportBridge,
 *   viewModules: Record<string, any>,
 *   onSelectTab: (tab: import('../state.js').BackOfficeTab) => Promise<void>,
 *   onClose: () => void,
 *   refreshAll: () => Promise<void>,
 *   refreshIo: () => Promise<void>,
 *   refreshCatalog: () => Promise<void>,
 *   rerender: () => void,
 *   onNavigate: (view: import('../state.js').ViewId) => void,
 *   onOpenCull: () => Promise<void>,
 * }} ctx
 * @returns {HTMLElement}
 */
export function renderBackOfficeSheet(ctx) {
  const { store, bridge, viewModules, onSelectTab, onClose, refreshAll, refreshIo, refreshCatalog, rerender, onNavigate, onOpenCull } = ctx;
  const tab = store.backOfficeTab || 'settings';

  const tabsBar = SegmentedBar({
    role: 'tablist',
    ariaLabel: 'Settings and library back office',
    className: 'bo-tabs',
    value: tab,
    items: TABS,
    onSelect: (id) => onSelectTab(/** @type {import('../state.js').BackOfficeTab} */ (id)),
  });

  let bodyNode;
  if (tab === 'setup') {
    const mod = viewModules.onboarding;
    bodyNode = mod
      ? mod.renderOnboardingView({
          store,
          bridge,
          refreshAll,
          onNavigate: (/** @type {import('../state.js').ViewId} */ v) => {
            onClose();
            onNavigate(v);
          },
          embedded: true,
        })
      : el('div', { class: 'empty-state muted' }, 'Loading Setup...');
  } else if (tab === 'settings') {
    const mod = viewModules.settings;
    bodyNode = mod
      ? mod.renderSettingsView({ store, bridge, refreshAll, rerender })
      : el('div', { class: 'empty-state muted' }, 'Loading Settings...');
  } else {
    store.ioSubtab = tab;
    const mod = viewModules.io;
    bodyNode = mod
      ? mod.renderIoView({
          store,
          bridge,
          refreshIo,
          refreshCatalog,
          rerender,
          onOpenCull,
          embedded: true,
        })
      : el('div', { class: 'empty-state muted' }, 'Loading I/O...');
  }

  return el(
    'div',
    {
      class: 'bo-sheet',
      role: 'dialog',
      'aria-modal': 'true',
      'aria-label': 'Settings and Library',
      tabindex: '-1',
      'data-testid': 'backoffice-sheet',
    },
    el(
      'div',
      { class: 'bo-header' },
      el(
        'div',
        { class: 'row-between' },
        el('h2', { class: 'bo-title' }, 'Settings & Library'),
        el(
          'button',
          {
            type: 'button',
            class: 'btn btn-ghost btn-icon',
            'data-testid': 'backoffice-close-btn',
            'aria-label': 'Close settings',
            onClick: onClose,
          },
          icon('x', 16)
        )
      ),
      tabsBar
    ),
    el('div', { class: 'bo-body' }, bodyNode)
  );
}

/** @type {HTMLElement | null} */
let prevFocus = null;
/** @type {((e: KeyboardEvent) => void) | null} */
let keyHandler = null;

/** @param {any} ctx */
export function closeBackOffice(ctx) {
  const { store, renderNav } = ctx;
  if (!store.backOfficeOpen) return;
  store.backOfficeOpen = false;
  const root = document.getElementById('backoffice-root');
  if (root) {
    root.hidden = true;
    root.onclick = null;
    root.replaceChildren();
  }
  if (keyHandler) {
    window.removeEventListener('keydown', keyHandler);
    keyHandler = null;
  }
  renderNav();
  const target = (prevFocus && prevFocus.isConnected)
    ? prevFocus
    : /** @type {HTMLElement | null} */ (
        document.querySelector(store.breakpoint === 'mobile' ? '[data-testid="mobile-nav-settings"]' : '#settings-gear-btn')
      );
  if (target && target.isConnected) target.focus();
  prevFocus = null;
}

/** @param {any} ctx @param {import('../state.js').BackOfficeTab} [tab] */
export async function openBackOffice(ctx, tab) {
  const { store, loadViewModule, refreshLibrary, refreshSettings, refreshIo, renderNav } = ctx;
  if (tab) store.backOfficeTab = tab;
  if (!store.backOfficeOpen && document.activeElement instanceof HTMLElement) {
    prevFocus = document.activeElement;
  }
  store.backOfficeOpen = true;
  renderNav();
  const activeTab = store.backOfficeTab || 'settings';
  const modKey = activeTab === 'setup' ? 'onboarding' : activeTab === 'settings' ? 'settings' : 'io';
  await loadViewModule(modKey);
  renderBackOffice(ctx);
  if (activeTab === 'setup') await refreshLibrary();
  else if (activeTab === 'settings') await refreshSettings();
  else await refreshIo();
  if (store.backOfficeOpen && store.backOfficeTab === activeTab) renderBackOffice(ctx);
}

/** @param {any} ctx */
export function renderBackOffice(ctx) {
  const { store, bridge, viewModules, refreshAll, refreshIo, refreshCatalog, renderApp, navigateTo } = ctx;
  const root = document.getElementById('backoffice-root');
  if (!root) return;
  if (!store.backOfficeOpen) {
    root.hidden = true;
    root.replaceChildren();
    return;
  }
  const close = () => closeBackOffice(ctx);
  const sheet = renderBackOfficeSheet({
    store,
    bridge,
    viewModules,
    onSelectTab: (nextTab) => openBackOffice(ctx, nextTab),
    onClose: close,
    refreshAll,
    refreshIo,
    refreshCatalog,
    rerender: renderApp,
    onNavigate: navigateTo,
    onOpenCull: async () => {
      close();
      store.catalogSurface = 'cull';
      await navigateTo('catalog');
    },
  });
  root.onclick = (e) => {
    if (e.target === root) close();
  };
  if (!keyHandler) {
    keyHandler = (e) => {
      const modalRoot = document.getElementById('modal-root');
      if (modalRoot && !modalRoot.hidden) return;
      if (e.key === 'Escape') {
        e.stopPropagation();
        closeBackOffice(ctx);
        return;
      }
      if (e.key !== 'Tab') return;
      const curSheet = /** @type {HTMLElement | null} */ (document.querySelector('#backoffice-root .bo-sheet'));
      if (!curSheet) return;
      const focusables = /** @type {HTMLElement[]} */ (
        Array.from(curSheet.querySelectorAll('button, [href], input, select, textarea, summary, [tabindex]:not([tabindex="-1"])'))
          .filter((n) => {
            const h = /** @type {any} */ (n);
            return !h.disabled && !h.closest('[hidden]') && h.offsetParent !== null;
          })
      );
      if (!focusables.length) {
        e.preventDefault();
        curSheet.focus();
        return;
      }
      const first = focusables[0];
      const last = focusables[focusables.length - 1];
      const active = document.activeElement;
      if (e.shiftKey) {
        if (active === first || !curSheet.contains(active)) {
          e.preventDefault();
          last.focus();
        }
      } else if (active === last || !curSheet.contains(active)) {
        e.preventDefault();
        first.focus();
      }
    };
    window.addEventListener('keydown', keyHandler);
  }
  const wasHidden = root.hidden;
  root.replaceChildren(sheet);
  root.hidden = false;
  if (wasHidden) {
    const closeBtn = /** @type {HTMLElement | null} */ (sheet.querySelector('[data-testid="backoffice-close-btn"]'));
    (closeBtn || sheet).focus();
  }
}
