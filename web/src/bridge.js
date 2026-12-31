// @ts-check

/**
 * Unified transport bridge over HTTP/SSE (`/api/*`, `/api/media/*`, `/api/events`)
 * with native Tauri IPC (`__TAURI_INTERNALS__` / `mud://`) hook readiness.
 */
export class TransportBridge {
  /**
   * @param {string} [baseUrl]
   */
  constructor(baseUrl = '') {
    this.baseUrl = baseUrl.replace(/\/+$/, '');
    /** @type {EventSource | null} */
    this.sse = null;
    /** @type {Set<(ev: { type: string, data: any }) => void>} */
    this.listeners = new Set();
    /** @type {Set<(status: 'connecting' | 'open' | 'closed') => void>} */
    this.statusListeners = new Set();
    this.isTauri = typeof window !== 'undefined' &&
      (Boolean(/** @type {any} */ (window).__TAURI_INTERNALS__) ||
       window.location.protocol === 'mud:');
  }

  /**
   * Optional Tauri IPC bridge hook when running inside desktop/mobile native shells.
   * @param {string} cmd
   * @param {Record<string, any>} [args]
   * @returns {Promise<any> | null}
   */
  tryTauriInvoke(cmd, args = {}) {
    const tauri = /** @type {any} */ (window).__TAURI_INTERNALS__;
    if (tauri && typeof tauri.invoke === 'function') {
      return tauri.invoke(cmd, args);
    }
    return null;
  }

  /**
   * @param {'GET' | 'HEAD' | 'POST' | 'PUT' | 'PATCH' | 'DELETE'} method
   * @param {string} path
   * @param {any} [body]
   * @returns {Promise<any>}
   */
  async request(method, path, body = undefined) {
    const url = `${this.baseUrl}${path}`;
    /** @type {RequestInit} */
    const init = {
      method,
      credentials: 'same-origin',
      headers: {},
    };
    if (method !== 'GET' && method !== 'HEAD') {
      init.headers = { 'Content-Type': 'application/json' };
      init.body = JSON.stringify(body === undefined ? {} : body);
    }
    const resp = await fetch(url, init);
    const ct = resp.headers.get('content-type') || '';
    const isJson = ct.includes('application/json');
    const payload = isJson ? await resp.json() : await resp.text();
    if (!resp.ok) {
      const msg =
        (isJson && payload && typeof payload.error === 'string' && payload.error) ||
        `HTTP ${resp.status}`;
      const err = /** @type {Error & { status?: number, code?: string }} */ (new Error(msg));
      err.status = resp.status;
      if (isJson && payload && typeof payload.code === 'string') {
        err.code = payload.code;
      }
      throw err;
    }
    return payload;
  }

  /**
   * @param {string} path
   * @param {any} body
   * @returns {Promise<Blob>}
   */
  async postBlob(path, body) {
    const resp = await fetch(`${this.baseUrl}${path}`, {
      method: 'POST',
      credentials: 'same-origin',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
    });
    if (!resp.ok) {
      const txt = await resp.text();
      throw new Error(txt || `HTTP ${resp.status}`);
    }
    return resp.blob();
  }

  /** @param {(ev: { type: string, data: any }) => void} fn */
  onEvent(fn) {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  /** @param {(status: 'connecting' | 'open' | 'closed') => void} fn */
  onSseStatus(fn) {
    this.statusListeners.add(fn);
    return () => this.statusListeners.delete(fn);
  }

  /** @param {'connecting' | 'open' | 'closed'} status */
  emitStatus(status) {
    for (const fn of this.statusListeners) fn(status);
  }

  connectEvents() {
    if (this.sse || typeof EventSource === 'undefined') return;
    this.emitStatus('connecting');
    const es = new EventSource(`${this.baseUrl}/api/events`, { withCredentials: true });
    this.sse = es;
    es.onopen = () => this.emitStatus('open');
    es.onerror = () => this.emitStatus('closed');
    const handleFrame = (/** @type {MessageEvent} */ e) => {
      try {
        const parsed = JSON.parse(e.data);
        const type = e.type && e.type !== 'message' ? e.type : (parsed?.type || 'backend_event');
        for (const fn of this.listeners) fn({ type, data: parsed });
      } catch {
        // Ignore keepalive or malformed frame.
      }
    };
    es.onmessage = handleFrame;
    es.addEventListener('backend_event', handleFrame);
  }

  // Auth & Health
  capabilities() { return this.request('GET', '/api/capabilities'); }
  authStatus() { return this.request('GET', '/api/auth/status'); }
  authenticate(/** @type {string} */ token) { return this.request('POST', '/api/auth', { token }); }

  // Onboarding & Library
  /** @param {string} [path] */
  libraryStatus(path) {
    const q = path ? `?path=${encodeURIComponent(path)}` : '';
    return this.request('GET', `/api/library/status${q}`);
  }
  libraryInit(/** @type {any} */ body = {}) { return this.request('POST', '/api/library/init', body); }
  libraryOpen(/** @type {any} */ body = {}) { return this.request('POST', '/api/library/open', body); }
  libraryImport(/** @type {any} */ body) {
    return this.request('POST', '/api/library/import', {
      path: body.library_path,
      source_path: body.source_path,
      format: body.format && body.format !== 'auto' ? body.format : undefined,
      dry_run: Boolean(body.dry_run),
      ignore_locks: Boolean(body.ignore_locks),
    });
  }
  libraryMirrorGet() { return this.request('GET', '/api/io/repo/status'); }
  libraryMirror(/** @type {any} */ body) {
    if (body.action === 'add') return this.request('POST', '/api/io/repo/remotes', body);
    if (body.action === 'remove') return this.request('DELETE', `/api/io/repo/remotes/${encodeURIComponent(body.name || body.remote)}`);
    return this.request('POST', '/api/io/repo/sync', {
      remote_name: body.remote,
      direction: body.action === 'push' || body.action === 'pull' ? body.action : 'sync',
      all: !body.remote,
    });
  }
  libraryMigrate(/** @type {any} */ body) { return this.request('POST', '/api/library/migrate', body); }
  libraryMerge(/** @type {any} */ body) { return this.request('POST', '/api/library/merge', body); }
  librarySplit(/** @type {any} */ body) { return this.request('POST', '/api/library/split', body); }

  // I/O
  getConfig() { return this.request('GET', '/api/config'); }
  doctor(/** @type {any} */ body) { return this.request('POST', '/api/doctor', body); }
  plan(/** @type {any} */ body) { return this.request('POST', '/api/plan', body); }
  startTransfer(/** @type {any} */ body) { return this.request('POST', '/api/transfers', body); }
  cancelTransfer(/** @type {number} */ jobId) { return this.request('POST', `/api/transfers/${jobId}/cancel`, {}); }
  listLocations() { return this.request('GET', '/api/library/locations'); }
  listLocationDefs() { return this.request('GET', '/api/library/locations/defs'); }
  upsertLocationDef(/** @type {any} */ body) { return this.request('POST', '/api/library/locations/defs', body); }
  setLocationAlias(/** @type {any} */ body) { return this.request('POST', '/api/library/locations/alias', body); }
  listWorkspaceDocs(/** @type {string} */ namespace = '') {
    const q = namespace ? `?namespace=${encodeURIComponent(namespace)}` : '';
    return this.request('GET', `/api/workspace/docs${q}`);
  }
  upsertWorkspaceDoc(/** @type {string} */ namespace, /** @type {string} */ docId, /** @type {any} */ body) {
    return this.request('PUT', `/api/workspace/docs/${encodeURIComponent(namespace)}/${encodeURIComponent(docId)}`, body);
  }
  deleteWorkspaceDoc(/** @type {string} */ namespace, /** @type {string} */ docId) {
    return this.request('DELETE', `/api/workspace/docs/${encodeURIComponent(namespace)}/${encodeURIComponent(docId)}`);
  }
  upsertLocation(/** @type {any} */ body) {
    return this.request('POST', '/api/library/locations/register', {
      location_id: body.id || body.location_id,
      name: body.name,
      uri: body.uri,
      role: body.role || 'source_only',
      scan: Boolean(body.scan),
    });
  }
  probeLocations(/** @type {any} */ body = {}) {
    return this.request('POST', '/api/library/locations/probe', {
      location_id: body?.id || body?.location_id,
    });
  }
  deleteLocation(/** @type {string} */ id) {
    return this.request('DELETE', `/api/library/locations/${encodeURIComponent(id)}`);
  }
  ioIndex(/** @type {{ location_id?: string, q?: string, limit?: number }} */ params = {}) {
    const qs = new URLSearchParams();
    if (params.location_id) qs.set('location_id', params.location_id);
    if (params.q) qs.set('q', params.q);
    if (params.limit) qs.set('limit', String(params.limit));
    const q = qs.toString();
    return this.request('GET', `/api/io/index${q ? `?${q}` : ''}`);
  }
  scanLocation(/** @type {any} */ body) {
    return this.request('POST', '/api/library/locations/scan', { location_id: body.id || body.location_id });
  }
  rebindLocations(/** @type {any} */ body) { return this.request('POST', '/api/library/locations/rebind', body); }
  listWatchers() { return this.request('GET', '/api/io/watchers'); }
  upsertWatcher(/** @type {any} */ body) {
    if (body.enabled !== undefined && !body.sources && body.id) {
      return this.request('POST', `/api/io/watchers/${encodeURIComponent(body.id)}/${body.enabled ? 'enable' : 'disable'}`, {});
    }
    return this.request('POST', '/api/io/watchers', body);
  }
  runWatcher(/** @type {string} */ id) { return this.request('POST', `/api/io/watchers/${encodeURIComponent(id)}/run-once`, {}); }
  deleteWatcher(/** @type {string} */ id) { return this.request('DELETE', `/api/io/watchers/${encodeURIComponent(id)}`); }
  getReposSync() { return this.request('GET', '/api/io/repo/status'); }
  syncRepos(/** @type {any} */ body = {}) {
    return this.request('POST', '/api/io/repo/sync', {
      remote_name: body.remote_name || body.remote,
      direction: body.direction || 'sync',
      all: !body.remote_name && !body.remote,
    });
  }
  getCache() { return this.request('GET', '/api/io/cache/status'); }
  mutateCache(/** @type {any} */ body) {
    return this.request('POST', '/api/io/cache/prune', { target_bytes: body.target_bytes });
  }
  /** @param {string} [source] */
  cullSessions(source) {
    const q = source ? `?source=${encodeURIComponent(source)}` : '';
    return this.request('GET', `/api/io/cull/sessions${q}`);
  }
  cullDecide(/** @type {any} */ body) { return this.request('POST', '/api/io/cull/decide', body); }
  cullCommit(/** @type {any} */ body) { return this.request('POST', '/api/io/cull/commit', body); }

  // Catalog
  catalogOpen(/** @type {any} */ body = {}) { return this.request('POST', '/api/catalog/open', body); }
  catalogSearch(/** @type {any} */ body) { return this.request('POST', '/api/catalog/search', body); }
  catalogFacets(/** @type {any} */ body = {}) { return this.request('POST', '/api/catalog/facets', body); }
  catalogConvert(/** @type {any} */ body) { return this.request('POST', '/api/catalog/convert', body); }
  catalogSync(/** @type {any} */ body) { return this.request('POST', '/api/catalog/sync', body); }
  catalogRateFlagLabel(/** @type {any} */ body) { return this.request('POST', '/api/catalog/rate-flag-label', body); }
  catalogMetadata(/** @type {any} */ body) { return this.request('POST', '/api/catalog/metadata', body); }
  catalogTags() { return this.request('GET', '/api/catalog/tag-tree'); }
  catalogAddTag(/** @type {any} */ body) { return this.request('POST', '/api/catalog/tags', { action: 'add', ...body }); }
  catalogRemoveTag(/** @type {any} */ body) { return this.request('POST', '/api/catalog/tags', { action: 'remove', ...body }); }
  catalogRenameTag(/** @type {any} */ body) {
    return this.request('POST', '/api/catalog/tags', { action: 'rename', from_tag: body.source || body.from_tag, to_tag: body.target || body.to_tag });
  }
  catalogReparentTag(/** @type {any} */ body) {
    return this.request('POST', '/api/catalog/tags', { action: 'reparent', from_tag: body.source || body.from_tag, new_parent: body.new_parent });
  }
  catalogMergeTag(/** @type {any} */ body) {
    return this.request('POST', '/api/catalog/tags', { action: 'merge', from_tag: body.source || body.from_tag, to_tag: body.target || body.to_tag });
  }
  catalogDeleteTag(/** @type {any} */ body) {
    return this.request('POST', '/api/catalog/tags', { action: 'delete', tag: body.tag || body.from_tag, recursive: Boolean(body.recursive) });
  }
  listCollections() { return this.request('GET', '/api/catalog/collections'); }
  upsertCollection(/** @type {any} */ body) {
    return this.request('POST', '/api/catalog/collections', { action: 'upsert', ...body });
  }
  mutateCollectionItems(/** @type {any} */ body) {
    return this.request('POST', '/api/catalog/collections', body);
  }
  deleteCollection(/** @type {string} */ id) {
    return this.request('POST', '/api/catalog/collections', { action: 'delete', id });
  }
  listLinks() { return this.request('GET', '/api/library/link-suggestions'); }
  resolveLink(/** @type {string} */ suggestionId, /** @type {boolean} */ confirm) {
    return this.request('POST', `/api/library/link-suggestions/${encodeURIComponent(suggestionId)}/${confirm ? 'confirm' : 'reject'}`, {});
  }
  listConflicts() { return this.request('GET', '/api/catalog/conflicts'); }
  resolveConflict(/** @type {any} */ body) { return this.request('POST', '/api/catalog/conflicts/resolve', body); }
  publishCatalog(/** @type {any} */ body) { return this.request('POST', '/api/catalog/publish', body); }

  // Media, Edit, People & Settings
  /**
   * @param {'thumb' | 'preview' | 'full'} tier
   * @param {string} assetId
   * @param {number} [epoch]
   */
  mediaUrl(tier, assetId, epoch) {
    const q = epoch !== undefined ? `?epoch=${epoch}` : '';
    return `${this.baseUrl}/api/media/${tier}/${encodeURIComponent(assetId)}${q}`;
  }
  assetDetail(/** @type {string} */ assetId) {
    return this.request('GET', `/api/media/detail/${encodeURIComponent(assetId)}`);
  }
  listEditBatches() { return this.request('GET', '/api/edit/batches'); }
  editApply(/** @type {any} */ body) { return this.request('POST', '/api/edit/apply', body); }
  editMatchLook(/** @type {any} */ body) { return this.request('POST', '/api/edit/match-look', body); }
  editAutoLevel(/** @type {any} */ body) { return this.request('POST', '/api/edit/auto-level', body); }
  editCrop(/** @type {any} */ body) { return this.request('POST', '/api/edit/crop', body); }
  editUndoBatch(/** @type {any} */ body) { return this.request('POST', '/api/edit/undo-batch', body); }
  editPreviewJson(/** @type {any} */ body) {
    return this.request('POST', '/api/edit/preview', { proxy_only: false, ...body, format: 'json' });
  }
  peopleClusters() { return this.request('GET', '/api/people'); }
  peopleNameCluster(/** @type {any} */ body) { return this.request('POST', '/api/people/clusters/name', body); }
  peopleMerge(/** @type {any} */ body) { return this.request('POST', '/api/people/merge', body); }
  peopleSplit(/** @type {any} */ body) { return this.request('POST', '/api/people/split', body); }
  peopleRename(/** @type {{ person_id: string, display_name: string, path?: string }} */ body) {
    return this.request('POST', '/api/people/rename', body);
  }
  peopleDismiss(/** @type {any} */ body) { return this.request('POST', '/api/people/clusters/dismiss', body); }
  peopleRegion(/** @type {any} */ body) { return this.request('POST', '/api/people/regions', body); }
  peopleConfirm(/** @type {any} */ body) { return this.request('POST', '/api/people/confirm', body); }
  peopleReject(/** @type {any} */ body) { return this.request('POST', '/api/people/reject', body); }
  settingsGet() { return this.request('GET', '/api/settings'); }
  settingsSave(/** @type {any} */ body) { return this.request('PUT', '/api/settings', body); }
}
