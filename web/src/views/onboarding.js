// @ts-check
import { beginWorking, el } from '../dom.js';
import { icon } from '../icons.js';
import { StatusBadge } from '../components/index.js';

/** @type {string} */
let lastImportSummary = '';

/** @param {string} label @param {HTMLElement} control @param {boolean} [top] */
const edRow = (label, control, top = false) =>
  el('div', { class: `ed-row ${top ? 'ed-row-top' : ''}`.trim() },
    el('label', { class: 'ed-row-label' }, label),
    el('div', { class: 'ed-row-control' }, control)
  );

/**
 * Onboarding & Library Setup view (centered 700px editorial column).
 * @param {{
 *   store: import('../state.js').AppStore,
 *   bridge: import('../bridge.js').TransportBridge,
 *   refreshAll: () => Promise<void>,
 *   onNavigate: (view: import('../state.js').ViewId) => void,
 * }} ctx
 * @returns {HTMLElement}
 */
export function renderOnboardingView(ctx) {
  const { store, bridge, refreshAll, onNavigate } = ctx;
  const st = store.libraryStatus;

  const pathInput = /** @type {HTMLInputElement} */ (
    el('input', {
      type: 'text',
      value: store.libraryPath || '',
      placeholder: '/path/to/library.sqlite (leave blank for default XDG library)',
      'data-testid': 'onboard-library-path',
    })
  );
  const catalogIdInput = /** @type {HTMLInputElement} */ (
    el('input', {
      type: 'text',
      placeholder: 'Optional catalog ID (e.g. main-2026)',
      'data-testid': 'onboard-catalog-id',
    })
  );

  const mirrorName = /** @type {HTMLInputElement} */ (
    el('input', { type: 'text', placeholder: 'e.g. origin', 'data-testid': 'onboard-mirror-name' })
  );
  const mirrorKind = /** @type {HTMLSelectElement} */ (
    el(
      'select',
      { 'data-testid': 'onboard-mirror-kind' },
      el('option', { value: 'sqlite_replica' }, 'SQLite Replica (file://)'),
      el('option', { value: 'transport_bundle' }, 'Transport Bundle (s3://, smb://, https://)')
    )
  );
  const mirrorUri = /** @type {HTMLInputElement} */ (
    el('input', {
      type: 'text',
      placeholder: 's3://studio-archive/mudroom-hub or file:///nas/hub',
      'data-testid': 'onboard-mirror-uri',
      onInput: () => {
        const u = mirrorUri.value.trim().toLowerCase();
        if (u.startsWith('file://') || u.startsWith('/')) mirrorKind.value = 'sqlite_replica';
        else if (u.includes('://')) mirrorKind.value = 'transport_bundle';
      },
    })
  );
  const mirrorEnv = /** @type {HTMLInputElement} */ (
    el('input', { type: 'text', placeholder: 'MUDROOM_REMOTE_TOKEN (env var name only)', 'data-testid': 'onboard-mirror-env' })
  );

  const importSrc = /** @type {HTMLInputElement} */ (
    el('input', {
      type: 'text',
      placeholder: '/path/to/catalog.lrcat, .lrlibrary, or photo folder',
      'data-testid': 'onboard-import-path',
    })
  );
  const importFmt = /** @type {HTMLSelectElement} */ (
    el(
      'select',
      { 'data-testid': 'onboard-import-format' },
      ...[
        ['auto', 'Auto-detect'],
        ['folder', 'Folder Scan (RAW/JPEG/XMP)'],
        ['lightroom', 'Lightroom (.lrcat / .lrlibrary)'],
        ['capture-one', 'Capture One (.cocatalogdb)'],
        ['darktable', 'darktable (library.db)'],
        ['digikam', 'digiKam (digikam4.db)'],
        ['photo-mechanic', 'Photo Mechanic (XMP)'],
        ['apple-photos', 'Apple Photos (.photoslibrary)'],
        ['xmp', 'XMP Sidecars'],
        ['canonical', 'Canonical (.mudroom.cat.json)'],
      ].map(([val, lbl]) => el('option', { value: val }, lbl))
    )
  );
  const importDry = /** @type {HTMLInputElement} */ (
    el('input', { type: 'checkbox', checked: false, 'data-testid': 'onboard-import-dry' })
  );
  const importOut = el('div', { class: 'muted mono', 'data-testid': 'onboard-import-result' }, lastImportSummary);

  const headerSection = el(
    'section',
    { class: 'col', style: { paddingBottom: '18px' }, 'data-testid': 'library-status-card' },
    el(
      'div',
      { class: 'ed-head', style: { paddingBottom: '0' } },
      el('div', null,
        el('h1', { class: 'ed-h1' }, 'Library Setup'),
        el('p', { class: 'ed-sub' }, 'Unified I/O, Tags, Collections, Edits & Saved Views backed by a local SQLite checkout.')
      ),
      StatusBadge({ text: store.libraryInitialized ? 'Initialized' : 'Not Initialized', tone: store.libraryInitialized ? 'ok' : 'warn' })
    ),
    st
      ? el(
          'div',
          { class: 'kpi-strip' },
          el('div', { class: 'kpi-cell' }, el('span', { class: 'kpi-label' }, 'Library ID'), el('span', { class: 'kpi-val mono truncate' }, st.library_id || '-')),
          el('div', { class: 'kpi-cell' }, el('span', { class: 'kpi-label' }, 'Assets'), el('span', { class: 'kpi-val num' }, String(st.assets ?? 0))),
          el('div', { class: 'kpi-cell' }, el('span', { class: 'kpi-label' }, 'Tags / Collections'), el('span', { class: 'kpi-val num' }, `${st.tags ?? 0} / ${st.collections ?? 0}`)),
          el('div', { class: 'kpi-cell' }, el('span', { class: 'kpi-label' }, 'Locations / Index'), el('span', { class: 'kpi-val num' }, `${st.locations_registered ?? 0} / ${st.location_index_entries ?? 0}`)),
          el('div', { class: 'kpi-cell' }, el('span', { class: 'kpi-label' }, 'Watchers / Remotes'), el('span', { class: 'kpi-val num' }, `${st.watchers ?? 0} / ${st.repo_remotes ?? 0}`)),
          el('div', { class: 'kpi-cell' }, el('span', { class: 'kpi-label' }, 'Variants / Events'), el('span', { class: 'kpi-val num' }, `${st.variants ?? 0} / ${st.events ?? 0}`))
        )
      : el('div', { class: 'muted', style: { fontSize: '12px' } }, 'No local Library checkout loaded yet. Initialize below for zero-config setup.'),
    store.libraryPath ? el('div', { class: 'mono muted truncate', style: { fontSize: '11px' } }, `Checkout: ${store.libraryPath}`) : null
  );

  const checkoutSection = el(
    'section',
    { class: 'ed-section' },
    el('div', { class: 'ed-section-head' }, el('h2', { class: 'ed-section-title' }, 'Local Checkout')),
    edRow('Library Path', pathInput),
    edRow('Library ID', catalogIdInput),
    el(
      'div',
      { class: 'ed-actions' },
      el(
        'button',
        {
          type: 'button',
          class: store.libraryInitialized ? 'btn' : 'btn btn-primary',
          'data-testid': 'onboard-init-btn',
          onClick: async (/** @type {MouseEvent} */ ev) => {
            const w = beginWorking('Initializing Library...', /** @type {HTMLElement} */ (ev.currentTarget));
            try {
              const res = await bridge.libraryInit({
                path: pathInput.value.trim() || undefined,
                catalog_id: catalogIdInput.value.trim() || undefined,
              });
              store.libraryInitialized = Boolean(res.library_path || res.status || res.initialized);
              store.libraryPath = res.library_path || store.libraryPath;
              store.libraryStatus = res.status || null;
              await refreshAll();
              w.done('Library initialized', 'ok');
            } catch (err) {
              w.fail(err);
            }
          },
        },
        'Initialize Library'
      ),
      el(
        'button',
        {
          type: 'button',
          class: 'btn',
          'data-testid': 'onboard-open-btn',
          onClick: async (/** @type {MouseEvent} */ ev) => {
            const w = beginWorking('Opening Library...', /** @type {HTMLElement} */ (ev.currentTarget));
            try {
              const res = await bridge.libraryOpen({ path: pathInput.value.trim() || undefined });
              store.libraryInitialized = Boolean(res.library_path || res.status || res.initialized);
              store.libraryPath = res.library_path || store.libraryPath;
              store.libraryStatus = res.status || null;
              await refreshAll();
              w.done('Opened Library', 'ok');
              onNavigate('catalog');
            } catch (err) {
              w.fail(err);
            }
          },
        },
        'Open Library'
      )
    )
  );

  const mirrorSection = el(
    'section',
    { class: 'ed-section' },
    el('div', { class: 'ed-section-head' }, el('h2', { class: 'ed-section-title' }, 'Remote Mirror')),
    edRow('Remote Name', mirrorName),
    edRow('Mirror Kind', mirrorKind),
    edRow('Remote URI', mirrorUri),
    edRow('Auth Env Var', mirrorEnv),
    el(
      'div',
      { class: 'ed-actions' },
      el(
        'button',
        {
          type: 'button',
          class: 'btn',
          'data-testid': 'onboard-connect-mirror-btn',
          onClick: async (/** @type {MouseEvent} */ ev) => {
            const w = beginWorking('Connecting remote mirror...', /** @type {HTMLElement} */ (ev.currentTarget));
            try {
              await bridge.libraryMirror({
                action: 'add',
                name: mirrorName.value.trim() || 'origin',
                kind: mirrorKind.value,
                uri: mirrorUri.value.trim(),
                auth_env: mirrorEnv.value.trim() || undefined,
                role: 'read_write_mirror',
              });
              await refreshAll();
              w.done('Remote mirror connected', 'ok');
            } catch (err) {
              w.fail(err);
            }
          },
        },
        icon('sync', 14),
        el('span', null, 'Connect Mirror & Sync')
      )
    )
  );

  const importSection = el(
    'section',
    { class: 'ed-section' },
    el('div', { class: 'ed-section-head' }, el('h2', { class: 'ed-section-title' }, 'Import Catalog or Folder')),
    edRow('Source Path', importSrc),
    edRow('Format', importFmt),
    edRow('Preview', el('label', { class: 'check' }, importDry, 'Dry run without modifying Library')),
    el(
      'div',
      { class: 'ed-actions' },
      el(
        'button',
        {
          type: 'button',
          class: store.libraryInitialized ? 'btn btn-primary' : 'btn',
          'data-testid': 'onboard-import-btn',
          onClick: async (/** @type {MouseEvent} */ ev) => {
            const w = beginWorking('Importing catalog into Library...', /** @type {HTMLElement} */ (ev.currentTarget));
            importOut.textContent = 'Scanning & importing...';
            try {
              const res = await bridge.libraryImport({
                source_path: importSrc.value.trim(),
                format: importFmt.value,
                dry_run: importDry.checked,
              });
              const count = res.assets_migrated ?? res.assets_imported ?? res.ingest_report?.assets_created ?? 0;
              const cols = res.collections_migrated ?? res.collections_imported ?? 0;
              lastImportSummary = `${res.dry_run ? '[DRY RUN] ' : ''}Imported ${count} assets (${cols} collections) via ${res.source_format || res.mode || 'auto'}`;
              importOut.textContent = lastImportSummary;
              await refreshAll();
              w.done('Import finished', 'ok');
            } catch (err) {
              lastImportSummary = `Error: ${/** @type {Error} */ (err).message}`;
              importOut.textContent = lastImportSummary;
              w.fail(err);
            }
          },
        },
        icon('download', 14),
        el('span', null, 'Import into Library')
      )
    ),
    lastImportSummary || importOut.textContent ? el('div', { class: 'ed-actions' }, importOut) : el('div', { class: 'ed-actions' }, importOut)
  );

  return el(
    'div',
    { class: 'editorial-scroll', 'data-testid': 'view-onboarding' },
    el('div', { class: 'editorial-col' }, headerSection, checkoutSection, mirrorSection, importSection)
  );
}
