// @ts-check

/**
 * @typedef {'onboarding' | 'catalog' | 'edit'} ViewId
 * @typedef {'appearance' | 'keyboard' | 'setup' | 'locations' | 'watchers' | 'ingest' | 'repos' | 'advanced'} BackOfficeTab
 * @typedef {'locations' | 'watchers' | 'ingest' | 'repos'} IoSubtab
 */

export const INITIAL_EDIT_DELTA = {
  ev_delta: 0,
  wb_temp_k: 5500,
  wb_tint: 0,
  contrast: 0,
  highlights: 0,
  shadows: 0,
  whites: 0,
  blacks: 0,
  clarity: 0,
  vibrance: 0,
  saturation: 0,
  rotation_deg: 0,
  crop: null,
  tone_curve: [
    { x: 0, y: 0 },
    { x: 0.25, y: 0.25 },
    { x: 0.75, y: 0.75 },
    { x: 1, y: 1 },
  ],
};

export class AppStore {
  constructor() {
    /** @type {Set<(changedKey?: string) => void>} */
    this.listeners = new Set();
    /** @type {ViewId} */
    this.view = 'catalog';
    /** @type {boolean} */
    this.backOfficeOpen = false;
    /** @type {IoSubtab} */
    this.ioSubtab = 'locations';
    /** @type {'dark' | 'light'} */
    this.theme = 'dark';
    /** @type {'desktop' | 'tablet' | 'mobile'} */
    this.breakpoint = 'desktop';

    // Library & Onboarding
    this.libraryInitialized = false;
    this.libraryPath = '';
    /** @type {any} */
    this.libraryStatus = null;

    // I/O
    /** @type {any[]} */
    this.locations = [];
    /** @type {any[]} */
    this.locationDefs = [];
    /** @type {any[]} */
    this.indexEntries = [];
    this.indexTotal = 0;
    this.indexQueried = false;
    /** @type {any[]} */
    this.watchers = [];
    /** @type {any[]} */
    this.repos = [];
    /** @type {any[]} */
    this.repoRecords = [];
    /** @type {any} */
    this.cacheInfo = null;
    /** @type {any} */
    this.defaultRoute = null;
    /** @type {any} */
    this.latestPlan = null;
    /** @type {any} */
    this.latestTransfer = null;
    /** @type {'copy' | 'move'} */
    this.ingestMode = 'copy';
    /** @type {'balanced' | 'quiet' | 'ludicrous'} */
    this.ingestPreset = 'balanced';
    /** @type {string[]} */
    this.queuedCullIds = [];
    this.cullAutoAdvance = true;
    /** @type {'grid' | 'loupe' | 'compare'} */
    this.cullSurface = 'grid';
    /** @type {'fit' | '1:1' | '2:1'} */
    this.loupeZoom = 'fit';
    this.loupePan = { x: 0, y: 0 };
    this.mutationEpoch = 0;

    // Catalog
    /** @type {any[]} */
    this.assets = [];
    /** @type {any} */
    this.facets = null;
    /** @type {any[]} */
    this.tagTree = [];
    /** @type {any[]} */
    this.collections = [];
    /** @type {any[]} */
    this.links = [];
    /** @type {any[]} */
    this.conflicts = [];
    /** @type {any[]} */
    this.workspaceDocs = [];
    this.searchQuery = '';
    this.selectedTag = '';
    this.selectedCollection = '';
    this.selectedPersonId = '';
    /** @type {Set<string>} */
    this.selectedIds = new Set();
    /** @type {string | null} */
    this.activeAssetId = null;
    /** @type {Record<string, any>} */
    this.assetDetails = {};
    this.catalogSurface = /** @type {'grid' | 'compare' | 'cull' | 'links' | 'conflicts' | 'people'} */ ('grid');
    this.catalogInspectorOpen = false;
    /** @type {string | null} */
    this.activeConflictAssetId = null;
    this.activeConflictIdx = 0;

    // Edit
    this.editDelta = /** @type {any} */ ({ ...INITIAL_EDIT_DELTA });
    /** @type {any[]} */
    this.editBatches = [];
    this.editVariant = 'master';
    this.editOverlays = {
      clipping: false,
      beforeAfter: false,
      crop: false,
      faces: true,
    };

    // People
    /** @type {{ people: any[], clusters: any[], asset_regions?: Record<string, any[]> }} */
    this.peopleOverview = { people: [], clusters: [] };

    // Settings
    /** @type {any} */
    this.settings = null;
  }

  /** @param {(changedKey?: string) => void} fn */
  subscribe(fn) {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  /** @param {string} [key] */
  notify(key = 'all') {
    for (const fn of this.listeners) fn(key);
  }

  /** @param {'dark' | 'light'} theme */
  setTheme(theme) {
    this.theme = theme;
    const hex = theme === 'dark' ? '#101012' : '#f6f6f3';
    document.documentElement.setAttribute('data-theme', theme);
    document.documentElement.style.background = hex;
    const meta = document.getElementById('theme-color-meta');
    if (meta) meta.setAttribute('content', hex);
    try {
      window.localStorage.setItem('mudroom.theme', theme);
    } catch {
      // Ignore storage failures in private contexts.
    }
    this.notify('theme');
  }

  /**
   * Apply a 0ms optimistic patch to matching assets in memory and return a per-field rollback snapshot.
   * @param {string[]} assetIds
   * @param {{
   *   rating?: number,
   *   flag?: string,
   *   color_label?: string | null,
   *   add_tags?: string[],
   *   remove_tags?: string[],
   * }} patch
   * @returns {Array<{ asset_id: string, rating?: any, flag?: any, color_label?: any, tags?: string[] }>}
   */
  applyOptimisticAssetPatch(assetIds, patch) {
    this.mutationEpoch++;
    const idSet = new Set(assetIds);
    const hasRating = 'rating' in patch && patch.rating !== undefined;
    const hasFlag = 'flag' in patch && patch.flag !== undefined;
    const hasColor = 'color_label' in patch && patch.color_label !== undefined;
    const hasTags = (Array.isArray(patch.add_tags) && patch.add_tags.length > 0) ||
      (Array.isArray(patch.remove_tags) && patch.remove_tags.length > 0);
    /** @type {Array<{ asset_id: string, rating?: any, flag?: any, color_label?: any, tags?: string[] }>} */
    const snapshot = [];
    for (const a of this.assets || []) {
      if (!idSet.has(a.asset_id)) continue;
      /** @type {{ asset_id: string, rating?: any, flag?: any, color_label?: any, tags?: string[] }} */
      const entry = { asset_id: a.asset_id };
      if (hasRating) {
        entry.rating = a.rating;
        a.rating = patch.rating;
      }
      if (hasFlag) {
        entry.flag = a.flag;
        a.flag = patch.flag;
      }
      if (hasColor) {
        entry.color_label = a.color_label;
        a.color_label = patch.color_label;
      }
      if (hasTags) {
        entry.tags = Array.isArray(a.tags) ? [...a.tags] : [];
        let nextTags = Array.isArray(a.tags) ? [...a.tags] : [];
        if (Array.isArray(patch.add_tags) && patch.add_tags.length) {
          const next = new Set(nextTags);
          for (const t of patch.add_tags) next.add(t);
          nextTags = Array.from(next);
        }
        if (Array.isArray(patch.remove_tags) && patch.remove_tags.length) {
          const rem = new Set(patch.remove_tags);
          nextTags = nextTags.filter((/** @type {string} */ t) => !rem.has(t));
        }
        a.tags = nextTags;
      }
      snapshot.push(entry);
    }
    return snapshot;
  }

  /**
   * Restore only the patched asset fields from an optimistic rollback snapshot.
   * @param {Array<{ asset_id: string, rating?: any, flag?: any, color_label?: any, tags?: string[] }>} snapshot
   */
  restoreAssetsSnapshot(snapshot) {
    if (!snapshot || !snapshot.length) return;
    this.mutationEpoch++;
    const byId = new Map(snapshot.map((s) => [s.asset_id, s]));
    for (const a of this.assets || []) {
      const prev = byId.get(a.asset_id);
      if (!prev) continue;
      if ('rating' in prev) a.rating = prev.rating;
      if ('flag' in prev) a.flag = prev.flag;
      if ('color_label' in prev) a.color_label = prev.color_label;
      if ('tags' in prev) a.tags = prev.tags;
    }
  }

  /** @returns {any[]} */
  getCullAssets() {
    const all = this.assets || [];
    if (!this.queuedCullIds.length) return all;
    const queued = new Set(this.queuedCullIds);
    return all.filter((a) => queued.has(a.asset_id));
  }

  /** @returns {any[]} */
  getActiveViewAssets() {
    return this.view === 'catalog' && this.catalogSurface === 'cull' ? this.getCullAssets() : (this.assets || []);
  }

  /**
   * Resolve the active asset inside `list`, keeping `activeAssetId` and `selectedIds` synchronized.
   * @param {any[]} list
   * @returns {any | null}
   */
  resolveActiveInList(list) {
    if (!list || !list.length) return null;
    const valid = new Set(list.map((a) => a.asset_id));
    const hit = this.activeAssetId && valid.has(this.activeAssetId)
      ? list.find((a) => a.asset_id === this.activeAssetId) || list[0]
      : null;
    if (hit) {
      if (this.selectedIds.size > 0) {
        for (const id of Array.from(this.selectedIds)) {
          if (!valid.has(id)) this.selectedIds.delete(id);
        }
      }
      if (this.selectedIds.size === 0) {
        this.selectedIds = new Set([hit.asset_id]);
      }
      return hit;
    }
    this.activeAssetId = list[0].asset_id;
    this.selectedIds = new Set([list[0].asset_id]);
    this.loupeZoom = 'fit';
    this.loupePan = { x: 0, y: 0 };
    return list[0];
  }

  /** @returns {string[]} */
  getSelectedAssetIds() {
    if (this.selectedIds.size > 0) return Array.from(this.selectedIds);
    return this.activeAssetId ? [this.activeAssetId] : [];
  }

  /** @param {string} id */
  setSingleSelection(id) {
    if (this.activeAssetId !== id) {
      this.loupeZoom = 'fit';
      this.loupePan = { x: 0, y: 0 };
    }
    this.activeAssetId = id;
    this.selectedIds = new Set(id ? [id] : []);
    this.notify('selection');
  }

  /**
   * @param {string} id
   * @param {boolean} shift
   * @param {boolean} multi
   * @param {any[]} list
   */
  selectAssetClick(id, shift, multi, list) {
    if (shift && this.activeAssetId) {
      const ids = list.map((a) => a.asset_id);
      const a = ids.indexOf(this.activeAssetId);
      const b = ids.indexOf(id);
      if (a >= 0 && b >= 0) {
        const [lo, hi] = a <= b ? [a, b] : [b, a];
        for (let i = lo; i <= hi; i++) this.selectedIds.add(ids[i]);
        this.activeAssetId = id;
        this.notify('selection');
        return;
      }
    }
    if (multi) {
      if (this.selectedIds.has(id)) this.selectedIds.delete(id);
      else this.selectedIds.add(id);
      this.activeAssetId = id;
    } else {
      this.activeAssetId = id;
      this.selectedIds = new Set([id]);
    }
    this.notify('selection');
  }
}

/** @param {AppStore} store */
export function buildCatalogQuery(store) {
  const parts = [];
  if (store.searchQuery && store.searchQuery.trim()) parts.push(store.searchQuery.trim());
  if (store.selectedPersonId) {
    const pHit = (store.peopleOverview?.people || []).find((p) => p.person?.id === store.selectedPersonId);
    const term = String(pHit?.person?.display_name || store.selectedPersonId).replace(/"/g, '');
    parts.push(`person:"${term}"`);
  }
  return parts.join(' ');
}
