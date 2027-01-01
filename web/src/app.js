// @ts-check
import { TransportBridge } from './bridge.js';
import { el, mount, plural, toast } from './dom.js';
import { icon } from './icons.js';
import { AppStore } from './state.js';

const bridge = new TransportBridge('');
const store = new AppStore();
/** @type {Record<string, any>} */
const viewModules = {};

/** @type {Map<string, Promise<void>>} */
const stylePromises = new Map();

/** @param {string} href */
function ensureStylesheet(href) {
  const cached = stylePromises.get(href);
  if (cached) return cached;
  if (document.querySelector(`link[href="${href}"]`)) {
    const ok = Promise.resolve();
    stylePromises.set(href, ok);
    return ok;
  }
  const p = new Promise((resolve) => {
    const link = document.createElement('link');
    link.rel = 'stylesheet';
    link.href = href;
    link.onload = () => resolve(undefined);
    link.onerror = () => {
      stylePromises.delete(href);
      link.remove();
      resolve(undefined);
    };
    const editLink = href === './photo.css' ? document.querySelector('link[href="./edit.css"]') : null;
    if (editLink) document.head.insertBefore(link, editLink);
    else document.head.appendChild(link);
  });
  stylePromises.set(href, p);
  return p;
}

/** @param {import('./state.js').ViewId} id */
async function loadViewModule(id) {
  if (viewModules[id]) return viewModules[id];
  if (id === 'onboarding') viewModules[id] = await import('./views/onboarding.js');
  else if (id === 'io') {
    const [, mod] = await Promise.all([ensureStylesheet('./photo.css'), import('./views/io.js')]);
    viewModules[id] = mod;
  } else if (id === 'catalog') {
    const [, mod] = await Promise.all([ensureStylesheet('./photo.css'), import('./views/catalog.js')]);
    viewModules[id] = mod;
  } else if (id === 'edit') {
    await ensureStylesheet('./photo.css');
    const [, mod] = await Promise.all([ensureStylesheet('./edit.css'), import('./views/edit.js')]);
    viewModules[id] = mod;
  } else if (id === 'people') {
    const [, mod] = await Promise.all([ensureStylesheet('./photo.css'), import('./views/people.js')]);
    viewModules[id] = mod;
  } else if (id === 'settings') viewModules[id] = await import('./views/settings.js');
  return viewModules[id];
}

/** @type {{ id: import('./state.js').ViewId, label: string, icon: string, title: string }[]} */
const VIEWS = [
  { id: 'onboarding', label: 'Setup', icon: 'library', title: 'Library setup, local cache, remotes & import' },
  { id: 'io', label: 'I/O', icon: 'io', title: 'Locations, watchers, M->N ingest, culling & remote sync' },
  { id: 'catalog', label: 'Library', icon: 'catalog', title: 'Library browser, tags, collections & compare' },
  { id: 'edit', label: 'Edit', icon: 'edit', title: 'Non-destructive Display-P3 darkroom edits' },
  { id: 'people', label: 'People', icon: 'people', title: 'Face regions, clusters & named people' },
  { id: 'settings', label: 'Settings', icon: 'settings', title: 'Config, library lifecycle & shortcuts' },
];

let lastEditWide = true;
let appReady = false;

function updateBreakpoint(shouldRender = appReady) {
  const w = window.innerWidth || 1280;
  const next = w < 768 ? 'mobile' : w <= 1024 ? 'tablet' : 'desktop';
  const nextWide = w > 1240;
  const wideChanged = store.view === 'edit' && nextWide !== lastEditWide;
  lastEditWide = nextWide;
  if (next !== store.breakpoint || wideChanged) {
    store.breakpoint = next;
    if (shouldRender) renderApp();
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
  if (!store.libraryInitialized) return;
  try {
    const [locs, defs, watchers, repos, cache, cfg] = await Promise.all([
      bridge.listLocations().catch(() => ({ locations: [] })),
      bridge.listLocationDefs().catch(() => ({ location_defs: [] })),
      bridge.listWatchers().catch(() => ({ watchers: [] })),
      bridge.getReposSync().catch(() => ({ remotes: [], sync_statuses: [] })),
      bridge.getCache().catch(() => null),
      bridge.getConfig().catch(() => null),
    ]);
    store.locations = locs.locations || [];
    store.locationDefs = defs.location_defs || [];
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
  const epoch = store.mutationEpoch;
  try {
    const [searchRes, tagsRes, colsRes, linksRes, confRes, docsRes] = await Promise.all([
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
      bridge.listConflicts().catch(() => ({ conflicts: [] })),
      bridge.listWorkspaceDocs().catch(() => ({ docs: [] })),
    ]);
    if (searchRes && store.mutationEpoch === epoch) {
      store.assets = searchRes.hits || [];
      if (searchRes.facets) store.facets = searchRes.facets;
    }
    store.tagTree = tagsRes.nodes || tagsRes.tree || [];
    store.collections = colsRes.collections || [];
    store.links = linksRes.suggestions || linksRes.links || [];
    store.conflicts = confRes.conflicts || [];
    store.workspaceDocs = docsRes.docs || [];
    if (store.activeAssetId && !store.assetDetails[store.activeAssetId]) {
      const targetId = store.activeAssetId;
      bridge
        .assetDetail(targetId)
        .then((det) => {
          store.assetDetails[targetId] = det;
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
    const [res, confRes] = await Promise.all([
      bridge.listEditBatches(),
      bridge.listConflicts().catch(() => ({ conflicts: [] })),
    ]);
    store.editBatches = res.batches || [];
    store.conflicts = confRes.conflicts || [];
    if (store.activeAssetId) {
      const targetId = store.activeAssetId;
      const det = await bridge.assetDetail(targetId).catch(() => null);
      if (det) store.assetDetails[targetId] = det;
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
  store.loupeZoom = 'fit';
  store.loupePan = { x: 0, y: 0 };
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
  const themeBtn = document.getElementById('theme-toggle-btn');

  if (themeBtn) {
    themeBtn.replaceChildren(
      icon(store.theme === 'dark' ? 'moon' : 'sun', 14),
      el('span', null, store.theme === 'dark' ? 'Darkroom' : 'Daylight')
    );
  }

  if (pill) {
    pill.textContent = store.libraryInitialized
      ? plural(store.libraryStatus?.assets ?? 0, 'asset')
      : 'No Library';
    pill.className = `status-chip ${store.libraryInitialized ? 'status-ok' : 'status-warn'}`;
    pill.title = store.libraryPath
      ? `Local Library cache: ${store.libraryPath}`
      : 'Centralized Library not initialized locally';
  }

  const makePrimaryButtons = () =>
    VIEWS.map((v) =>
      el(
        'button',
        {
          type: 'button',
          class: 'nav-btn',
          title: v.title,
          'aria-current': store.view === v.id ? 'page' : 'false',
          'data-testid': `nav-${v.id}`,
          onClick: () => navigateTo(v.id),
        },
        icon(v.icon, 15),
        el('span', null, v.label)
      )
    );

  const makeMobileButtons = () =>
    VIEWS.map((v) =>
      el(
        'button',
        {
          type: 'button',
          class: 'nav-btn mobile-nav-btn',
          title: v.title,
          'aria-current': store.view === v.id ? 'page' : 'false',
          'data-testid': `mobile-nav-${v.id}`,
          onClick: () => navigateTo(v.id),
        },
        el('span', { class: 'nav-icon-pill' }, icon(v.icon, 18)),
        el('span', { class: 'nav-label' }, v.label)
      )
    );

  mount(primary, ...makePrimaryButtons());
  mount(mobile, ...makeMobileButtons());
}

function renderApp() {
  renderNav();
  const main = document.getElementById('app-main');
  if (!main) return;
  main.dataset.view = store.view;

  const openEdit = (/** @type {string} */ assetId) => {
    store.setSingleSelection(assetId);
    navigateTo('edit');
  };
  const openConflictCompare = (/** @type {string} */ assetId) => {
    if (assetId) store.setSingleSelection(assetId);
    store.activeConflictAssetId = assetId || null;
    store.activeConflictIdx = 0;
    store.catalogSurface = 'conflicts';
    navigateTo('catalog');
  };

  const mod = viewModules[store.view];
  if (!mod) {
    loadViewModule(store.view).then(() => renderApp());
    mount(main, el('div', { class: 'empty-state muted' }, 'Loading workspace...'));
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
    viewNode = mod.renderEditView({ store, bridge, refreshCatalog, rerender: renderApp, onOpenConflictCompare: openConflictCompare });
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
      renderApp();
    });
  }

  const ssePill = document.getElementById('sse-indicator');
  bridge.onSseStatus((st) => {
    if (!ssePill) return;
    ssePill.textContent = st === 'open' ? 'Live' : st === 'connecting' ? 'Syncing' : 'Offline';
    ssePill.className = `status-chip ${st === 'open' ? 'status-ok' : st === 'connecting' ? 'status-warn' : 'status-err'}`;
  });

  bridge.onEvent(({ data }) => {
    if (!data || typeof data !== 'object') return;
    if (data.Planned) {
      const plan = data.Planned.plan || {};
      store.latestPlan = {
        items: plan.items || [],
        skipped: plan.skipped || [],
        is_sample: data.Planned.is_sample,
      };
      if (store.view === 'io' && store.ioSubtab === 'ingest' && !viewModules.io?.patchIngestLive?.(store)) {
        renderApp();
      }
    } else if (data.Progress) {
      store.latestTransfer = data.Progress;
      if (store.view === 'io' && store.ioSubtab === 'ingest' && !viewModules.io?.patchIngestLive?.(store)) {
        renderApp();
      }
    } else if (data.Finished) {
      store.latestTransfer = data.Finished.snapshot;
      if (store.view === 'io' && store.ioSubtab === 'ingest' && !viewModules.io?.patchIngestLive?.(store)) {
        renderApp();
      }
    } else if (data.IoStateUpdated) {
      Promise.all([refreshIo(), refreshCatalog()]).then(() => renderApp());
    } else if (data.CatalogMutated || data.EditApplied || data.PeopleUpdated || data.LibraryUpdated) {
      refreshCatalog().then(() => renderApp());
    }
  });

  window.addEventListener('resize', () => updateBreakpoint(appReady));

  window.addEventListener('keydown', (e) => {
    if (e.metaKey || e.ctrlKey || e.altKey || e.isComposing) return;
    const target = /** @type {HTMLElement | null} */ (e.target);
    if (target && (target.tagName === 'INPUT' || target.tagName === 'TEXTAREA' || target.tagName === 'SELECT' || target.isContentEditable)) {
      return;
    }
    const lower = e.key.toLowerCase();
    if (store.view === 'edit') {
      viewModules.edit?.setEditHeldKey?.(e.key, true);
      if (e.key === '\\') {
        store.editOverlays.beforeAfter = !store.editOverlays.beforeAfter;
        renderApp();
      } else if (lower === 'j') {
        store.editOverlays.clipping = !store.editOverlays.clipping;
        renderApp();
      } else if (lower === 'r') {
        store.editOverlays.crop = !store.editOverlays.crop;
        renderApp();
      } else if (lower === 'f') {
        store.editOverlays.faces = !store.editOverlays.faces;
        renderApp();
      }
      return;
    }
    const isCull = store.view === 'io' && store.ioSubtab === 'cull';
    if (store.view === 'catalog' || isCull) {
      const assets = store.getActiveViewAssets();
      const active = store.resolveActiveInList(assets);
      if (!assets.length || !active) return;
      const idx = Math.max(0, assets.findIndex((a) => a.asset_id === active.asset_id));
      const validIds = new Set(assets.map((a) => a.asset_id));
      const advanceIfCull = () => {
        if (isCull && store.cullAutoAdvance) {
          const next = assets[idx + 1];
          if (next) store.setSingleSelection(next.asset_id);
        }
      };
      const applyPatch = (/** @type {Record<string, any>} */ patch) => {
        const ids = store.getSelectedAssetIds().filter((id) => validIds.has(id));
        if (!ids.length) return;
        const byId = new Map(assets.map((/** @type {any} */ a) => [a.asset_id, a]));
        const snap = store.applyOptimisticAssetPatch(ids, patch);
        advanceIfCull();
        renderApp();
        const req = isCull
          ? bridge.cullDecide({
              session_id: 'default',
              decisions: ids.map((id) => ({
                key: id,
                asset_id: id,
                ...patch,
                copy: (patch.flag !== undefined ? patch.flag : byId.get(id)?.flag) !== 'reject',
              })),
              persist_to_catalog: true,
            })
          : bridge.catalogRateFlagLabel({ asset_ids: ids, ...patch });
        req
          .then(() => refreshCatalog())
          .then(renderApp)
          .catch((err) => {
            store.restoreAssetsSnapshot(snap);
            renderApp();
            toast(/** @type {Error} */ (err).message, 'err');
          });
      };
      if (e.key === 'ArrowRight' || e.key === 'ArrowDown') {
        const next = assets[Math.min(assets.length - 1, idx + 1)];
        if (next) { store.setSingleSelection(next.asset_id); renderApp(); }
      } else if (e.key === 'ArrowLeft' || e.key === 'ArrowUp') {
        const prev = assets[Math.max(0, idx - 1)];
        if (prev) { store.setSingleSelection(prev.asset_id); renderApp(); }
      } else if (lower === 'g') {
        if (store.view === 'catalog') store.catalogSurface = 'grid';
        else store.cullSurface = 'grid';
        renderApp();
      } else if (e.key === ' ' && store.activeAssetId) {
        e.preventDefault();
        if (store.view === 'catalog') store.catalogSurface = 'loupe';
        else store.cullSurface = 'loupe';
        renderApp();
      } else if (lower === 'c' && store.activeAssetId) {
        if (store.view === 'catalog') store.catalogSurface = 'compare';
        else store.cullSurface = 'compare';
        renderApp();
      } else if (lower === 'e' && store.activeAssetId) {
        navigateTo('edit');
      } else if (e.key.length === 1 && '012345'.includes(e.key) && store.activeAssetId) {
        applyPatch({ rating: Number(e.key) });
      } else if (e.key.length === 1 && '6789'.includes(e.key) && store.activeAssetId) {
        const map = /** @type {Record<string, string>} */ ({ '6': 'red', '7': 'yellow', '8': 'green', '9': 'blue' });
        applyPatch({ color_label: map[e.key] });
      } else if (['p', 'u', 'x'].includes(lower) && store.activeAssetId) {
        applyPatch({ flag: lower === 'p' ? 'pick' : lower === 'x' ? 'reject' : 'unflagged' });
      }
    }
  });

  window.addEventListener('keyup', (e) => {
    if (store.view === 'edit') viewModules.edit?.setEditHeldKey?.(e.key, false);
  });

  store.subscribe(() => renderNav());
}

async function boot() {
  updateBreakpoint(false);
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
  appReady = true;
  renderApp();
}

boot().catch((err) => {
  toast(/** @type {Error} */ (err).message || 'Boot failed', 'err');
});
