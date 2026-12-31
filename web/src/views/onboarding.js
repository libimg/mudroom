// @ts-check
import { beginWorking, el, toast } from '../dom.js';

/** @type {string} */
let lastImportSummary = '';

/**
 * Onboarding & Library switcher view.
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
      el('option', { value: 'postgres_hub' }, 'Postgres Hub (postgres://)'),
      el('option', { value: 'transport_bundle' }, 'Transport Bundle (s3://, smb://, https://)')
    )
  );
  const mirrorUri = /** @type {HTMLInputElement} */ (
    el('input', {
      type: 'text',
      placeholder: 'postgres://hub.local/mudroom or file:///nas/hub',
      'data-testid': 'onboard-mirror-uri',
      onInput: () => {
        const u = mirrorUri.value.trim().toLowerCase();
        if (u.startsWith('postgres://') || u.startsWith('postgresql://')) mirrorKind.value = 'postgres_hub';
        else if (u.startsWith('file://') || u.startsWith('/')) mirrorKind.value = 'sqlite_replica';
        else if (u.includes('://')) mirrorKind.value = 'transport_bundle';
      },
    })
  );
  const mirrorEnv = /** @type {HTMLInputElement} */ (
    el('input', { type: 'text', placeholder: 'PGPASSWORD (env var name only)', 'data-testid': 'onboard-mirror-env' })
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

  const statusCard = el(
    'div',
    { class: 'card col', 'data-testid': 'library-status-card' },
    el(
      'div',
      { class: 'card-title' },
      el('span', null, 'Centralized Library Store'),
      el(
        'span',
        { class: `badge ${store.libraryInitialized ? 'badge-ok' : 'badge-warn'}` },
        store.libraryInitialized ? 'Initialized' : 'Not Initialized'
      )
    ),
    el('div', { class: 'muted' }, 'Full centralized catalog store & sync hub. This device keeps a fast local SQLite cache/checkout.'),
    st
      ? el(
          'div',
          { class: 'grid-3' },
          el('div', null, el('div', { class: 'muted' }, 'Library ID'), el('div', { class: 'mono truncate' }, st.library_id || '-')),
          el('div', null, el('div', { class: 'muted' }, 'Assets'), el('strong', { class: 'num' }, String(st.assets ?? 0))),
          el('div', null, el('div', { class: 'muted' }, 'Tags / Collections'), el('strong', { class: 'num' }, `${st.tags ?? 0} / ${st.collections ?? 0}`)),
          el('div', null, el('div', { class: 'muted' }, 'Locations / Index'), el('strong', { class: 'num' }, `${st.locations_registered ?? 0} / ${st.location_index_entries ?? 0}`)),
          el('div', null, el('div', { class: 'muted' }, 'Watchers / Remotes'), el('strong', { class: 'num' }, `${st.watchers ?? 0} / ${st.repo_remotes ?? 0}`)),
          el('div', null, el('div', { class: 'muted' }, 'Variants / Events'), el('strong', { class: 'num' }, `${st.variants ?? 0} / ${st.events ?? 0}`))
        )
      : el('div', { class: 'muted' }, 'No local Library cache loaded yet. Initialize below for zero-config Day-1 setup.'),
    store.libraryPath ? el('div', { class: 'mono muted truncate' }, `Local cache: ${store.libraryPath}`) : null
  );

  const freshCard = el(
    'div',
    { class: 'card col' },
    el('h3', { class: 'card-title' }, 'Local Library Checkout / Init'),
    el('label', { class: 'field' }, 'Library Path', pathInput),
    el('label', { class: 'field' }, 'Catalog ID (optional)', catalogIdInput),
    el(
      'div',
      { class: 'row' },
      el(
        'button',
        {
          type: 'button',
          class: 'btn btn-primary',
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
              const res = await bridge.libraryOpen({
                path: pathInput.value.trim() || undefined,
              });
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
        'Open & Browse Catalog'
      )
    )
  );

  const mirrorCard = el(
    'div',
    { class: 'card col' },
    el('h3', { class: 'card-title' }, 'Connect Remote Mirror / Hub'),
    el('label', { class: 'field' }, 'Remote Name', mirrorName),
    el('label', { class: 'field' }, 'Mirror Kind', mirrorKind),
    el('label', { class: 'field' }, 'Remote URI', mirrorUri),
    el('label', { class: 'field' }, 'Auth Env Var Name (optional)', mirrorEnv),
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
      'Connect Mirror & Sync'
    )
  );

  const importCard = el(
    'div',
    { class: 'card col' },
    el('h3', { class: 'card-title' }, 'Import External Catalog or Folder'),
    el('label', { class: 'field' }, 'Source Path (.lrcat, .lrlibrary, folder, XMP)', importSrc),
    el('label', { class: 'field' }, 'Format', importFmt),
    el('label', { class: 'check' }, importDry, 'Dry Run Preview'),
    el(
      'button',
      {
        type: 'button',
        class: 'btn btn-primary',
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
      'Import into Library'
    ),
    importOut
  );

  return el(
    'div',
    { class: 'col', 'data-testid': 'view-onboarding' },
    statusCard,
    el('div', { class: 'grid-3' }, freshCard, mirrorCard, importCard)
  );
}
