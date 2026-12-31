// @ts-check
import { TransportBridge } from './bridge.js';
import { el, mount, toast } from './dom.js';
import { AppStore } from './state.js';

const bridge = new TransportBridge('');
const store = new AppStore();
/** @type {Record<string, any>} */
const viewModules = {};

/** @param {import('./state.js').ViewId} id */
async function loadViewModule(id) {
  if (viewModules[id]) return viewModules[id];
  if (id === 'onboarding') viewModules[id] = await import('./views/onboarding.js');
  else if (id === 'io') viewModules[id] = await import('./views/io.js');
  else if (id === 'catalog') viewModules[id] = await import('./views/catalog.js');
  else if (id === 'edit') viewModules[id] = await import('./views/edit.js');
  else if (id === 'people') viewModules[id] = await import('./views/people.js');
  else if (id === 'settings') viewModules[id] = await import('./views/settings.js');
  return viewModules[id];
}

/** @type {{ id: import('./state.js').ViewId, label: string }[]} */
const VIEWS = [
  { id: 'onboarding', label: 'Library' },
  { id: 'io', label: 'I/O' },
  { id: 'catalog', label: 'Catalog' },
  { id: 'edit', label: 'Edit' },
  { id: 'people', label: 'People' },
  { id: 'settings', label: 'Settings' },
];

function updateBreakpoint() {
  const w = window.innerWidth || 1280;
  const next = w < 720 ? 'mobile' : w <= 1024 ? 'tablet' : 'desktop';
  if (next !== store.breakpoint) {
    store.breakpoint = next;
    renderApp();
  }
}

async function ensureAuth() {
  try {
    const st = await bridge.authStatus();
    if (!st.auth_required || st.authenticated) return;
  } catch {
    return;
  }
  const overlay = document.getElementById('auth-overlay');
  const input = /** @type {HTMLInputElement | null} */ (document.getElementById('auth-token-input'));
  const errEl = document.getElementById('auth-error');
  if (!overlay || !input) return;
  overlay.hidden = false;
  input.focus();
  await new Promise((resolve) => {
    overlay.addEventListener(
      'submit',
      async (e) => {
        e.preventDefault();
        if (errEl) errEl.textContent = '';
        try {
          await bridge.authenticate(input.value);
          input.value = '';
          overlay.hidden = true;
          resolve(undefined);
        } catch (err) {
          if (errEl) errEl.textContent = /** @type {Error} */ (err).message || 'Invalid bearer token';
        }
      },
      { once: false }
    );
  });
}

async function refreshLibrary() {
  try {
    const st = await bridge.libraryStatus();
    store.libraryInitialized = Boolean(st.exists ?? st.initialized);
    store.libraryPath = st.library_path || '';
    store.libraryStatus = st.status || null;
    if (Array.isArray(st.locations)) store.locations = st.locations;
    if (Array.isArray(st.watchers)) store.watchers = st.watchers;
    if (Array.isArray(st.remotes)) store.repoRecords = st.remotes;
  } catch {
    // Non-fatal during initial boot.
  }
}

async function refreshIo() {
  try {
    const [locs, watchers, repos, cache, cfg] = await Promise.all([
      bridge.listLocations().catch(() => ({ locations: [] })),
      bridge.listWatchers().catch(() => ({ watchers: [] })),
      bridge.getReposSync().catch(() => ({ remotes: [], sync_statuses: [] })),
      bridge.getCache().catch(() => null),
      bridge.getConfig().catch(() => null),
    ]);
    store.locations = locs.locations || [];
    store.watchers = watchers.watchers || [];
    store.repos = repos.sync_statuses || repos.remotes || [];
    store.repoRecords = repos.remotes || repos.records || [];
    store.cacheInfo = cache;
    store.defaultRoute = cfg;
  } catch {
    // Ignore transient errors.
  }
}

async function refreshCatalog() {
  if (!store.libraryInitialized) return;
  try {
    const [searchRes, tagsRes, colsRes, linksRes] = await Promise.all([
      bridge
        .catalogSearch({
          catalog_path: store.libraryPath || '',
          query: store.searchQuery || '',
          tag: store.selectedTag || undefined,
          collection: store.selectedCollection || undefined,
          limit: 200,
        })
        .catch(() => null),
      bridge.catalogTags().catch(() => ({ nodes: [] })),
      bridge.listCollections().catch(() => ({ collections: [] })),
      bridge.listLinks().catch(() => ({ suggestions: [] })),
    ]);
    if (searchRes) {
      store.assets = searchRes.hits || [];
      if (searchRes.facets) store.facets = searchRes.facets;
    }
    store.tagTree = tagsRes.nodes || tagsRes.tree || [];
    store.collections = colsRes.collections || [];
    store.links = linksRes.suggestions || linksRes.links || [];
    if (store.activeAssetId && !store.assetDetails[store.activeAssetId]) {
      bridge
        .assetDetail(store.activeAssetId)
        .then((det) => {
          store.assetDetails[store.activeAssetId || ''] = det;
        })
        .catch(() => {});
    }
  } catch {
    // Ignore transient errors.
  }
}

async function refreshPeople() {
  if (!store.libraryInitialized) return;
  try {
    store.peopleOverview = await bridge.peopleClusters();
  } catch {
    store.peopleOverview = { people: [], clusters: [] };
  }
}

async function refreshEdit() {
  if (!store.libraryInitialized) return;
  try {
    const res = await bridge.listEditBatches();
    store.editBatches = res.batches || [];
    if (store.activeAssetId) {
      const det = await bridge.assetDetail(store.activeAssetId).catch(() => null);
      if (det) store.assetDetails[store.activeAssetId] = det;
    }
  } catch {
    // Ignore.
  }
}

async function refreshSettings() {
  try {
    store.settings = await bridge.settingsGet();
  } catch {
    // Ignore.
  }
}

async function refreshAll() {
  await refreshLibrary();
  await Promise.all([refreshIo(), refreshCatalog(), refreshPeople(), refreshEdit(), refreshSettings()]);
  renderApp();
}

/** @param {import('./state.js').ViewId} nextView */
async function navigateTo(nextView) {
  store.view = nextView;
  await loadViewModule(nextView);
  renderApp();
  if (nextView === 'io') await refreshIo();
  else if (nextView === 'catalog') await refreshCatalog();
  else if (nextView === 'people') await refreshPeople();
  else if (nextView === 'edit') await refreshEdit();
  else if (nextView === 'settings') await refreshSettings();
  else if (nextView === 'onboarding') await refreshLibrary();
  renderApp();
}

function renderNav() {
  const primary = document.getElementById('primary-nav');
  const mobile = document.getElementById('mobile-nav');
  const pill = document.getElementById('library-pill');

  if (pill) {
    pill.textContent = store.libraryInitialized
      ? `${store.libraryStatus?.assets ?? 0} assets`
      : 'No Library';
    pill.className = `badge ${store.libraryInitialized ? 'badge-ok' : 'badge-warn'}`;
  }

  const makeNavButtons = (/** @type {string} */ prefix) =>
    VIEWS.map((v) =>
      el(
        'button',
        {
          type: 'button',
          class: 'btn btn-sm nav-btn',
          'aria-current': store.view === v.id ? 'page' : 'false',
          'data-testid': `${prefix}-${v.id}`,
          onClick: () => navigateTo(v.id),
        },
        v.label
      )
    );

  mount(primary, ...makeNavButtons('nav'));
  mount(mobile, ...makeNavButtons('mobile-nav'));
}

function renderApp() {
  renderNav();
  const main = document.getElementById('app-main');
  if (!main) return;

  const openEdit = (/** @type {string} */ assetId) => {
    store.setSingleSelection(assetId);
    navigateTo('edit');
  };

  const mod = viewModules[store.view];
  if (!mod) {
    loadViewModule(store.view).then(() => renderApp());
    mount(main, el('div', { class: 'card muted' }, 'Loading workspace...'));
    return;
  }

  let viewNode;
  if (store.view === 'onboarding') {
    viewNode = mod.renderOnboardingView({ store, bridge, refreshAll, onNavigate: navigateTo });
  } else if (store.view === 'io') {
    viewNode = mod.renderIoView({ store, bridge, refreshIo, refreshCatalog, rerender: renderApp, onOpenEdit: openEdit });
  } else if (store.view === 'catalog') {
    viewNode = mod.renderCatalogView({ store, bridge, refreshCatalog, rerender: renderApp, onOpenEdit: openEdit });
  } else if (store.view === 'edit') {
    viewNode = mod.renderEditView({ store, bridge, refreshCatalog, rerender: renderApp });
  } else if (store.view === 'people') {
    viewNode = mod.renderPeopleView({ store, bridge, refreshPeople, refreshCatalog, rerender: renderApp });
  } else {
    viewNode = mod.renderSettingsView({ store, bridge, refreshAll, rerender: renderApp });
  }
  mount(main, viewNode);
}

function bindGlobalEvents() {
  try {
    const saved = window.localStorage.getItem('mudroom.theme');
    if (saved === 'light' || saved === 'dark') store.setTheme(saved);
    else store.setTheme('dark');
  } catch {
    store.setTheme('dark');
  }

  const themeBtn = document.getElementById('theme-toggle-btn');
  if (themeBtn) {
    themeBtn.addEventListener('click', () => {
      store.setTheme(store.theme === 'dark' ? 'light' : 'dark');
    });
  }

  const ssePill = document.getElementById('sse-indicator');
  bridge.onSseStatus((st) => {
    if (!ssePill) return;
    ssePill.textContent = st === 'open' ? 'SSE Live' : st === 'connecting' ? 'SSE...' : 'SSE Off';
    ssePill.className = `badge ${st === 'open' ? 'badge-ok' : st === 'connecting' ? 'badge-warn' : 'badge-err'}`;
  });

  bridge.onEvent(({ data }) => {
    if (!data || typeof data !== 'object') return;
    if (data.Planned) {
      store.latestPlan = { rows: data.Planned.plan?.rows || [], is_sample: data.Planned.is_sample };
      renderApp();
    } else if (data.Progress) {
      store.latestTransfer = data.Progress;
      renderApp();
    } else if (data.Finished) {
      store.latestTransfer = data.Finished.snapshot;
      renderApp();
    } else if (data.CatalogMutated || data.EditApplied || data.PeopleUpdated || data.LibraryUpdated) {
      refreshCatalog().then(() => renderApp());
    }
  });

  window.addEventListener('resize', updateBreakpoint);

  window.addEventListener('keydown', (e) => {
    const target = /** @type {HTMLElement | null} */ (e.target);
    if (target && (target.tagName === 'INPUT' || target.tagName === 'TEXTAREA' || target.tagName === 'SELECT')) {
      return;
    }
    if (store.view === 'edit') {
      viewModules.edit?.setEditHeldKey?.(e.key, true);
      if (e.key === '\\') {
        store.editOverlays.beforeAfter = !store.editOverlays.beforeAfter;
        renderApp();
      } else if (e.key.toLowerCase() === 'j') {
        store.editOverlays.clipping = !store.editOverlays.clipping;
        renderApp();
      } else if (e.key.toLowerCase() === 'f') {
        store.editOverlays.faces = !store.editOverlays.faces;
        renderApp();
      }
      return;
    }
    if ((store.view === 'catalog' || (store.view === 'io' && store.ioSubtab === 'cull')) && store.assets.length) {
      const assets = store.assets;
      const idx = Math.max(0, assets.findIndex((a) => a.asset_id === store.activeAssetId));
      if (e.key === 'ArrowRight') {
        const next = assets[Math.min(assets.length - 1, idx + 1)];
        if (next) { store.setSingleSelection(next.asset_id); renderApp(); }
      } else if (e.key === 'ArrowLeft') {
        const prev = assets[Math.max(0, idx - 1)];
        if (prev) { store.setSingleSelection(prev.asset_id); renderApp(); }
      } else if (e.key.toLowerCase() === 'e' && store.activeAssetId) {
        navigateTo('edit');
      } else if ('012345'.includes(e.key) && store.activeAssetId) {
        const rating = Number(e.key);
        bridge.catalogRateFlagLabel({ asset_ids: store.getSelectedAssetIds(), rating }).then(() => refreshCatalog().then(renderApp));
      } else if (['p', 'u', 'x'].includes(e.key.toLowerCase()) && store.activeAssetId) {
        const flag = e.key.toLowerCase() === 'p' ? 'pick' : e.key.toLowerCase() === 'x' ? 'reject' : 'unflagged';
        bridge.catalogRateFlagLabel({ asset_ids: store.getSelectedAssetIds(), flag }).then(() => refreshCatalog().then(renderApp));
      }
    }
  });

  window.addEventListener('keyup', (e) => {
    if (store.view === 'edit') viewModules.edit?.setEditHeldKey?.(e.key, false);
  });

  store.subscribe(() => renderNav());
}

async function boot() {
  updateBreakpoint();
  bindGlobalEvents();
  await ensureAuth();
  bridge.connectEvents();
  await refreshLibrary();
  if (!store.libraryInitialized) {
    store.view = 'onboarding';
  }
  await loadViewModule(store.view);
  await Promise.all([refreshIo(), refreshCatalog(), refreshPeople(), refreshEdit(), refreshSettings()]);
  if (!store.libraryInitialized && store.assets.length === 0) {
    store.view = 'onboarding';
    await loadViewModule('onboarding');
  }
  renderApp();
}

boot().catch((err) => {
  toast(/** @type {Error} */ (err).message || 'Boot failed', 'err');
});
