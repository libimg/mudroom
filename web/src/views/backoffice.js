// @ts-check
import { el, plural } from '../dom.js';
import { icon } from '../icons.js';
import { SETTINGS_SHORTCUTS } from './settings.js';

/** @type {string} */
let settingsSearchQuery = '';
/** @type {Set<string>} */
const openSections = new Set();

/**
 * Build searchable section descriptors for the unified Settings menu.
 * Every section renders as a collapsed-by-default `<details>` block when search is empty,
 * and auto-expands when matching the live search query.
 * @param {any} ctx
 */
function buildSections(ctx) {
  const { store, bridge, viewModules, refreshAll, refreshIo, refreshCatalog, rerender, onNavigate, onOpenCull, onClose } = ctx;
  const settingsMod = viewModules.settings;
  const onboardingMod = viewModules.onboarding;
  const ioMod = viewModules.io;

  const locNames = (store.locations || []).map((/** @type {any} */ l) => `${l.name || ''} ${l.uri || ''}`).join(' ');
  const watchNames = (store.watchers || []).map((/** @type {any} */ w) => `${w.name || ''} ${w.root_uri || ''}`).join(' ');
  const repoNames = (store.repos || []).map((/** @type {any} */ r) => `${r.remote_name || ''} ${r.redacted_uri || ''}`).join(' ');
  const shortcutText = SETTINGS_SHORTCUTS.map(([k, d]) => `${k} ${d}`).join(' ');
  const cfgKeys = store.settings?.config ? JSON.stringify(store.settings.config) : '';

  return [
    {
      id: 'appearance',
      testId: 'settings-section-appearance',
      title: 'Appearance',
      meta: store.theme === 'dark' ? 'Darkroom' : 'Daylight',
      keywords: 'appearance theme darkroom daylight light dark color desktop app install pwa',
      render: () =>
        settingsMod
          ? settingsMod.renderAppearanceSection({ store, rerender })
          : el('div', { class: 'muted' }, 'Loading...'),
    },
    {
      id: 'keyboard',
      testId: 'settings-section-keyboard',
      title: 'Keyboard Shortcuts',
      meta: `${SETTINGS_SHORTCUTS.length} bindings`,
      keywords: `keyboard shortcuts hotkeys bindings mod settings cmd ctrl ${shortcutText}`,
      render: (/** @type {string} */ q) =>
        settingsMod
          ? settingsMod.renderKeyboardSection(q)
          : el('div', { class: 'muted' }, 'Loading...'),
    },
    {
      id: 'setup',
      testId: 'settings-section-setup',
      title: 'Library Setup',
      meta: store.libraryInitialized ? 'Initialized' : 'Not initialized',
      keywords: `library setup init open path import lightroom capture one darktable apple photos folder mirror remote ${store.libraryPath || ''}`,
      render: () =>
        onboardingMod
          ? onboardingMod.renderOnboardingView({
              store,
              bridge,
              refreshAll,
              onNavigate: (/** @type {import('../state.js').ViewId} */ v) => {
                onClose();
                onNavigate(v);
              },
              embedded: true,
            })
          : el('div', { class: 'muted' }, 'Loading...'),
    },
    {
      id: 'locations',
      testId: 'settings-section-locations',
      title: 'Locations',
      meta: `${(store.locations || []).length}`,
      keywords: `locations storage disk nas cloud bucket probe scan policy trust rebind index catalog ${locNames}`,
      render: () =>
        ioMod
          ? ioMod.renderIoView({ store, bridge, refreshIo, refreshCatalog, rerender, onOpenCull, embedded: true, section: 'locations' })
          : el('div', { class: 'muted' }, 'Loading...'),
    },
    {
      id: 'watchers',
      testId: 'settings-section-watchers',
      title: 'Watchers',
      meta: `${(store.watchers || []).length}`,
      keywords: `watchers watch folder auto ingest cull scan ${watchNames}`,
      render: () =>
        ioMod
          ? ioMod.renderIoView({ store, bridge, refreshIo, refreshCatalog, rerender, onOpenCull, embedded: true, section: 'watchers' })
          : el('div', { class: 'muted' }, 'Loading...'),
    },
    {
      id: 'ingest',
      testId: 'settings-section-ingest',
      title: 'Transfer & Ingest',
      meta: store.ingestMode === 'move' ? 'Move' : 'Copy',
      keywords: 'transfer ingest copy move plan template speed preset dry run',
      render: () =>
        ioMod
          ? ioMod.renderIoView({ store, bridge, refreshIo, refreshCatalog, rerender, onOpenCull, embedded: true, section: 'ingest' })
          : el('div', { class: 'muted' }, 'Loading...'),
    },
    {
      id: 'repos',
      testId: 'settings-section-repos',
      title: 'Sync & Cache',
      meta: plural((store.repos || []).length, 'remote'),
      keywords: `sync remotes push pull cache prune replica ${repoNames}`,
      render: () =>
        ioMod
          ? ioMod.renderIoView({ store, bridge, refreshIo, refreshCatalog, rerender, onOpenCull, embedded: true, section: 'repos' })
          : el('div', { class: 'muted' }, 'Loading...'),
    },
    {
      id: 'advanced',
      testId: 'settings-advanced-details',
      title: 'Advanced',
      meta: 'Config JSON & Library Tools',
      keywords: `advanced config json toml path validate save migrate split merge lifecycle ${cfgKeys}`,
      render: () =>
        settingsMod
          ? settingsMod.renderAdvancedSection({ store, bridge, refreshAll, rerender })
          : el('div', { class: 'muted' }, 'Loading...'),
    },
  ];
}

/**
 * Render the list of accordion `<details>` sections filtered by `settingsSearchQuery`.
 * @param {any} ctx
 * @returns {HTMLElement}
 */
function buildSectionsList(ctx) {
  const q = settingsSearchQuery.trim().toLowerCase();
  const tokens = q ? q.split(/\s+/).filter(Boolean) : [];
  const allSections = buildSections(ctx);
  const matched = tokens.length
    ? allSections.filter((sec) => {
        const hay = `${sec.title} ${sec.meta} ${sec.keywords}`.toLowerCase();
        return tokens.every((tok) => hay.includes(tok));
      })
    : allSections;

  if (!matched.length) {
    return el(
      'div',
      { class: 'editorial-scroll', id: 'settings-sections-list', 'data-testid': 'settings-sections-list' },
      el('div', { class: 'empty-state muted', 'data-testid': 'settings-search-empty' }, `No settings match "${settingsSearchQuery.trim()}".`)
    );
  }

  return el(
    'div',
    { class: 'editorial-scroll', id: 'settings-sections-list', 'data-testid': 'settings-sections-list' },
    el(
      'div',
      { class: 'editorial-col settings-accordion-col' },
      ...matched.map((sec) => {
        const isOpen = tokens.length > 0 || openSections.has(sec.id);
        const det = /** @type {HTMLDetailsElement} */ (
          el(
            'details',
            {
              class: 'ed-details settings-section',
              open: isOpen,
              'data-testid': sec.testId,
              dataset: { sectionId: sec.id },
            },
            el(
              'summary',
              { 'data-testid': `settings-summary-${sec.id}` },
              el('span', { class: 'settings-sec-title' }, sec.title),
              el('span', { class: 'muted num settings-sec-meta' }, sec.meta)
            ),
            el('div', { class: 'settings-sec-body' }, sec.render(q))
          )
        );
        det.addEventListener('toggle', () => {
          if (tokens.length > 0) return;
          if (det.open) openSections.add(sec.id);
          else openSections.delete(sec.id);
        });
        return det;
      })
    )
  );
}

/**
 * Render the unified, searchable, collapsed-by-default Settings drawer (`Mod+,` / Gear).
 * @param {any} ctx
 * @returns {HTMLElement}
 */
export function renderBackOfficeSheet(ctx) {
  const { onClose } = ctx;
  const boBody = el('div', { class: 'bo-body' }, buildSectionsList(ctx));

  const updateSearchResults = () => {
    clearBtn.hidden = !settingsSearchQuery;
    boBody.replaceChildren(buildSectionsList(ctx));
  };

  const clearBtn = el(
    'button',
    {
      type: 'button',
      class: 'sf-btn',
      hidden: !settingsSearchQuery,
      'aria-label': 'Clear settings search',
      'data-testid': 'settings-search-clear',
      onClick: () => {
        settingsSearchQuery = '';
        searchInput.value = '';
        updateSearchResults();
        searchInput.focus();
      },
    },
    icon('x', 14)
  );

  const searchInput = /** @type {HTMLInputElement} */ (
    el('input', {
      type: 'text',
      value: settingsSearchQuery,
      placeholder: 'Search settings & shortcuts\u2026',
      'aria-label': 'Search settings and shortcuts',
      'data-testid': 'settings-search-input',
      onInput: () => {
        settingsSearchQuery = searchInput.value;
        updateSearchResults();
      },
    })
  );

  return el(
    'div',
    {
      class: 'bo-sheet',
      role: 'dialog',
      'aria-modal': 'true',
      'aria-label': 'Settings',
      tabindex: '-1',
      'data-testid': 'backoffice-sheet',
    },
    el(
      'div',
      { class: 'bo-header' },
      el(
        'div',
        { class: 'row-between' },
        el('h2', { class: 'bo-title' }, 'Settings'),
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
      el(
        'div',
        { class: 'search-field settings-search-field' },
        icon('search', 14),
        searchInput,
        clearBtn
      )
    ),
    boBody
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
  settingsSearchQuery = '';
  openSections.clear();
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
    : /** @type {HTMLElement | null} */ (document.getElementById('settings-gear-btn'));
  if (target && target.isConnected) target.focus();
  prevFocus = null;
}

/** @param {any} ctx @param {string} [sectionId] */
export async function openBackOffice(ctx, sectionId) {
  const { store, loadViewModule, refreshLibrary, refreshSettings, refreshIo, renderNav } = ctx;
  if (!store.backOfficeOpen) {
    settingsSearchQuery = '';
    openSections.clear();
    if (document.activeElement instanceof HTMLElement) {
      prevFocus = document.activeElement;
    }
  }
  if (sectionId && sectionId !== 'settings') {
    openSections.add(sectionId);
  }
  store.backOfficeOpen = true;
  renderNav();
  await Promise.all([
    loadViewModule('settings'),
    loadViewModule('onboarding'),
    loadViewModule('io'),
  ]);
  renderBackOffice(ctx);
  await Promise.all([refreshLibrary(), refreshSettings(), refreshIo()]);
  if (store.backOfficeOpen) renderBackOffice(ctx);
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
  const activeEl = document.activeElement;
  const wasSearchFocused = activeEl instanceof HTMLInputElement && activeEl.dataset.testid === 'settings-search-input';
  const selStart = wasSearchFocused ? activeEl.selectionStart : null;
  const selEnd = wasSearchFocused ? activeEl.selectionEnd : null;

  const close = () => closeBackOffice(ctx);
  const sheet = renderBackOfficeSheet({
    store,
    bridge,
    viewModules,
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
    const searchIn = /** @type {HTMLInputElement | null} */ (sheet.querySelector('[data-testid="settings-search-input"]'));
    (searchIn || sheet).focus();
  } else if (wasSearchFocused) {
    const searchIn = /** @type {HTMLInputElement | null} */ (sheet.querySelector('[data-testid="settings-search-input"]'));
    if (searchIn) {
      searchIn.focus();
      if (selStart !== null && selEnd !== null) searchIn.setSelectionRange(selStart, selEnd);
    }
  }
}
