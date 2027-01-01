// @ts-check
import { beginWorking, closeModal, el, formatBytes, openModal, plural, toast } from '../dom.js';
import { icon } from '../icons.js';
import { SegmentedBar, StatusBadge } from '../components/index.js';
import { renderCompareView, renderContactSheetGrid, renderLoupeDetailView } from '../loupe.js';

/** @param {any} r @returns {string} */
function formatReachability(r) {
  if (!r) return 'unknown';
  if (typeof r === 'string') return r;
  if (typeof r.status === 'string') return r.status.replace('_', ' ');
  if (r.Online) return 'online';
  if (r.Offline) return 'offline';
  if (r.Degraded) return 'degraded';
  if (r.AuthNeeded) return 'auth needed';
  return 'unknown';
}

const DUMMY_ROUTE_URIS = new Set([
  'file:///photos/card',
  'file:///photos/raw',
  'smb://nas.local/photos',
  's3://mudroom-archive/2026',
]);

/**
 * Render the 5-subtab I/O Workspace (Locations, Watchers, Ingest, Cull, Repos & Sync).
 * @param {{
 *   store: import('../state.js').AppStore,
 *   bridge: import('../bridge.js').TransportBridge,
 *   refreshIo: () => Promise<void>,
 *   refreshCatalog: () => Promise<void>,
 *   rerender: () => void,
 *   onOpenEdit: (assetId: string) => void,
 * }} ctx
 * @returns {HTMLElement}
 */
export function renderIoView(ctx) {
  const { store, bridge, refreshIo, refreshCatalog, rerender, onOpenEdit } = ctx;

  const subtabs = [
    ['locations', 'Locations'],
    ['watchers', 'Watchers'],
    ['ingest', 'Ingest (M\u2192N)'],
    ['cull', `Cull${store.queuedCullIds.length ? ` (${store.queuedCullIds.length})` : ''}`],
    ['repos', 'Repos & Sync'],
  ];

  const bar = el(
    'div',
    { class: 'subtab-bar' },
    SegmentedBar({
      role: 'tablist',
      ariaLabel: 'I/O subtabs',
      value: store.ioSubtab,
      items: subtabs.map(([id, label]) => ({ id, label, testId: `io-subtab-${id}` })),
      onSelect: (id) => {
        store.ioSubtab = /** @type {any} */ (id);
        rerender();
      },
    })
  );

  let body;
  if (store.ioSubtab === 'locations') {
    body = renderLocationsSubtab({ store, bridge, refreshIo, refreshCatalog, rerender });
  } else if (store.ioSubtab === 'watchers') {
    body = renderWatchersSubtab({ store, bridge, refreshIo, refreshCatalog, rerender });
  } else if (store.ioSubtab === 'ingest') {
    body = renderIngestSubtab({ store, bridge, rerender });
  } else if (store.ioSubtab === 'cull') {
    body = renderCullSubtab({ store, bridge, refreshCatalog, rerender, onOpenEdit });
  } else {
    body = renderReposSubtab({ store, bridge, refreshIo, refreshCatalog, rerender });
  }

  return el('div', { class: 'editorial-scroll', 'data-testid': 'view-io' },
    el('div', { class: 'editorial-page col' }, bar, body)
  );
}

let locNameDraft = '';
let locUriDraft = '';
let locRoleDraft = 'source_only';

/** @param {any} ctx */
function renderLocationsSubtab(ctx) {
  const { store, bridge, refreshIo, refreshCatalog, rerender } = ctx;
  const locName = /** @type {HTMLInputElement} */ (
    el('input', {
      type: 'text',
      value: locNameDraft,
      placeholder: 'SD Card A',
      'data-testid': 'loc-name-input',
      onInput: () => {
        locNameDraft = locName.value;
      },
    })
  );
  const inferKindLabel = (/** @type {string} */ raw) => {
    const u = raw.trim().toLowerCase();
    if (u.startsWith('file://')) return 'local_disk';
    if (u.startsWith('s3://') || u.startsWith('gs://') || u.startsWith('az://')) return 'cloud_bucket';
    if (u.startsWith('smb://') || u.startsWith('sftp://')) return 'nas_share';
    if (u.startsWith('http://') || u.startsWith('https://')) return 'http_endpoint';
    return 'Inferred from URI scheme';
  };
  const inferredKindEl = el('div', { class: 'muted mono', style: { paddingTop: '8px' } }, inferKindLabel(locUriDraft));
  const locUri = /** @type {HTMLInputElement} */ (
    el('input', {
      type: 'text',
      value: locUriDraft,
      placeholder: 'file:///Volumes/EOS_DIGITAL',
      'data-testid': 'loc-uri-input',
      onInput: () => {
        locUriDraft = locUri.value;
        inferredKindEl.textContent = inferKindLabel(locUri.value);
      },
    })
  );
  const locRole = /** @type {HTMLSelectElement} */ (
    el(
      'select',
      {
        'data-testid': 'loc-role-select',
        onChange: () => {
          locRoleDraft = locRole.value;
        },
      },
      ...[
        ['source_only', 'Source Only (Card / Ingest)'],
        ['working_store', 'Working Library'],
        ['archive', 'Primary Archive'],
        ['mirror', 'Backup Mirror'],
      ].map(([val, lbl]) => el('option', { value: val, selected: val === locRoleDraft }, lbl))
    )
  );

  const fromPrefix = /** @type {HTMLInputElement} */ (el('input', { type: 'text', placeholder: 'file:///old/mount', 'data-testid': 'rebind-from' }));
  const toPrefix = /** @type {HTMLInputElement} */ (el('input', { type: 'text', placeholder: 'file:///new/mount', 'data-testid': 'rebind-to' }));

  const indexLocFilter = /** @type {HTMLSelectElement} */ (
    el(
      'select',
      { 'data-testid': 'index-loc-filter' },
      el('option', { value: '' }, 'All Locations'),
      ...(store.locations || []).map((/** @type {any} */ l) => el('option', { value: l.id }, l.name || l.id))
    )
  );
  const indexPrefix = /** @type {HTMLInputElement} */ (el('input', { type: 'text', placeholder: 'Prefix filter (e.g. DCIM/)', 'data-testid': 'index-prefix-input' }));
  const indexPresence = /** @type {HTMLSelectElement} */ (
    el(
      'select',
      { 'data-testid': 'index-presence-select' },
      el('option', { value: '' }, 'All Presence'),
      el('option', { value: 'present' }, 'Present'),
      el('option', { value: 'missing' }, 'Missing'),
      el('option', { value: 'tombstoned' }, 'Tombstoned')
    )
  );

  const defsById = new Map((store.locationDefs || []).map((/** @type {any} */ d) => [d.location_id, d]));
  const locById = new Map((store.locations || []).map((/** @type {any} */ l) => [l.id, l]));

  /** @param {any} loc @param {any} [def] */
  const openLocationPolicyModal = (loc, def) => {
    const id = def?.location_id || loc?.id;
    const aliasIn = /** @type {HTMLInputElement} */ (
      el('input', { type: 'text', value: loc?.redacted_uri || def?.canonical_uri || '', placeholder: 'file:///Volumes/MountedDrive', 'data-testid': 'loc-alias-uri-input' })
    );
    const trustSel = /** @type {HTMLSelectElement} */ (
      el(
        'select',
        { 'data-testid': 'loc-def-trust-select' },
        ...([
          ['trusted', 'Trusted'],
          ['semi_trusted', 'Semi-trusted'],
          ['untrusted', 'Untrusted'],
          ['dead', 'Dead'],
        ].map(([v, lbl]) => el('option', { value: v, selected: (def?.trust || 'trusted') === v }, lbl)))
      )
    );
    const curWantedMode = def?.wanted?.mode || 'full';
    const wantedSel = /** @type {HTMLSelectElement} */ (
      el(
        'select',
        { 'data-testid': 'loc-def-wanted-select' },
        ...([
          ['full', 'Full (auto-sync originals)'],
          ['partial', 'Partial (matching query)'],
          ['manual', 'Manual (on-demand)'],
        ].map(([v, lbl]) => el('option', { value: v, selected: curWantedMode === v }, lbl)))
      )
    );
    const retiredChk = /** @type {HTMLInputElement} */ (
      el('input', { type: 'checkbox', checked: Boolean(def?.retired), 'data-testid': 'loc-def-retired-chk' })
    );
    openModal({
      title: `Location Policy · ${def?.label || loc?.name || id}`,
      testId: 'loc-policy-modal',
      body: el(
        'div',
        { class: 'col' },
        el('div', { class: 'muted mono', style: { fontSize: '11px' } }, id),
        el('label', { class: 'field' }, 'Local Mount Alias (0 CRDT events)', aliasIn),
        el('div', { class: 'grid-2' },
          el('label', { class: 'field' }, 'Synced Trust Tier', trustSel),
          el('label', { class: 'field' }, 'Synced Wanted Mode', wantedSel)
        ),
        el('label', { class: 'check' }, retiredChk, 'Retired (excluded from new transfers)'),
        el(
          'div',
          { class: 'row' },
          el('button', {
            type: 'button',
            class: 'btn btn-sm',
            'data-testid': 'loc-alias-save-btn',
            onClick: async () => {
              try {
                await bridge.setLocationAlias({ location_id: id, uri: aliasIn.value.trim() });
                await Promise.all([refreshIo(), refreshCatalog()]);
                closeModal();
                rerender();
                toast('Local mount alias saved', 'ok');
              } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
            },
          }, 'Bind Alias'),
          el('button', {
            type: 'button',
            class: 'btn btn-sm btn-primary',
            'data-testid': 'loc-def-save-btn',
            onClick: async () => {
              try {
                const nextWanted = wantedSel.value === 'partial' && def?.wanted?.mode === 'partial'
                  ? def.wanted
                  : (wantedSel.value === 'partial' ? { mode: 'partial', query: '*' } : { mode: wantedSel.value });
                const nextDef = {
                  location_id: id,
                  label: def?.label || loc?.name || id,
                  kind: def?.kind || loc?.kind || 'local_disk',
                  volume_identity: def?.volume_identity || loc?.volume_identity || undefined,
                  canonical_uri: def?.canonical_uri || loc?.redacted_uri || undefined,
                  owner_actor: def?.owner_actor ?? undefined,
                  role: def?.role || loc?.role || 'working_store',
                  trust: trustSel.value,
                  wanted: nextWanted,
                  min_copies: def?.min_copies ?? 1,
                  retired: retiredChk.checked,
                };
                await bridge.upsertLocationDef({ def: nextDef });
                await Promise.all([refreshIo(), refreshCatalog()]);
                closeModal();
                rerender();
                toast('Synced LocationDef updated', 'ok');
              } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
            },
          }, 'Save Synced Policy')
        )
      ),
    });
  };

  const remoteOnlyDefs = (store.locationDefs || []).filter((/** @type {any} */ d) => !locById.has(d.location_id));
  const locRows = [
    ...(store.locations || []).map((/** @type {any} */ loc) => {
      const reach = formatReachability(loc.reachability);
      const def = defsById.get(loc.id);
      const trustLabel = def ? (def.retired ? `${def.trust} · retired` : def.trust) : null;
      return el(
        'tr',
        { 'data-testid': `location-row-${loc.id}` },
        el('td', { 'data-label': 'Name' }, el('strong', { style: { fontWeight: '600' } }, loc.name || loc.id), el('div', { class: 'muted mono', style: { fontSize: '11px' } }, loc.id)),
        el('td', { 'data-label': 'URI', class: 'mono truncate', style: { maxWidth: '280px', color: 'var(--muted)' } }, loc.redacted_uri || ''),
        el('td', { 'data-label': 'Kind / Role' }, `${loc.kind} / ${loc.role}`, trustLabel ? el('div', { class: 'muted mono', style: { fontSize: '11px' } }, trustLabel) : null),
        el(
          'td',
          { 'data-label': 'Status' },
          StatusBadge({ text: reach, tone: reach === 'online' ? 'ok' : 'warn' }),
          el('div', { class: 'muted num', style: { fontSize: '11px' } }, `${loc.indexed_file_count ?? 0} files (${formatBytes(loc.indexed_total_bytes)})`)
        ),
        el(
          'td',
          { 'data-label': 'Actions', class: 'rt-act' },
          el(
            'div',
            { class: 'row', style: { gap: '4px', flexWrap: 'nowrap' } },
            el(
              'button',
              {
                type: 'button',
                class: 'btn btn-xs',
                'data-testid': `scan-loc-${loc.id}`,
                onClick: async (/** @type {MouseEvent} */ ev) => {
                  const w = beginWorking(`Scanning ${loc.name}...`, /** @type {HTMLElement} */ (ev.currentTarget));
                  try {
                    await bridge.scanLocation({ id: loc.id });
                    await refreshIo();
                    rerender();
                    w.done(`Scanned ${loc.name}`, 'ok');
                  } catch (err) {
                    w.fail(err);
                  }
                },
              },
              'Scan'
            ),
            el(
              'button',
              {
                type: 'button',
                class: 'btn btn-xs btn-ghost',
                'data-testid': `policy-loc-${loc.id}`,
                onClick: () => openLocationPolicyModal(loc, def),
              },
              'Policy'
            ),
            el(
              'button',
              {
                type: 'button',
                class: 'btn btn-xs btn-danger',
                'data-testid': `del-loc-${loc.id}`,
                onClick: async () => {
                  try {
                    await bridge.deleteLocation(loc.id);
                    await refreshIo();
                    rerender();
                    toast(`Removed ${loc.name}`, 'ok');
                  } catch (err) {
                    toast(/** @type {Error} */ (err).message, 'err');
                  }
                },
              },
              'Delete'
            )
          )
        )
      );
    }),
    ...remoteOnlyDefs.map((/** @type {any} */ def) =>
      el(
        'tr',
        { 'data-testid': `location-def-row-${def.location_id}` },
        el('td', { 'data-label': 'Name' }, el('strong', null, def.label || def.location_id), el('div', { class: 'muted mono' }, def.location_id)),
        el('td', { 'data-label': 'URI', class: 'mono truncate' }, def.canonical_uri || 'Unbound on this device'),
        el('td', { 'data-label': 'Kind / Role' }, `${def.kind} / ${def.role}`, el('div', { class: 'muted mono', style: { fontSize: '11px' } }, def.retired ? `${def.trust} · retired` : def.trust)),
        el('td', { 'data-label': 'Status' }, StatusBadge({ text: 'Synced Remote', tone: 'muted' })),
        el(
          'td',
          { 'data-label': 'Actions', class: 'rt-act' },
          el('div', { class: 'row' },
            el('button', {
              type: 'button',
              class: 'btn btn-sm',
              'data-testid': `policy-loc-${def.location_id}`,
              onClick: () => openLocationPolicyModal(null, def),
            }, 'Alias / Policy')
          )
        )
      )
    ),
  ];

  const indexRows = (store.indexEntries || []).slice(0, 80).map((/** @type {any} */ entry) =>
    el(
      'tr',
      null,
      el('td', { 'data-label': 'Location', class: 'mono' }, entry.location_id || entry.locations?.[0]?.endpoint_uri || '-'),
      el('td', { 'data-label': 'RelPath', class: 'mono' }, entry.rel_path || entry.primary_filename || entry.short_id || '-'),
      el('td', { 'data-label': 'Size' }, formatBytes(entry.byte_len)),
      el('td', { 'data-label': 'Presence' }, String(entry.presence || (entry.locations?.[0]?.present === false ? 'missing' : 'present'))),
      el('td', { 'data-label': 'Asset', class: 'mono' }, entry.asset_id ? String(entry.asset_id).slice(0, 12) : '-')
    )
  );

  return el(
    'div',
    { class: 'col', style: { gap: '20px' } },
    el(
      'div',
      { class: 'io-action-grid' },
      el(
        'div',
        { class: 'tonal-panel col' },
        el('h3', { class: 'panel-title' }, 'Register Location'),
        el('div', { class: 'grid-2' }, el('label', { class: 'field' }, 'Name', locName), el('div', { class: 'field' }, 'Kind', inferredKindEl)),
        el('div', { class: 'grid-2' }, el('label', { class: 'field' }, 'URI', locUri), el('label', { class: 'field' }, 'Role', locRole)),
        el(
          'div',
          { class: 'act-pair' },
          el(
            'button',
            {
              type: 'button',
              class: 'btn btn-primary btn-sm',
              'data-testid': 'loc-add-btn',
              onClick: async () => {
                try {
                  await bridge.upsertLocation({
                    name: locName.value.trim(),
                    uri: locUri.value.trim(),
                    role: locRole.value,
                    scan: false,
                  });
                  locNameDraft = '';
                  locUriDraft = '';
                  locName.value = '';
                  locUri.value = '';
                  inferredKindEl.textContent = 'Inferred from URI scheme';
                  await refreshIo();
                  rerender();
                  toast('Location saved', 'ok');
                } catch (err) {
                  toast(/** @type {Error} */ (err).message, 'err');
                }
              },
            },
            'Save Location'
          ),
          el(
            'button',
            {
              type: 'button',
              class: 'btn btn-sm',
              'data-testid': 'loc-probe-all-btn',
              onClick: async (/** @type {MouseEvent} */ ev) => {
                const locsToProbe = store.locations || [];
                if (!locsToProbe.length) {
                  toast('No locations registered to probe', 'info');
                  return;
                }
                const work = beginWorking(`Probing ${plural(locsToProbe.length, 'location')}...`, /** @type {HTMLElement} */ (ev.currentTarget));
                try {
                  await Promise.all(locsToProbe.map((/** @type {any} */ l) => bridge.probeLocations({ id: l.id })));
                  await refreshIo();
                  rerender();
                  work.done(`Probed ${plural(locsToProbe.length, 'location')}`, 'ok');
                } catch (err) {
                  work.fail(err);
                }
              },
            },
            'Probe All'
          )
        )
      ),
      el(
        'div',
        { class: 'tonal-panel col' },
        el('h3', { class: 'panel-title' }, 'Prefix Rebind'),
        el('label', { class: 'field' }, 'From Prefix', fromPrefix),
        el('label', { class: 'field' }, 'To Prefix', toPrefix),
        el('div', { class: 'act-pair', style: { marginTop: 'auto' } },
          el(
            'button',
            {
              type: 'button',
              class: 'btn btn-sm',
              'data-testid': 'loc-rebind-btn',
              onClick: async () => {
                try {
                  const rep = await bridge.rebindLocations({
                    from_prefix: fromPrefix.value.trim(),
                    to_prefix: toPrefix.value.trim(),
                  });
                  await refreshIo();
                  toast(`Rebound ${rep.locations_updated ?? 0} locations`, 'ok');
                } catch (err) {
                  toast(/** @type {Error} */ (err).message, 'err');
                }
              },
            },
            'Rebind Prefix'
          )
        )
      )
    ),
    el(
      'section',
      { class: 'io-section' },
      el('h3', { class: 'panel-title num' }, `Registered Locations (${locRows.length})`),
      el(
        'div',
        { class: 'table-wrap' },
        el(
          'table',
          { class: 'data-table rt' },
          el('thead', null, el('tr', null, el('th', null, 'Name'), el('th', null, 'URI'), el('th', null, 'Kind / Role'), el('th', null, 'Status'), el('th', null, 'Actions'))),
          el('tbody', null, ...(locRows.length ? locRows : [el('tr', null, el('td', { colspan: '5', class: 'muted' }, 'No locations registered yet.'))]))
        )
      )
    ),
    el(
      'section',
      { class: 'io-section' },
      el('h3', { class: 'panel-title num' }, `Offline Location Index (${store.indexTotal || indexRows.length})`),
      el(
        'div',
        { class: 'index-toolbar' },
        indexLocFilter,
        indexPrefix,
        indexPresence,
        el(
          'button',
          {
            type: 'button',
            class: 'btn btn-sm',
            'data-testid': 'index-query-btn',
            onClick: async () => {
              try {
                const res = await bridge.ioIndex({
                  location_id: indexLocFilter.value || undefined,
                  q: indexPrefix.value.trim() || undefined,
                  limit: 100,
                });
                let files = res.files || res.entries || [];
                if (indexPresence.value) {
                  files = files.filter((/** @type {any} */ f) => String(f.presence || '').toLowerCase() === indexPresence.value);
                }
                store.indexEntries = files;
                store.indexTotal = files.length;
                rerender();
              } catch (err) {
                toast(/** @type {Error} */ (err).message, 'err');
              }
            },
          },
          'Browse Index'
        )
      ),
      el(
        'div',
        { class: 'table-wrap' },
        el(
          'table',
          { class: 'data-table rt' },
          el('thead', null, el('tr', null, el('th', null, 'Location'), el('th', null, 'RelPath'), el('th', null, 'Size'), el('th', null, 'Presence'), el('th', null, 'Asset'))),
          el('tbody', null, ...(indexRows.length ? indexRows : [el('tr', null, el('td', { colspan: '5', class: 'muted' }, 'No indexed files yet. Scan a location above.'))]))
        )
      )
    )
  );
}

/** @param {any} ctx */
function renderWatchersSubtab(ctx) {
  const { store, bridge, refreshIo, refreshCatalog, rerender } = ctx;
  const wName = /** @type {HTMLInputElement} */ (el('input', { type: 'text', placeholder: 'Card Auto-Ingest', 'data-testid': 'watcher-name-input' }));
  const locs = store.locations || [];
  const defaultSrcId = (locs.find((/** @type {any} */ l) => l.role === 'source_only') || locs[0])?.id || '';
  const defaultDstId = (locs.find((/** @type {any} */ l) => l.id !== defaultSrcId) || locs[0])?.id || '';
  const wSrcLoc = /** @type {HTMLSelectElement} */ (
    el(
      'select',
      { 'data-testid': 'watcher-src-select' },
      ...locs.map((/** @type {any} */ l) => el('option', { value: l.id, selected: l.id === defaultSrcId }, `${l.name} (${l.id})`))
    )
  );
  const wDstLoc = /** @type {HTMLSelectElement} */ (
    el(
      'select',
      { 'data-testid': 'watcher-dst-select' },
      ...locs.map((/** @type {any} */ l) => el('option', { value: l.id, selected: l.id === defaultDstId }, `${l.name} (${l.id})`))
    )
  );
  const wTrigger = /** @type {HTMLSelectElement} */ (
    el('select', { 'data-testid': 'watcher-trigger-select' }, el('option', { value: 'continuous' }, 'Continuous'), el('option', { value: 'on_mount' }, 'OnMount'))
  );
  const wFilter = /** @type {HTMLSelectElement} */ (
    el('select', { 'data-testid': 'watcher-filter-select' }, el('option', { value: 'queue_human_filter' }, 'Queue for Human Cull'), el('option', { value: 'immediate' }, 'Immediate Ingest'))
  );

  const rows = (store.watchers || []).map((/** @type {any} */ w) =>
    el(
      'tr',
      { 'data-testid': `watcher-row-${w.id}` },
      el('td', { 'data-label': 'Name' }, el('strong', null, w.name), el('div', { class: 'muted mono' }, w.id)),
      el('td', { 'data-label': 'Mode' }, `${w.trigger_mode} / ${w.filter_mode}`),
      el('td', { 'data-label': 'State' }, StatusBadge({ text: w.enabled ? 'Enabled' : 'Paused', tone: w.enabled ? 'ok' : 'muted' })),
      el(
        'td',
        { 'data-label': 'Actions', class: 'rt-act' },
        el(
          'div',
          { class: 'row', style: { gap: '4px', flexWrap: 'nowrap' } },
          el(
            'button',
            {
              type: 'button',
              class: 'btn btn-xs',
              'data-testid': `watcher-run-${w.id}`,
              onClick: async (/** @type {MouseEvent} */ ev) => {
                const work = beginWorking(`Running watcher "${w.name}"...`, /** @type {HTMLElement} */ (ev.currentTarget));
                try {
                  const res = await bridge.runWatcher(w.id);
                  await refreshIo();
                  await refreshCatalog();
                  const queued = (res.queued_for_filter || res.queued_candidates || []).map((/** @type {any} */ c) => c.asset_id || c.key || c).filter(Boolean);
                  if (queued.length) {
                    store.queuedCullIds = queued;
                  } else {
                    store.queuedCullIds = (store.assets || []).map((/** @type {any} */ a) => a.asset_id);
                  }
                  store.ioSubtab = 'cull';
                  rerender();
                  work.done(`Watcher "${w.name}" executed`, 'ok');
                } catch (err) {
                  work.fail(err);
                }
              },
          },
          icon('play', 12),
          el('span', null, 'Run Now')
        ),
        el(
          'button',
          {
            type: 'button',
            class: 'btn btn-xs btn-ghost',
            onClick: async () => {
              try {
                await bridge.upsertWatcher({ id: w.id, enabled: !w.enabled });
                await refreshIo();
              } catch (err) {
                toast(/** @type {Error} */ (err).message, 'err');
              }
            },
          },
          w.enabled ? 'Pause' : 'Enable'
        ),
        el(
          'button',
          {
            type: 'button',
            class: 'btn btn-xs btn-danger',
            onClick: async () => {
              try {
                await bridge.deleteWatcher(w.id);
                await refreshIo();
              } catch (err) {
                toast(/** @type {Error} */ (err).message, 'err');
              }
            },
          },
            'Delete'
          )
        )
      )
    )
  );

  return el(
    'div',
    { class: 'col' },
    el(
      'div',
      { class: 'tonal-panel col' },
      el('h3', { class: 'panel-title' }, 'Create Watcher Rule'),
      el('div', { class: 'grid-3' }, el('label', { class: 'field' }, 'Name', wName), el('label', { class: 'field' }, 'Trigger Mode', wTrigger), el('label', { class: 'field' }, 'Filter Mode', wFilter)),
      el('div', { class: 'grid-2' }, el('label', { class: 'field' }, 'Source Location', wSrcLoc), el('label', { class: 'field' }, 'Destination Location', wDstLoc)),
      el(
        'div',
        { class: 'act-pair' },
        el(
          'button',
          {
            type: 'button',
            class: 'btn btn-primary',
            'data-testid': 'watcher-add-btn',
            onClick: async () => {
              try {
                await bridge.upsertWatcher({
                  name: wName.value.trim(),
                  enabled: true,
                  sources: [{ location_id: wSrcLoc.value }],
                  dest_location_ids: [wDstLoc.value],
                  trigger_mode: wTrigger.value,
                  filter_mode: wFilter.value,
                  mode: 'copy',
                  emit_initial: true,
                });
                wName.value = '';
                await refreshIo();
                rerender();
                toast('Watcher saved', 'ok');
              } catch (err) {
                toast(/** @type {Error} */ (err).message, 'err');
              }
            },
          },
          'Save Watcher'
        )
      )
    ),
    el(
      'section',
      { class: 'io-section' },
      el('h3', { class: 'panel-title num' }, `Persisted Watchers (${(store.watchers || []).length})`),
      el(
        'div',
        { class: 'table-wrap' },
        el(
          'table',
          { class: 'data-table rt' },
          el('thead', null, el('tr', null, el('th', null, 'Name'), el('th', null, 'Mode'), el('th', null, 'State'), el('th', null, 'Actions'))),
          el('tbody', null, ...(rows.length ? rows : [el('tr', null, el('td', { colspan: '4', class: 'muted' }, 'No watchers configured.'))]))
        )
      )
    )
  );
}

function renderIngestLiveCards(/** @type {any} */ store) {
  const plan = store.latestPlan;
  const snap = store.latestTransfer;
  const pct = snap && snap.total_bytes > 0 ? Math.min(100, Math.round((snap.bytes_read / snap.total_bytes) * 100)) : 0;
  return [
    plan
      ? el(
          'div',
          { class: 'tonal-panel col', 'data-testid': 'ingest-plan-card' },
          el(
            'div',
            { class: 'panel-title num' },
            `Plan Preview (${(plan.items || plan.rows || []).length} planned, ${(plan.skipped || []).length} skipped)`
          ),
          el('div', { class: 'muted' }, plan.is_sample ? 'Sample preview' : 'Full scan plan')
        )
      : null,
    snap
      ? el(
          'div',
          { class: 'tonal-panel col', 'data-testid': 'ingest-telemetry-card' },
          el('div', { class: 'row-between' }, el('strong', null, `Transfer #${snap.job_id} (${snap.state})`), el('span', { class: 'muted num' }, `${snap.files_succeeded}/${snap.files_total} files \u00b7 ${pct}%`)),
          el('div', { class: 'progress-track' }, el('div', { class: 'progress-fill', style: { width: `${pct}%` } })),
          el('div', { class: 'muted' }, snap.status_message || '')
        )
      : null,
  ].filter(Boolean);
}

/** @param {any} store @returns {boolean} */
export function patchIngestLive(store) {
  const slot = document.querySelector('[data-testid="ingest-live-slot"]');
  if (!slot) return false;
  slot.replaceChildren(.../** @type {Node[]} */ (renderIngestLiveCards(store)));
  return true;
}

/** @param {any} ctx */
function renderIngestSubtab(ctx) {
  const { store, bridge, rerender } = ctx;
  const rt = store.defaultRoute || {};
  const realLocations = store.locations || [];
  const cfgSrc = rt.source_input && !DUMMY_ROUTE_URIS.has(rt.source_input) ? rt.source_input : '';
  const cfgDsts = (rt.dest_inputs || []).filter((/** @type {string} */ u) => u && !DUMMY_ROUTE_URIS.has(u));
  const locSrcs = realLocations
    .filter((/** @type {any} */ l) => l.role === 'source_only' && l.redacted_uri)
    .map((/** @type {any} */ l) => l.redacted_uri);
  const locDsts = realLocations
    .filter((/** @type {any} */ l) => l.role !== 'source_only' && l.redacted_uri)
    .map((/** @type {any} */ l) => l.redacted_uri);
  const initialSrc = (cfgSrc ? [cfgSrc] : locSrcs).join('\n');
  const initialDst = (cfgDsts.length ? cfgDsts : locDsts).join('\n');
  if (typeof store.ingestSourcesText !== 'string') store.ingestSourcesText = initialSrc;
  if (typeof store.ingestDestsText !== 'string') store.ingestDestsText = initialDst;
  if (typeof store.ingestTemplateText !== 'string') store.ingestTemplateText = rt.template_input || '';

  const sourcesInput = /** @type {HTMLTextAreaElement} */ (
    el('textarea', {
      value: store.ingestSourcesText,
      placeholder: 'Enter source URI(s), one per line (or register a Location first)',
      'data-testid': 'ingest-sources-input',
      onInput: () => {
        store.ingestSourcesText = sourcesInput.value;
      },
    })
  );
  const destsInput = /** @type {HTMLTextAreaElement} */ (
    el('textarea', {
      value: store.ingestDestsText,
      placeholder: 'Enter destination URI(s), one per line',
      'data-testid': 'ingest-dests-input',
      onInput: () => {
        store.ingestDestsText = destsInput.value;
      },
    })
  );
  const templateInput = /** @type {HTMLInputElement} */ (
    el('input', {
      type: 'text',
      value: store.ingestTemplateText,
      placeholder: '{yyyy}/{mm}/{dd}/{camera}/{stem}.{ext_lower}',
      'data-testid': 'ingest-template-input',
      onInput: () => {
        store.ingestTemplateText = templateInput.value;
      },
    })
  );
  const modeSelect = /** @type {HTMLSelectElement} */ (
    el(
      'select',
      {
        'data-testid': 'ingest-mode-select',
        onChange: () => { store.ingestMode = /** @type {any} */ (modeSelect.value); },
      },
      el('option', { value: 'copy', selected: store.ingestMode === 'copy' }, 'Copy'),
      el('option', { value: 'move', selected: store.ingestMode === 'move' }, 'Move')
    )
  );
  const presetSelect = /** @type {HTMLSelectElement} */ (
    el(
      'select',
      {
        'data-testid': 'ingest-preset-select',
        onChange: () => { store.ingestPreset = /** @type {any} */ (presetSelect.value); },
      },
      el('option', { value: 'balanced', selected: store.ingestPreset === 'balanced' }, 'Balanced'),
      el('option', { value: 'quiet', selected: store.ingestPreset === 'quiet' }, 'Quiet'),
      el('option', { value: 'ludicrous', selected: store.ingestPreset === 'ludicrous' }, 'Ludicrous')
    )
  );

  const buildReq = () => {
    const sources = sourcesInput.value.split('\n').map((s) => s.trim()).filter(Boolean);
    const destinations = destsInput.value.split('\n').map((s) => s.trim()).filter(Boolean);
    return {
      source: sources[0] || '',
      sources,
      destinations,
      mode: modeSelect.value,
      transform: { template: templateInput.value.trim(), ignore: ['*.THM', '.DS_Store'], collision: 'skip_if_same_hash' },
      transport: { preset: presetSelect.value },
      cloud: rt.cloud || {},
      nas: rt.nas || {},
      resume: true,
      probe_headers: false,
    };
  };

  return el(
    'div',
    { class: 'col' },
    el(
      'div',
      { class: 'tonal-panel col' },
      el('h3', { class: 'panel-title' }, 'M \u2192 N Deduplicated Ingest'),
      el('div', { class: 'grid-2' }, el('label', { class: 'field' }, 'Sources (one URI per line)', sourcesInput), el('label', { class: 'field' }, 'Destinations (one URI per line)', destsInput)),
      el('div', { class: 'grid-3' }, el('label', { class: 'field' }, 'PathTransform Template', templateInput), el('label', { class: 'field' }, 'Mode', modeSelect), el('label', { class: 'field' }, 'Preset', presetSelect)),
      el(
        'div',
        { class: 'act-pair' },
        el(
          'button',
          {
            type: 'button',
            class: 'btn',
            'data-testid': 'ingest-plan-btn',
            onClick: async () => {
              try {
                await bridge.plan(buildReq());
                toast('Plan queued via SSE', 'ok');
              } catch (err) {
                toast(/** @type {Error} */ (err).message, 'err');
              }
            },
          },
          'Dry-Run Plan'
        ),
        el(
          'button',
          {
            type: 'button',
            class: 'btn btn-primary',
            'data-testid': 'ingest-start-btn',
            onClick: async () => {
              try {
                await bridge.startTransfer(buildReq());
                toast('M \u2192 N Transfer started', 'ok');
                rerender();
              } catch (err) {
                toast(/** @type {Error} */ (err).message, 'err');
              }
            },
          },
          'Start Transfer'
        )
      )
    ),
    el('div', { class: 'col', 'data-testid': 'ingest-live-slot' }, .../** @type {Node[]} */ (renderIngestLiveCards(store)))
  );
}

/** @param {any} ctx */
function renderCullSubtab(ctx) {
  const { store, bridge, refreshCatalog, rerender, onOpenEdit } = ctx;
  const assets = store.getCullAssets();
  const active = store.resolveActiveInList(assets);

  const commitCull = async (/** @type {Record<string, any>} */ patch) => {
    const valid = new Set(assets.map((/** @type {any} */ a) => a.asset_id));
    const ids = store.getSelectedAssetIds().filter((/** @type {string} */ id) => valid.has(id));
    if (!ids.length) return;
    const byId = new Map(assets.map((/** @type {any} */ a) => [a.asset_id, a]));
    const snap = store.applyOptimisticAssetPatch(ids, patch);
    if (store.cullAutoAdvance && active) {
      const idx = assets.findIndex((/** @type {any} */ a) => a.asset_id === active.asset_id);
      if (idx >= 0 && idx + 1 < assets.length) {
        store.setSingleSelection(assets[idx + 1].asset_id);
      }
    }
    rerender();
    try {
      await bridge.cullDecide({
        session_id: 'default',
        decisions: ids.map((id) => ({
          key: id,
          asset_id: id,
          ...patch,
          copy: (patch.flag !== undefined ? patch.flag : byId.get(id)?.flag) !== 'reject',
        })),
        persist_to_catalog: true,
      });
      await refreshCatalog();
      rerender();
    } catch (err) {
      store.restoreAssetsSnapshot(snap);
      rerender();
      toast(/** @type {Error} */ (err).message, 'err');
    }
  };

  const isMobileCull = store.breakpoint === 'mobile';
  const cullSurfaceSeg = SegmentedBar({
    full: isMobileCull,
    role: 'tablist',
    ariaLabel: 'Cull surface',
    value: store.cullSurface,
    items: [
      { id: 'grid', label: 'Grid', icon: 'grid', title: 'Grid (G)' },
      { id: 'loupe', label: 'Loupe', icon: 'eye', title: 'Loupe (Space)' },
      { id: 'compare', label: 'Compare', icon: 'compare', title: 'Compare (C)' },
    ],
    onSelect: (id) => { store.cullSurface = /** @type {any} */ (id); rerender(); },
  });
  const cullAutoAdvanceChk = el(
    'label',
    { class: 'check' },
    el('input', {
      type: 'checkbox',
      checked: store.cullAutoAdvance,
      onChange: (/** @type {Event} */ e) => {
        store.cullAutoAdvance = /** @type {HTMLInputElement} */ (e.target).checked;
      },
    }),
    'Auto-advance'
  );
  const cullFlagSeg = SegmentedBar({
    full: isMobileCull,
    role: 'group',
    ariaLabel: 'Cull flag',
    value: active?.flag === 'pick' ? 'pick' : active?.flag === 'reject' ? 'reject' : 'unflagged',
    items: [
      { id: 'pick', label: 'Pick', icon: 'check', title: 'Pick (P)', testId: 'cull-pick-btn' },
      { id: 'unflagged', label: 'Unflag', icon: 'flag', title: 'Unflag (U)', testId: 'cull-unflag-btn' },
      { id: 'reject', label: 'Reject', icon: 'ban', danger: true, title: 'Reject (X)', testId: 'cull-reject-btn' },
    ],
    onSelect: (flag) => commitCull({ flag }),
  });
  const cullStars = el(
    'div',
    {
      class: 'star-strip',
      role: 'group',
      'aria-label': 'Quick star rating',
      'data-testid': 'cull-star-strip',
      dataset: { rating: String(active?.rating || 0) },
    },
    ...[1, 2, 3, 4, 5].map((r) =>
      el('button', {
        type: 'button',
        class: `star-btn ${(active?.rating || 0) >= r ? 'is-filled' : ''}`,
        title: `Rate ${r} star${r > 1 ? 's' : ''} (${r})`,
        'aria-label': `Rate ${r} star${r > 1 ? 's' : ''}`,
        'aria-pressed': (active?.rating || 0) >= r ? 'true' : 'false',
        'data-testid': `cull-star-${r}`,
        onClick: () => commitCull({ rating: r }),
      }, icon('star', 15, { filled: (active?.rating || 0) >= r }))
    )
  );
  const cullEditBtn = active ? el('button', { type: 'button', class: 'btn btn-sm btn-primary', title: 'Open in Edit (E)', onClick: () => onOpenEdit(active.asset_id) }, icon('edit', 13), el('span', null, 'Edit')) : null;

  const controls = isMobileCull
    ? el(
        'div',
        { class: 'tonal-panel cull-ctl', style: { padding: '10px 12px' } },
        cullSurfaceSeg,
        cullFlagSeg,
        el('div', { class: 'cull-bot' }, cullStars, cullAutoAdvanceChk, cullEditBtn)
      )
    : el(
        'div',
        { class: 'tonal-panel row-between', style: { padding: '10px 14px' } },
        el('div', { class: 'row', style: { gap: '10px' } }, cullSurfaceSeg, cullAutoAdvanceChk),
        el('div', { class: 'row', style: { gap: '8px' } }, cullFlagSeg, cullStars, cullEditBtn)
      );

  let surface;
  if (store.cullSurface === 'loupe' && active) {
    surface = renderLoupeDetailView({
      asset: active,
      bridge,
      zoomMode: store.loupeZoom,
      pan: store.loupePan,
      onZoomChange: (z) => {
        store.loupeZoom = z;
        if (z === 'fit') store.loupePan = { x: 0, y: 0 };
        rerender();
      },
      onPanChange: (p) => {
        store.loupePan = p;
      },
      onClose: () => { store.cullSurface = 'grid'; rerender(); },
    });
  } else if (store.cullSurface === 'compare') {
    const sel = store.getSelectedAssetIds().map((id) => assets.find((/** @type {any} */ a) => a.asset_id === id)).filter(Boolean);
    surface = renderCompareView({
      leftAsset: sel[0] || assets[0] || null,
      rightAsset: sel[1] || assets[1] || null,
      bridge,
      onClose: () => { store.cullSurface = 'grid'; rerender(); },
    });
  } else {
    surface = renderContactSheetGrid({
      assets,
      store,
      bridge,
      hostMode: 'io_cull',
      onOpenLoupe: () => { store.cullSurface = 'loupe'; rerender(); },
      onSelectionChange: () => rerender(),
    });
  }

  return el('div', { class: 'col', 'data-testid': 'io-cull-surface' }, controls, surface);
}

/** @param {any} ctx */
function renderReposSubtab(ctx) {
  const { store, bridge, refreshIo, refreshCatalog, rerender } = ctx;
  const cache = store.cacheInfo?.cache || store.cacheInfo?.status;

  const runRepoOp = async (/** @type {string} */ label, /** @type {string} */ doneLabel, /** @type {string | undefined} */ remote, /** @type {'sync' | 'push' | 'pull'} */ direction, /** @type {HTMLElement | null} */ btn) => {
    const work = beginWorking(`${label}...`, btn);
    try {
      await bridge.syncRepos(remote ? { remote, direction } : { direction });
      await Promise.all([refreshIo(), refreshCatalog ? refreshCatalog() : Promise.resolve()]);
      rerender();
      work.done(remote ? `${doneLabel} ${remote}` : 'Synced all remotes', 'ok');
    } catch (err) {
      work.fail(err);
    }
  };

  const repoRows = (store.repos || []).map((/** @type {any} */ r) =>
    el(
      'tr',
      null,
      el('td', { 'data-label': 'Remote' }, el('strong', null, r.remote_name), el('div', { class: 'muted mono' }, r.redacted_uri)),
      el('td', { 'data-label': 'Role' }, r.role),
      el('td', { 'data-label': 'Ahead/Behind' }, `+${r.ahead_events ?? 0} / -${r.behind_events ?? 0}`),
      el('td', { 'data-label': 'Health' }, StatusBadge({ text: r.health || 'unknown', tone: r.health === 'synced' ? 'ok' : 'warn' })),
      el(
        'td',
        { 'data-label': 'Actions', class: 'rt-act' },
        el(
          'div',
          { class: 'row', style: { gap: '4px', flexWrap: 'nowrap' } },
          el('button', { type: 'button', class: 'btn btn-xs', onClick: (/** @type {MouseEvent} */ ev) => runRepoOp('Syncing remote', 'Synced', r.remote_name, 'sync', /** @type {HTMLElement} */ (ev.currentTarget)) }, 'Sync'),
          el('button', { type: 'button', class: 'btn btn-xs btn-ghost', onClick: (/** @type {MouseEvent} */ ev) => runRepoOp('Pushing remote', 'Pushed', r.remote_name, 'push', /** @type {HTMLElement} */ (ev.currentTarget)) }, 'Push'),
          el('button', { type: 'button', class: 'btn btn-xs btn-ghost', onClick: (/** @type {MouseEvent} */ ev) => runRepoOp('Pulling remote', 'Pulled', r.remote_name, 'pull', /** @type {HTMLElement} */ (ev.currentTarget)) }, 'Pull')
        )
      )
    )
  );

  return el(
    'div',
    { class: 'col', style: { gap: '20px' } },
    el(
      'section',
      { class: 'col', style: { gap: '12px' } },
      el(
        'div',
        { class: 'row-between' },
        el('h3', { class: 'panel-title' }, 'Library Remotes & Sync'),
        el('button', { type: 'button', class: 'btn btn-sm btn-primary', 'data-testid': 'repos-sync-all-btn', onClick: (/** @type {MouseEvent} */ ev) => runRepoOp('Syncing all remotes', 'Synced', undefined, 'sync', /** @type {HTMLElement} */ (ev.currentTarget)) }, icon('sync', 13), el('span', null, 'Sync All'))
      ),
      el(
        'div',
        { class: 'table-wrap' },
        el(
          'table',
          { class: 'data-table rt' },
          el('thead', null, el('tr', null, el('th', null, 'Remote'), el('th', null, 'Role'), el('th', null, 'Ahead/Behind'), el('th', null, 'Health'), el('th', null, 'Actions'))),
          el('tbody', null, ...(repoRows.length ? repoRows : [el('tr', null, el('td', { colspan: '5', class: 'muted' }, 'No remotes registered. Add one in Library.'))]))
        )
      )
    ),
    el(
      'section',
      { class: 'io-section' },
      el(
        'div',
        { class: 'row-between' },
        el('h3', { class: 'panel-title' }, 'Read-Through Media Cache & WAL Queue'),
        el(
          'div',
          { class: 'row' },
          el('button', {
            type: 'button',
            class: 'btn btn-sm',
            'data-testid': 'cache-prune-btn',
            onClick: async (/** @type {MouseEvent} */ ev) => {
              const work = beginWorking('Pruning read-through cache...', /** @type {HTMLElement} */ (ev.currentTarget));
              try {
                await bridge.mutateCache({ action: 'prune' });
                await refreshIo();
                rerender();
                work.done('Cache pruned', 'ok');
              } catch (err) {
                work.fail(err);
              }
            },
          }, icon('trash', 13), el('span', null, 'Prune Cache'))
        )
      ),
      cache
        ? el(
            'div',
            { class: 'kpi-strip' },
            el('div', { class: 'kpi-cell' }, el('span', { class: 'kpi-label' }, 'Used / Max'), el('span', { class: 'kpi-val num' }, `${formatBytes(cache.used_bytes)} / ${formatBytes(cache.max_bytes)}`)),
            el('div', { class: 'kpi-cell' }, el('span', { class: 'kpi-label' }, 'Entries / Pinned'), el('span', { class: 'kpi-val num' }, `${cache.entry_count} / ${cache.pinned_count}`)),
            el('div', { class: 'kpi-cell' }, el('span', { class: 'kpi-label' }, 'Pending WAL Uploads'), el('span', { class: 'kpi-val num' }, String(cache.pending_uploads ?? 0)))
          )
        : el('div', { class: 'muted' }, 'Cache status unavailable.')
    )
  );
}
