// @ts-check
import { beginWorking, closeModal, el, formatBytes, openModal, plural, toast } from '../dom.js';
import { icon } from '../icons.js';
import { openContextMenu } from '../menu.js';
import { SegmentedBar, StatusBadge } from '../components/index.js';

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

/** @param {string} k */
function humanKind(k) {
  switch (k) {
    case 'local_disk': return 'Local Disk';
    case 'cloud_bucket': return 'Cloud Bucket';
    case 'nas_share': return 'NAS Share';
    case 'http_endpoint': return 'HTTP';
    default: return k || 'Storage';
  }
}

/** @param {string} r */
function humanRole(r) {
  switch (r) {
    case 'source_only': return 'Source Only';
    case 'working_store': return 'Working Library';
    case 'archive': return 'Archive';
    case 'mirror': return 'Mirror';
    default: return r || 'Store';
  }
}

/** @param {string} t */
function humanTrust(t) {
  switch (t) {
    case 'trusted': return 'Trusted';
    case 'semi_trusted': return 'Semi-trusted';
    case 'untrusted': return 'Untrusted';
    default: return t || '';
  }
}

const DUMMY_ROUTE_URIS = new Set([
  'file:///photos/card',
  'file:///photos/raw',
  'smb://nas.local/photos',
  's3://mudroom-archive/2026',
]);

/**
 * Render the Back Office I/O panes (Locations, Watchers, Transfer photos, Sync).
 * @param {{
 *   store: import('../state.js').AppStore,
 *   bridge: import('../bridge.js').TransportBridge,
 *   refreshIo: () => Promise<void>,
 *   refreshCatalog: () => Promise<void>,
 *   rerender: () => void,
 *   onOpenCull?: () => Promise<void> | void,
 *   embedded?: boolean,
 *   section?: string | null,
 * }} ctx
 * @returns {HTMLElement}
 */
export function renderIoView(ctx) {
  const { store, bridge, refreshIo, refreshCatalog, rerender, onOpenCull, embedded = false, section = null } = ctx;

  const subtabs = [
    ['locations', 'Locations'],
    ['watchers', 'Watchers'],
    ['ingest', 'Ingest'],
    ['repos', 'Sync'],
  ];

  const activeSec = section || store.ioSubtab;
  const bar = !embedded && !section
    ? el(
        'div',
        { class: 'subtab-bar' },
        SegmentedBar({
          role: 'tablist',
          ariaLabel: 'I/O subtabs',
          value: activeSec,
          items: subtabs.map(([id, label]) => ({ id, label, testId: `io-subtab-${id}` })),
          onSelect: (id) => {
            store.ioSubtab = /** @type {any} */ (id);
            rerender();
          },
        })
      )
    : null;

  let body;
  if (activeSec === 'locations') {
    body = renderLocationsSubtab({ store, bridge, refreshIo, refreshCatalog, rerender });
  } else if (activeSec === 'watchers') {
    body = renderWatchersSubtab({ store, bridge, refreshIo, refreshCatalog, rerender, onOpenCull });
  } else if (activeSec === 'ingest') {
    body = renderIngestSubtab({ store, bridge, rerender });
  } else {
    body = renderReposSubtab({ store, bridge, refreshIo, refreshCatalog, rerender });
  }

  if (embedded) {
    return el('div', { class: 'col', style: { gap: '16px' }, 'data-testid': `view-io-${activeSec}` }, body);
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
  const inferredKindEl = el('div', { class: 'muted', style: { paddingTop: '8px' } }, inferKindLabel(locUriDraft));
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
      const trustLabel = def ? (def.retired ? `${humanTrust(def.trust)} \u00b7 retired` : humanTrust(def.trust)) : null;
      const scanLoc = async (/** @type {HTMLElement | null} */ btn = null) => {
        const w = beginWorking(`Scanning ${loc.name}...`, btn);
        try {
          await bridge.scanLocation({ id: loc.id });
          await refreshIo();
          rerender();
          w.done(`Scanned ${loc.name}`, 'ok');
        } catch (err) {
          w.fail(err);
        }
      };
      const delLoc = async () => {
        try {
          await bridge.deleteLocation(loc.id);
          await refreshIo();
          rerender();
        } catch (err) {
          toast(/** @type {Error} */ (err).message, 'err');
        }
      };
      return el(
        'tr',
        {
          'data-testid': `location-row-${loc.id}`,
          onContextMenu: (/** @type {MouseEvent} */ e) => {
            openContextMenu(e, [
              { label: 'Scan Location', onSelect: () => scanLoc() },
              { label: 'Edit Policy', onSelect: () => openLocationPolicyModal(loc, def) },
              'sep',
              { label: 'Remove Location', danger: true, confirm: true, onSelect: delLoc },
            ]);
          },
        },
        el('td', { 'data-label': 'Name' },
          el('strong', { style: { fontWeight: '600' } }, loc.name || loc.id),
          el('div', { class: 'muted mono truncate', style: { fontSize: '11px', maxWidth: '240px' }, title: loc.redacted_uri || loc.id }, loc.redacted_uri || loc.id)
        ),
        el('td', { 'data-label': 'Type' }, `${humanKind(loc.kind)} \u00b7 ${humanRole(loc.role)}`, trustLabel ? el('div', { class: 'muted', style: { fontSize: '11px' } }, trustLabel) : null),
        el(
          'td',
          { 'data-label': 'Status' },
          StatusBadge({ text: reach, tone: reach === 'online' ? 'muted' : 'warn' }),
          el('div', { class: 'muted num', style: { fontSize: '11px' } }, `${loc.indexed_file_count ?? 0} files \u00b7 ${formatBytes(loc.indexed_total_bytes)}`)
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
                onClick: (/** @type {MouseEvent} */ ev) => scanLoc(/** @type {HTMLElement} */ (ev.currentTarget)),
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
                class: 'btn btn-xs btn-ghost btn-danger',
                'data-testid': `del-loc-${loc.id}`,
                title: `Remove ${loc.name || loc.id}`,
                onClick: delLoc,
              },
              'Remove'
            )
          )
        )
      );
    }),
    ...remoteOnlyDefs.map((/** @type {any} */ def) =>
      el(
        'tr',
        { 'data-testid': `location-def-row-${def.location_id}` },
        el('td', { 'data-label': 'Name' }, el('strong', null, def.label || def.location_id), el('div', { class: 'muted mono truncate', style: { fontSize: '11px', maxWidth: '240px' } }, def.canonical_uri || 'Unbound on this device')),
        el('td', { 'data-label': 'Type' }, `${humanKind(def.kind)} \u00b7 ${humanRole(def.role)}`, el('div', { class: 'muted', style: { fontSize: '11px' } }, def.retired ? `${humanTrust(def.trust)} \u00b7 retired` : humanTrust(def.trust))),
        el('td', { 'data-label': 'Status' }, StatusBadge({ text: 'Synced Remote', tone: 'muted' })),
        el(
          'td',
          { 'data-label': 'Actions', class: 'rt-act' },
          el('div', { class: 'row' },
            el('button', {
              type: 'button',
              class: 'btn btn-xs btn-ghost',
              'data-testid': `policy-loc-${def.location_id}`,
              onClick: () => openLocationPolicyModal(null, def),
            }, 'Alias / Policy')
          )
        )
      )
    ),
  ];

  const openAddLocationModal = () => {
    openModal({
      title: 'Register Location',
      testId: 'loc-add-modal',
      variant: store.breakpoint === 'mobile' ? 'sheet' : 'center',
      body: el(
        'div',
        { class: 'col', style: { gap: '12px' } },
        el('div', { class: 'grid-2' }, el('label', { class: 'field' }, 'Name', locName), el('div', { class: 'field' }, 'Kind', inferredKindEl)),
        el('div', { class: 'grid-2' }, el('label', { class: 'field' }, 'URI', locUri), el('label', { class: 'field' }, 'Role', locRole)),
        el(
          'div',
          { class: 'row' },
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
                  closeModal();
                  await refreshIo();
                  rerender();
                } catch (err) {
                  toast(/** @type {Error} */ (err).message, 'err');
                }
              },
            },
            'Save Location'
          )
        )
      ),
    });
  };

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
    { class: 'col', style: { gap: '18px' } },
    el(
      'section',
      { class: 'col', style: { gap: '10px' } },
      el(
        'div',
        { class: 'row-between' },
        el('h3', { class: 'panel-title num' }, `Locations \u00b7 ${locRows.length}`),
        el(
          'div',
          { class: 'row', style: { gap: '6px' } },
          el(
            'button',
            {
              type: 'button',
              class: 'btn btn-sm',
              'data-testid': 'loc-probe-all-btn',
              onClick: async (/** @type {MouseEvent} */ ev) => {
                const locsToProbe = store.locations || [];
                if (!locsToProbe.length) {
                  toast('No locations registered to check', 'info');
                  return;
                }
                const work = beginWorking(`Checking ${plural(locsToProbe.length, 'location')}...`, /** @type {HTMLElement} */ (ev.currentTarget));
                try {
                  await Promise.all(locsToProbe.map((/** @type {any} */ l) => bridge.probeLocations({ id: l.id })));
                  await refreshIo();
                  rerender();
                  work.done(`Checked ${plural(locsToProbe.length, 'location')}`, 'ok');
                } catch (err) {
                  work.fail(err);
                }
              },
            },
            'Check All'
          ),
          el('button', { type: 'button', class: 'btn btn-primary btn-sm', 'data-testid': 'loc-open-add-btn', onClick: openAddLocationModal }, icon('plus', 14), el('span', null, 'Add Location'))
        )
      ),
      el(
        'div',
        { class: 'table-wrap' },
        el(
          'table',
          { class: 'data-table rt' },
          el('thead', null, el('tr', null, el('th', null, 'Name'), el('th', null, 'Type'), el('th', null, 'Status'), el('th', null, 'Actions'))),
          el('tbody', null, ...(locRows.length ? locRows : [el('tr', null, el('td', { colspan: '4', class: 'muted' }, 'No locations registered yet. Add one to scan photos.'))]))
        )
      )
    ),
    el(
      'section',
      { class: 'io-section' },
      el('h3', { class: 'panel-title num' }, `Indexed Files${store.indexQueried ? ` (${store.indexTotal || indexRows.length})` : ''}`),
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
                store.indexQueried = true;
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
          indexRows.length ? el('thead', null, el('tr', null, el('th', null, 'Location'), el('th', null, 'RelPath'), el('th', null, 'Size'), el('th', null, 'Presence'), el('th', null, 'Asset'))) : null,
          el('tbody', null, ...(indexRows.length ? indexRows : [el('tr', null, el('td', { colspan: '5', class: 'muted' }, store.indexQueried ? 'No indexed files match this filter.' : 'Click Browse Index to inspect scanned files.'))]))
        )
      )
    ),
    el(
      'details',
      { class: 'ed-details', 'data-testid': 'loc-rebind-details' },
      el('summary', null, 'Repair / Rebind Mount Paths'),
      el(
        'div',
        { class: 'col', style: { gap: '10px' } },
        el('div', { class: 'grid-2' }, el('label', { class: 'field' }, 'From Prefix', fromPrefix), el('label', { class: 'field' }, 'To Prefix', toPrefix)),
        el(
          'div',
          { class: 'act-pair' },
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
                  toast(`Rebound ${rep.locations_updated ?? 0} locations`, 'info');
                } catch (err) {
                  toast(/** @type {Error} */ (err).message, 'err');
                }
              },
            },
            'Rebind Prefix'
          )
        )
      )
    )
  );
}

/** @param {any} ctx */
function renderWatchersSubtab(ctx) {
  const { store, bridge, refreshIo, refreshCatalog, rerender, onOpenCull } = ctx;
  const wName = /** @type {HTMLInputElement} */ (el('input', { type: 'text', placeholder: 'Card Auto-Ingest', 'data-testid': 'watcher-name-input' }));
  const locs = store.locations || [];
  const locNames = new Map(locs.map((/** @type {any} */ l) => [l.id, l.name || l.id]));
  const defaultSrcId = (locs.find((/** @type {any} */ l) => l.role === 'source_only') || locs[0])?.id || '';
  const defaultDstId = (locs.find((/** @type {any} */ l) => l.id !== defaultSrcId) || locs[0])?.id || '';
  const wSrcLoc = /** @type {HTMLSelectElement} */ (
    el(
      'select',
      { 'data-testid': 'watcher-src-select' },
      ...locs.map((/** @type {any} */ l) => el('option', { value: l.id, selected: l.id === defaultSrcId }, l.name || l.id))
    )
  );
  const wDstLoc = /** @type {HTMLSelectElement} */ (
    el(
      'select',
      { 'data-testid': 'watcher-dst-select' },
      ...locs.map((/** @type {any} */ l) => el('option', { value: l.id, selected: l.id === defaultDstId }, l.name || l.id))
    )
  );
  const wTrigger = /** @type {HTMLSelectElement} */ (
    el('select', { 'data-testid': 'watcher-trigger-select' }, el('option', { value: 'continuous' }, 'Continuous'), el('option', { value: 'on_mount' }, 'On Mount'))
  );
  const wFilter = /** @type {HTMLSelectElement} */ (
    el('select', { 'data-testid': 'watcher-filter-select' }, el('option', { value: 'queue_human_filter' }, 'Review before copying'), el('option', { value: 'immediate' }, 'Copy immediately'))
  );

  const openAddWatcherModal = () => {
    openModal({
      title: 'Add Watcher',
      testId: 'watcher-add-modal',
      variant: store.breakpoint === 'mobile' ? 'sheet' : 'center',
      body: el(
        'div',
        { class: 'col', style: { gap: '12px' } },
        el('div', { class: 'grid-3' }, el('label', { class: 'field' }, 'Name', wName), el('label', { class: 'field' }, 'Trigger', wTrigger), el('label', { class: 'field' }, 'Action', wFilter)),
        el('div', { class: 'grid-2' }, el('label', { class: 'field' }, 'From Location', wSrcLoc), el('label', { class: 'field' }, 'To Location', wDstLoc)),
        el(
          'div',
          { class: 'row' },
          el(
            'button',
            {
              type: 'button',
              class: 'btn btn-primary btn-sm',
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
                  closeModal();
                  await refreshIo();
                  rerender();
                } catch (err) {
                  toast(/** @type {Error} */ (err).message, 'err');
                }
              },
            },
            'Save Watcher'
          )
        )
      ),
    });
  };

  const rows = (store.watchers || []).map((/** @type {any} */ w) => {
    const srcLbl = (w.sources || []).map((/** @type {any} */ s) => locNames.get(s.location_id) || s.location_id).filter(Boolean).join(', ');
    const dstLbl = (w.dest_location_ids || []).map((/** @type {string} */ id) => locNames.get(id) || id).filter(Boolean).join(', ');
    const routeTxt = srcLbl && dstLbl ? `${srcLbl} \u2192 ${dstLbl}` : '';
    const trigTxt = w.trigger_mode === 'on_mount' ? 'On mount' : 'Continuously';
    const filtTxt = w.filter_mode === 'immediate' ? 'copy immediately' : 'review before copying';
    const runWatcher = async (/** @type {HTMLElement | null} */ btn = null) => {
      const work = beginWorking(`Running watcher "${w.name}"...`, btn);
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
        if (onOpenCull) await onOpenCull();
        else {
          store.catalogSurface = 'cull';
          rerender();
        }
        work.done(`Watcher "${w.name}" executed`, 'ok');
      } catch (err) {
        work.fail(err);
      }
    };
    const toggleWatcher = async () => {
      try {
        await bridge.upsertWatcher({ id: w.id, enabled: !w.enabled });
        await refreshIo();
        rerender();
      } catch (err) {
        toast(/** @type {Error} */ (err).message, 'err');
      }
    };
    const delWatcher = async () => {
      try {
        await bridge.deleteWatcher(w.id);
        await refreshIo();
        rerender();
      } catch (err) {
        toast(/** @type {Error} */ (err).message, 'err');
      }
    };
    return el(
      'tr',
      {
        'data-testid': `watcher-row-${w.id}`,
        onContextMenu: (/** @type {MouseEvent} */ e) => {
          openContextMenu(e, [
            { label: 'Run Now', onSelect: () => runWatcher() },
            { label: w.enabled ? 'Pause Watcher' : 'Enable Watcher', onSelect: toggleWatcher },
            'sep',
            { label: 'Remove Watcher', danger: true, confirm: true, onSelect: delWatcher },
          ]);
        },
      },
      el('td', { 'data-label': 'Name' },
        el('strong', null, w.name),
        routeTxt ? el('div', { class: 'muted', style: { fontSize: '11px' } }, routeTxt) : null
      ),
      el('td', { 'data-label': 'Rule' }, `${trigTxt} \u00b7 ${filtTxt}`),
      el('td', { 'data-label': 'State' }, StatusBadge({ text: w.enabled ? 'Enabled' : 'Paused', tone: 'muted' })),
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
              onClick: (/** @type {MouseEvent} */ ev) => runWatcher(/** @type {HTMLElement} */ (ev.currentTarget)),
            },
            icon('play', 14),
            el('span', null, 'Run Now')
          ),
          el(
            'button',
            {
              type: 'button',
              class: 'btn btn-xs btn-ghost',
              onClick: toggleWatcher,
            },
            w.enabled ? 'Pause' : 'Enable'
          ),
          el(
            'button',
            {
              type: 'button',
              class: 'btn btn-xs btn-ghost btn-danger',
              onClick: delWatcher,
            },
            'Remove'
          )
        )
      )
    );
  });

  return el(
    'div',
    { class: 'col', style: { gap: '16px' } },
    el(
      'div',
      { class: 'row-between' },
      el('h3', { class: 'panel-title num' }, `Watchers \u00b7 ${(store.watchers || []).length}`),
      el('button', { type: 'button', class: 'btn btn-primary btn-sm', 'data-testid': 'watcher-open-add-btn', onClick: openAddWatcherModal }, icon('plus', 14), el('span', null, 'Add Watcher'))
    ),
    el(
      'div',
      { class: 'table-wrap' },
      el(
        'table',
        { class: 'data-table rt' },
        el('thead', null, el('tr', null, el('th', null, 'Name'), el('th', null, 'Rule'), el('th', null, 'State'), el('th', null, 'Actions'))),
        el('tbody', null, ...(rows.length ? rows : [el('tr', null, el('td', { colspan: '4', class: 'muted' }, 'No watchers configured.'))]))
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
    { class: 'col', style: { gap: '16px' } },
    el(
      'section',
      { class: 'col', style: { gap: '12px' } },
      el('h3', { class: 'panel-title' }, 'Transfer photos'),
      el('div', { class: 'grid-2' }, el('label', { class: 'field' }, 'From', sourcesInput), el('label', { class: 'field' }, 'To', destsInput)),
      el('div', { class: 'grid-2' }, el('label', { class: 'field' }, 'Action', modeSelect), el('div', { class: 'field' }, '\u00a0', el('div', { class: 'act-pair' },
        el('button', {
          type: 'button',
          class: 'btn',
          'data-testid': 'ingest-plan-btn',
          onClick: async () => {
            try {
              await bridge.plan(buildReq());
            } catch (err) {
              toast(/** @type {Error} */ (err).message, 'err');
            }
          },
        }, 'Dry-Run Plan'),
        el('button', {
          type: 'button',
          class: 'btn btn-primary',
          'data-testid': 'ingest-start-btn',
          onClick: async () => {
            try {
              await bridge.startTransfer(buildReq());
              rerender();
            } catch (err) {
              toast(/** @type {Error} */ (err).message, 'err');
            }
          },
        }, 'Start Transfer')
      ))),
      el(
        'details',
        { class: 'ed-details', 'data-testid': 'ingest-options-details' },
        el('summary', null, 'Options \u00b7 Path Template & Speed'),
        el('div', { class: 'grid-2' }, el('label', { class: 'field' }, 'Path Template', templateInput), el('label', { class: 'field' }, 'Speed Preset', presetSelect))
      )
    ),
    el('div', { class: 'col', 'data-testid': 'ingest-live-slot' }, .../** @type {Node[]} */ (renderIngestLiveCards(store)))
  );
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

  const humanSyncSummary = (/** @type {any} */ r) => {
    const ahead = Number(r.ahead_events ?? 0);
    const behind = Number(r.behind_events ?? 0);
    if (ahead > 0 && behind > 0) return `${ahead} to send \u00b7 ${behind} to receive`;
    if (ahead > 0) return `${ahead} ${ahead === 1 ? 'change' : 'changes'} to send`;
    if (behind > 0) return `${behind} ${behind === 1 ? 'change' : 'changes'} to receive`;
    return 'Up to date';
  };

  const repoRows = (store.repos || []).map((/** @type {any} */ r) => {
    const syncText = humanSyncSummary(r);
    return el(
      'div',
      { class: 'col', style: { gap: '8px', padding: '10px 0', borderBottom: '1px solid var(--hairline)' }, 'data-testid': `repo-row-${r.remote_name}` },
      el(
        'div',
        { class: 'row-between' },
        el('div', { class: 'col', style: { gap: '2px', minWidth: '0' } },
          el('strong', { style: { fontWeight: '600' } }, `${r.remote_name} \u00b7 ${syncText}`),
          el('span', { class: 'muted', style: { fontSize: '11px' } }, r.health || 'connected')
        ),
        el('button', { type: 'button', class: 'btn btn-sm', 'data-testid': `repo-sync-${r.remote_name}`, onClick: (/** @type {MouseEvent} */ ev) => runRepoOp('Syncing remote', 'Synced', r.remote_name, 'sync', /** @type {HTMLElement} */ (ev.currentTarget)) }, 'Sync')
      ),
      el(
        'details',
        { class: 'muted', style: { fontSize: '11px' } },
        el('summary', { style: { cursor: 'default' } }, 'Details'),
        el('div', { class: 'col', style: { gap: '8px', paddingTop: '6px' } },
          el('div', { class: 'mono truncate', title: r.redacted_uri || '' }, r.redacted_uri || ''),
          el('div', { class: 'row', style: { gap: '6px' } },
            el('button', { type: 'button', class: 'btn btn-xs btn-ghost', onClick: (/** @type {MouseEvent} */ ev) => runRepoOp('Pushing remote', 'Pushed', r.remote_name, 'push', /** @type {HTMLElement} */ (ev.currentTarget)) }, 'Push'),
            el('button', { type: 'button', class: 'btn btn-xs btn-ghost', onClick: (/** @type {MouseEvent} */ ev) => runRepoOp('Pulling remote', 'Pulled', r.remote_name, 'pull', /** @type {HTMLElement} */ (ev.currentTarget)) }, 'Pull')
          )
        )
      )
    );
  });

  return el(
    'div',
    { class: 'col', style: { gap: '20px' } },
    el(
      'section',
      { class: 'col', style: { gap: '8px' } },
      el(
        'div',
        { class: 'row-between' },
        el('h3', { class: 'panel-title num' }, `Remotes \u00b7 ${repoRows.length}`),
        el('button', { type: 'button', class: 'btn btn-sm btn-primary', 'data-testid': 'repos-sync-all-btn', onClick: (/** @type {MouseEvent} */ ev) => runRepoOp('Syncing all remotes', 'Synced', undefined, 'sync', /** @type {HTMLElement} */ (ev.currentTarget)) }, icon('sync', 14), el('span', null, 'Sync All'))
      ),
      ...(repoRows.length ? repoRows : [el('div', { class: 'muted', style: { fontSize: '12px' } }, 'No remotes registered. Add one in Setup.')])
    ),
    el(
      'section',
      { class: 'io-section' },
      el(
        'div',
        { class: 'row-between' },
        el('div', { class: 'col', style: { gap: '2px' } },
          el('h3', { class: 'panel-title' }, cache ? `Local Cache \u00b7 ${formatBytes(cache.used_bytes)} of ${formatBytes(cache.max_bytes)}` : 'Local Cache'),
          cache ? el('span', { class: 'muted num', style: { fontSize: '11px' } }, `${cache.entry_count} entries \u00b7 ${cache.pending_uploads ?? 0} pending uploads`) : null
        ),
        el('button', {
          type: 'button',
          class: 'btn btn-sm btn-danger',
          'data-testid': 'cache-prune-btn',
          onClick: async (/** @type {MouseEvent} */ ev) => {
            const work = beginWorking('Pruning cache...', /** @type {HTMLElement} */ (ev.currentTarget));
            try {
              await bridge.mutateCache({ action: 'prune' });
              await refreshIo();
              rerender();
              work.done('Cache pruned', 'ok');
            } catch (err) {
              work.fail(err);
            }
          },
        }, icon('trash', 14), el('span', null, 'Prune Cache'))
      )
    )
  );
}
