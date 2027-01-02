// @ts-check

/** Unified HTTP/SSE + optional Tauri IPC (`__TAURI_INTERNALS__`) transport bridge. */
export class TransportBridge {
  /** @param {string} [baseUrl] */
  constructor(baseUrl = '') {
    this.baseUrl = baseUrl.replace(/\/+$/, '');
    /** @type {EventSource | null} */
    this.sse = null;
    this.tauriEventsReady = false;
    /** @type {Set<(ev: { type: string, data: any }) => void>} */
    this.listeners = new Set();
    /** @type {Set<(status: 'connecting' | 'open' | 'closed') => void>} */
    this.statusListeners = new Set();
    this.isTauri = typeof window !== 'undefined' && Boolean(/** @type {any} */ (window).__TAURI_INTERNALS__);
  }

  /** @param {string} cmd @param {any} [args] @param {Record<string, any>} [opts] @returns {Promise<any> | null} */
  tryTauriInvoke(cmd, args = {}, opts = undefined) {
    const tauri = /** @type {any} */ (window).__TAURI_INTERNALS__;
    return tauri && typeof tauri.invoke === 'function' ? tauri.invoke(cmd, args, opts) : null;
  }

  pickImportFolder() { return this.tryTauriInvoke('pick_import_folder'); }
  pickImportFiles() { return this.tryTauriInvoke('pick_import_files'); }

  /** @param {number} status @param {any} payload */
  failReply(status, payload) {
    const msg = (payload && typeof payload.error === 'string' && payload.error) || `HTTP ${status}`;
    const err = /** @type {Error & { status?: number, code?: string, payload?: any }} */ (new Error(msg));
    err.status = status;
    if (payload && typeof payload === 'object') { err.payload = payload; if (typeof payload.code === 'string') err.code = payload.code; }
    throw err;
  }

  /** @param {{ status: number, body?: any }} res */
  unpackReply(res) {
    if (res.status < 200 || res.status >= 300) this.failReply(res.status, res.body);
    return res.body ?? null;
  }

  /** @param {'GET' | 'HEAD' | 'POST' | 'PUT' | 'PATCH' | 'DELETE'} method @param {string} path @param {any} [body] @returns {Promise<any>} */
  async request(method, path, body = undefined) {
    if (this.isTauri) {
      return this.unpackReply(await this.tryTauriInvoke('api_request', {
        method, path, body: method !== 'GET' && method !== 'HEAD' ? (body ?? {}) : undefined,
      }));
    }
    /** @type {RequestInit} */
    const init = { method, credentials: 'same-origin', headers: {} };
    if (method !== 'GET' && method !== 'HEAD') {
      init.headers = { 'Content-Type': 'application/json' };
      init.body = JSON.stringify(body ?? {});
    }
    const resp = await fetch(`${this.baseUrl}${path}`, init);
    const isJson = (resp.headers.get('content-type') || '').includes('application/json');
    const payload = isJson ? await resp.json() : await resp.text();
    if (!resp.ok) this.failReply(resp.status, isJson ? payload : null);
    return payload;
  }

  /** @param {string} p */
  _get(p) { return this.request('GET', p); }
  /** @param {string} p */
  _post(p, b = undefined) { return this.request('POST', p, b); }
  /** @param {string} p */
  _del(p) { return this.request('DELETE', p); }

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
    if (this.isTauri) {
      if (this.tauriEventsReady) return;
      const t = /** @type {any} */ (window).__TAURI_INTERNALS__;
      if (!t || typeof t.invoke !== 'function' || typeof t.transformCallback !== 'function') return;
      this.tauriEventsReady = true;
      const cb = t.transformCallback((/** @type {any} */ ev) => {
        try {
          const parsed = typeof ev?.payload === 'string' ? JSON.parse(ev.payload) : ev?.payload;
          if (!parsed || typeof parsed !== 'object') return;
          const type = parsed.type || 'backend_event';
          for (const fn of this.listeners) fn({ type, data: parsed });
        } catch {}
      });
      t.invoke('plugin:event|listen', { event: 'mudroom-event', target: { kind: 'Any' }, handler: cb })
        .then(() => this.emitStatus('open'))
        .catch(() => { this.tauriEventsReady = false; this.emitStatus('closed'); });
      return;
    }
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
  authStatus() { return this._get('/api/auth/status'); }
  authenticate(token) { return this._post('/api/auth', { token }); }

  // Onboarding & Library
  libraryStatus(path = '') { return this._get(`/api/library/status${path ? `?path=${encodeURIComponent(path)}` : ''}`); }
  libraryInit(body = {}) { return this._post('/api/library/init', body); }
  libraryOpen(body = {}) { return this._post('/api/library/open', body); }
  libraryImport(body) {
    return this._post('/api/library/import', {
      path: body.library_path,
      source_path: body.source_path,
      format: body.format && body.format !== 'auto' ? body.format : undefined,
      dry_run: Boolean(body.dry_run),
      ignore_locks: Boolean(body.ignore_locks),
    });
  }
  libraryMirror(body) {
    if (body.action === 'add') return this._post('/api/io/repo/remotes', body);
    if (body.action === 'remove') return this._del(`/api/io/repo/remotes/${encodeURIComponent(body.name || body.remote)}`);
    return this._post('/api/io/repo/sync', {
      remote_name: body.remote,
      direction: body.action === 'push' || body.action === 'pull' ? body.action : 'sync',
      all: !body.remote,
    });
  }
  libraryMigrate(body) { return this._post('/api/library/migrate', body); }
  libraryMerge(body) { return this._post('/api/library/merge', body); }
  librarySplit(body) { return this._post('/api/library/split', body); }

  // I/O
  getConfig() { return this._get('/api/config'); }
  plan(body) { return this._post('/api/plan', body); }
  startTransfer(body) { return this._post('/api/transfers', body); }
  listLocations() { return this._get('/api/library/locations'); }
  listLocationDefs() { return this._get('/api/library/locations/defs'); }
  upsertLocationDef(body) { return this._post('/api/library/locations/defs', body); }
  setLocationAlias(body) { return this._post('/api/library/locations/alias', body); }
  listWorkspaceDocs(namespace = '') {
    return this._get(`/api/workspace/docs${namespace ? `?namespace=${encodeURIComponent(namespace)}` : ''}`);
  }
  upsertWorkspaceDoc(namespace, docId, body) {
    return this.request('PUT', `/api/workspace/docs/${encodeURIComponent(namespace)}/${encodeURIComponent(docId)}`, body);
  }
  deleteWorkspaceDoc(namespace, docId) {
    return this._del(`/api/workspace/docs/${encodeURIComponent(namespace)}/${encodeURIComponent(docId)}`);
  }
  upsertLocation(body) {
    return this._post('/api/library/locations/register', {
      location_id: body.id || body.location_id, name: body.name, uri: body.uri, role: body.role || 'source_only', scan: Boolean(body.scan),
    });
  }
  probeLocations(/** @type {any} */ body = {}) { return this._post('/api/library/locations/probe', { location_id: body?.id || body?.location_id }); }
  deleteLocation(id) { return this._del(`/api/library/locations/${encodeURIComponent(id)}`); }
  ioIndex(/** @type {{ location_id?: string, q?: string, limit?: number }} */ params = {}) {
    const qs = new URLSearchParams();
    if (params.location_id) qs.set('location_id', params.location_id);
    if (params.q) qs.set('q', params.q);
    if (params.limit) qs.set('limit', String(params.limit));
    const q = qs.toString();
    return this._get(`/api/io/index${q ? `?${q}` : ''}`);
  }
  scanLocation(body) { return this._post('/api/library/locations/scan', { location_id: body.id || body.location_id }); }
  rebindLocations(body) { return this._post('/api/library/locations/rebind', body); }
  listWatchers() { return this._get('/api/io/watchers'); }
  upsertWatcher(body) {
    if (body.enabled !== undefined && !body.sources && body.id) {
      return this._post(`/api/io/watchers/${encodeURIComponent(body.id)}/${body.enabled ? 'enable' : 'disable'}`, {});
    }
    return this._post('/api/io/watchers', body);
  }
  runWatcher(id) { return this._post(`/api/io/watchers/${encodeURIComponent(id)}/run-once`, {}); }
  deleteWatcher(id) { return this._del(`/api/io/watchers/${encodeURIComponent(id)}`); }
  getReposSync() { return this._get('/api/io/repo/status'); }
  syncRepos(/** @type {any} */ body = {}) {
    return this._post('/api/io/repo/sync', {
      remote_name: body.remote_name || body.remote, direction: body.direction || 'sync', all: !body.remote_name && !body.remote,
    });
  }
  getCache() { return this._get('/api/io/cache/status'); }
  mutateCache(body) { return this._post('/api/io/cache/prune', { target_bytes: body.target_bytes }); }
  cullDecide(body) { return this._post('/api/io/cull/decide', body); }

  // Catalog
  catalogSearch(body) { return this._post('/api/catalog/search', body); }
  catalogRateFlagLabel(body) { return this._post('/api/catalog/rate-flag-label', body); }
  catalogTags() { return this._get('/api/catalog/tag-tree'); }
  catalogAddTag(body) { return this._post('/api/catalog/tags', { action: 'add', ...body }); }
  catalogRemoveTag(body) { return this._post('/api/catalog/tags', { action: 'remove', ...body }); }
  catalogRenameTag(body) { return this._post('/api/catalog/tags', { action: 'rename', from_tag: body.source || body.from_tag, to_tag: body.target || body.to_tag }); }
  catalogReparentTag(body) { return this._post('/api/catalog/tags', { action: 'reparent', from_tag: body.source || body.from_tag, new_parent: body.new_parent }); }
  catalogMergeTag(body) { return this._post('/api/catalog/tags', { action: 'merge', from_tag: body.source || body.from_tag, to_tag: body.target || body.to_tag }); }
  catalogDeleteTag(body) { return this._post('/api/catalog/tags', { action: 'delete', tag: body.tag || body.from_tag, recursive: Boolean(body.recursive) }); }
  listCollections() { return this._get('/api/catalog/collections'); }
  upsertCollection(body) { return this._post('/api/catalog/collections', { action: 'upsert', ...body }); }
  mutateCollectionItems(body) { return this._post('/api/catalog/collections', body); }
  deleteCollection(id) { return this._post('/api/catalog/collections', { action: 'delete', id }); }
  listLinks() { return this._get('/api/library/link-suggestions'); }
  resolveLink(suggestionId, confirm) {
    return this._post(`/api/library/link-suggestions/${encodeURIComponent(suggestionId)}/${confirm ? 'confirm' : 'reject'}`, {});
  }
  listConflicts() { return this._get('/api/catalog/conflicts'); }
  resolveConflict(body) { return this._post('/api/catalog/conflicts/resolve', body); }
  publishCatalog(body) { return this._post('/api/catalog/publish', body); }

  // Media, Edit, People & Settings
  /** @param {'thumb' | 'preview' | 'full'} tier @param {string} assetId @param {number} [epoch] */
  mediaUrl(tier, assetId, epoch) {
    const q = epoch !== undefined ? `?epoch=${epoch}` : '';
    const p = `/api/media/${tier}/${encodeURIComponent(assetId)}${q}`;
    if (!this.isTauri) return `${this.baseUrl}${p}`;
    return window.location.protocol === 'http:' || window.location.protocol === 'https:'
      ? `${window.location.protocol}//mud.localhost${p}`
      : `mud://localhost${p}`;
  }
  assetDetail(assetId) { return this._get(`/api/media/detail/${encodeURIComponent(assetId)}`); }
  listEditBatches() { return this._get('/api/edit/batches'); }
  editApply(body) { return this._post('/api/edit/apply', body); }
  editMatchLook(body) { return this._post('/api/edit/match-look', body); }
  editAutoLevel(body) { return this._post('/api/edit/auto-level', body); }
  editCrop(body) { return this._post('/api/edit/crop', body); }
  editUndoBatch(body) { return this._post('/api/edit/undo-batch', body); }
  editPreviewJson(body) { return this._post('/api/edit/preview', { proxy_only: false, ...body, format: 'json' }); }
  peopleClusters() { return this._get('/api/people'); }
  peopleNameCluster(body) { return this._post('/api/people/clusters/name', body); }
  peopleMerge(body) { return this._post('/api/people/merge', body); }
  peopleSplit(body) { return this._post('/api/people/split', body); }
  peopleRename(/** @type {{ person_id: string, display_name: string, path?: string }} */ body) { return this._post('/api/people/rename', body); }
  peopleDismiss(body) { return this._post('/api/people/clusters/dismiss', body); }
  peopleRegion(body) { return this._post('/api/people/regions', body); }
  peopleConfirm(body) { return this._post('/api/people/confirm', body); }
  peopleReject(body) { return this._post('/api/people/reject', body); }
  settingsGet() { return this._get('/api/settings'); }
  settingsSave(body) { return this.request('PUT', '/api/settings', body); }
}
