// @ts-check
import { beginWorking, el } from '../dom.js';
import { icon } from '../icons.js';
import { EdRow, StatusBadge } from '../components/index.js';

/** @type {string} */
let lastImportSummary = '';
/** @type {string} */
let lastMirrorSummary = '';

/**
 * Onboarding & Library Setup view (centered 700px editorial column).
 * @param {{
 *   store: import('../state.js').AppStore,
 *   bridge: import('../bridge.js').TransportBridge,
 *   refreshAll: () => Promise<void>,
 *   onNavigate: (view: import('../state.js').ViewId) => void,
 *   embedded?: boolean,
 * }} ctx
 * @returns {HTMLElement}
 */
export function renderOnboardingView(ctx) {
  const { store, bridge, refreshAll, onNavigate, embedded = false } = ctx;
  const st = store.libraryStatus;
  const photoCount = st?.assets ?? (store.assets || []).length ?? 0;
  const remoteSource = store.repoRecords?.length ? store.repoRecords : (store.repos || []);
  const remoteNames = remoteSource.map((/** @type {any} */ r) => r.name || r.remote_name).filter(Boolean);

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
    { class: 'col', style: { paddingBottom: '16px' }, 'data-testid': 'library-status-card' },
    el(
      'div',
      { class: 'ed-head', style: { paddingBottom: '0' } },
      el('div', null,
        el('h1', { class: 'ed-h1' }, store.libraryInitialized ? `${photoCount} ${photoCount === 1 ? 'photo' : 'photos'} in this library` : 'Create or Open a Library'),
        el('p', { class: 'ed-sub' }, store.libraryInitialized
          ? `${st?.locations_registered ?? (store.locations || []).length} ${(st?.locations_registered ?? (store.locations || []).length) === 1 ? 'location' : 'locations'} \u00b7 ${st?.repo_remotes ?? remoteNames.length} ${(st?.repo_remotes ?? remoteNames.length) === 1 ? 'remote' : 'remotes'}${remoteNames.length ? ` (${remoteNames.join(', ')})` : ''}`
          : 'Choose a local path or initialize the default library.')
      ),
      store.libraryInitialized
        ? el('button', { type: 'button', class: 'btn btn-sm', 'data-testid': 'onboard-open-library-btn', onClick: () => onNavigate('catalog') }, 'Open Library')
        : StatusBadge({ text: 'Not Initialized', tone: 'warn' })
    ),
    store.libraryPath ? el('div', { class: 'mono muted truncate', style: { fontSize: '11px' } }, store.libraryPath) : null
  );

  const checkoutBody = [
    EdRow('Library Path', pathInput),
    EdRow('Library ID', catalogIdInput),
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
    ),
  ];

  const checkoutSection = store.libraryInitialized
    ? el(
        'details',
        { class: 'ed-details', 'data-testid': 'onboard-checkout-details' },
        el('summary', null, 'Storage & Local Checkout'),
        el('div', { class: 'col', style: { gap: '12px' } }, ...checkoutBody)
      )
    : el(
        'section',
        { class: 'ed-section' },
        el('div', { class: 'ed-section-head' }, el('h2', { class: 'ed-section-title' }, 'Local Checkout')),
        ...checkoutBody
      );

  const mirrorSection = el(
    'details',
    { class: 'ed-details', 'data-testid': 'onboard-mirror-details' },
    el('summary', null, `Remote Mirrors${remoteNames.length ? ` (${remoteNames.length})` : ''}`),
    el(
      'div',
      { class: 'col', style: { gap: '12px' } },
      remoteNames.length ? el('div', { class: 'muted', style: { fontSize: '12px' } }, `Connected: ${remoteNames.join(', ')}`) : null,
      EdRow('Remote Name', mirrorName),
      EdRow('Mirror Kind', mirrorKind),
      EdRow('Remote URI', mirrorUri),
      EdRow('Auth Env Var', mirrorEnv),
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
                lastMirrorSummary = `Connected mirror: ${mirrorName.value.trim() || 'origin'}`;
                await refreshAll();
                w.done('Remote mirror connected', 'ok');
              } catch (err) {
                w.fail(err);
              }
            },
          },
          icon('sync', 14),
          el('span', null, 'Connect Mirror')
        )
      ),
      lastMirrorSummary ? el('div', { class: 'ed-actions' }, el('span', { class: 'muted mono', 'data-testid': 'onboard-mirror-result' }, lastMirrorSummary)) : null
    )
  );

  const importSection = el(
    'section',
    { class: 'ed-section' },
    el('div', { class: 'ed-section-head' }, el('h2', { class: 'ed-section-title' }, 'Import Photos')),
    EdRow('Source Path', importSrc),
    EdRow('Format', importFmt),
    EdRow('Preview', el('label', { class: 'check' }, importDry, 'Dry run without modifying Library')),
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
        el('span', null, 'Import photos')
      ),
    ),
    el('div', { class: 'ed-actions' }, importOut)
  );

  const orderedSections = store.libraryInitialized
    ? [headerSection, importSection, mirrorSection, checkoutSection]
    : [headerSection, checkoutSection, importSection, mirrorSection];

  if (embedded) {
    return el('div', { class: 'col', style: { gap: '12px' }, 'data-testid': 'view-onboarding' }, ...orderedSections);
  }

  return el(
    'div',
    { class: 'editorial-scroll', 'data-testid': 'view-onboarding' },
    el('div', { class: 'editorial-col' }, ...orderedSections)
  );
}
