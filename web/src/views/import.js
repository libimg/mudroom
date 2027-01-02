// @ts-check
import { beginWorking, closeModal, el, openModal } from '../dom.js';
import { icon } from '../icons.js';
import { EdRow } from '../components/index.js';

const PHOTO_EXTS = new Set([
  'jpg', 'jpeg', 'png', 'tif', 'tiff', 'webp', 'heic', 'heif', 'avif', 'jxl',
  'dng', 'arw', 'cr2', 'cr3', 'nef', 'nrw', 'raf', 'orf', 'rw2', 'pef', 'srw',
  'rwl', '3fr', 'fff', 'iiq', 'mrw', 'x3f', 'erf', 'mef', 'mos', 'kdc', 'dcr',
]);

const PHOTO_INPUT_ACCEPT = Array.from(PHOTO_EXTS, (ext) => `.${ext}`).join(',');

/**
 * @param {File} file
 * @param {string} [relPath]
 */
function isSupportedPhotoFile(file, relPath = '') {
  const path = (relPath || file.name || '').trim();
  if (!path) return false;
  if (path.split(/[\\/]/).some((seg) => seg.startsWith('.'))) return false;
  const name = (file.name || '').trim();
  if (!name || name.startsWith('.')) return false;
  const dot = name.lastIndexOf('.');
  const ext = dot >= 0 ? name.slice(dot + 1).toLowerCase() : '';
  return PHOTO_EXTS.has(ext);
}

/** @param {any} res */
export function formatImportResult(res) {
  if (res.dry_run && res.mode === 'folder_scan') {
    return `[DRY RUN] Found ${res.files_found ?? 0} photos via folder_scan`;
  }
  const rep = res.ingest_report;
  if (rep) {
    const created = rep.assets_created ?? 0;
    const matched = (rep.exact_matches ?? 0) + (rep.surrogates_promoted ?? 0) + (rep.auto_linked ?? 0);
    const scanned = rep.files_scanned ?? 0;
    const via = res.mode || 'folder_scan';
    if (created === 0 && matched > 0) {
      return `Imported ${scanned} scanned ${scanned === 1 ? 'photo' : 'photos'} (${matched} already in library) via ${via}`;
    }
    return `Imported ${created} assets (0 collections) via ${via}`;
  }
  const count = res.assets_migrated ?? res.assets_imported ?? 0;
  const cols = res.collections_migrated ?? res.collections_imported ?? 0;
  return `${res.dry_run ? '[DRY RUN] ' : ''}Imported ${count} assets (${cols} collections) via ${res.source_format || res.mode || 'auto'}`;
}

/**
 * @param {{
 *   store: import('../state.js').AppStore,
 *   bridge: import('../bridge.js').TransportBridge,
 *   refreshAll: () => Promise<void>,
 *   sourcePath: string,
 *   format?: string,
 *   dryRun?: boolean,
 *   libraryPath?: string,
 *   resultEl?: HTMLElement | null,
 *   triggerEl?: HTMLElement | null,
 *   onResult?: (summary: string, res: any) => void,
 *   onSuccess?: (summary: string, res: any) => void,
 * }} opts
 */
export async function runImportFromPath(opts) {
  const { store, bridge, refreshAll, sourcePath, format, dryRun, libraryPath, resultEl, triggerEl, onResult, onSuccess } = opts;
  const w = beginWorking('Importing photos into Library...', triggerEl || null);
  if (resultEl) {
    resultEl.classList.remove('err');
    resultEl.textContent = 'Scanning & importing...';
  }
  try {
    const cleanSrc = (sourcePath || '').trim();
    if (!cleanSrc) {
      throw new Error('Enter a folder, photo, or catalog path (or choose files/folder).');
    }
    const res = await bridge.libraryImport({
      library_path: libraryPath || store.libraryPath || undefined,
      source_path: cleanSrc,
      format: format || 'auto',
      dry_run: Boolean(dryRun),
    });
    if (!res.dry_run) store.libraryInitialized = true;
    const summary = formatImportResult(res);
    if (resultEl) resultEl.textContent = summary;
    if (onResult) onResult(summary, res);
    await refreshAll();
    w.done('Import finished', 'ok');
    if (onSuccess) onSuccess(summary, res);
    return summary;
  } catch (err) {
    const msg = `Error: ${/** @type {Error} */ (err).message}`;
    if (resultEl) {
      resultEl.classList.add('err');
      resultEl.textContent = msg;
    }
    if (onResult) onResult(msg, null);
    w.fail(err);
    return null;
  }
}

/**
 * @param {{
 *   bridge: import('../bridge.js').TransportBridge,
 *   store: import('../state.js').AppStore,
 *   refreshAll: () => Promise<void>,
 *   files: { file: File, relPath: string }[],
 *   libraryPath?: string,
 *   resultEl?: HTMLElement | null,
 *   triggerEl?: HTMLElement | null,
 *   onResult?: (summary: string, res: any) => void,
 *   onSuccess?: (summary: string, res: any) => void,
 * }} opts
 */
export async function uploadAndImportFiles(opts) {
  const { bridge, store, refreshAll, files, libraryPath, resultEl, triggerEl, onResult, onSuccess } = opts;
  const mediaFiles = files.filter((item) => isSupportedPhotoFile(item.file, item.relPath));
  if (!mediaFiles.length) {
    const msg = 'Error: No supported photo files found in selection.';
    if (resultEl) {
      resultEl.classList.add('err');
      resultEl.textContent = msg;
    }
    if (onResult) onResult(msg, null);
    const w = beginWorking('Checking selected files...', triggerEl || null);
    w.fail(new Error('No supported photo files found in selection.'));
    return null;
  }

  const w = beginWorking(`Uploading ${mediaFiles.length} ${mediaFiles.length === 1 ? 'photo' : 'photos'}...`, triggerEl || null);
  const batchId = `web_${Date.now().toString(36)}_${Math.random().toString(36).slice(2, 8)}`;
  const libQ = (libraryPath || store.libraryPath) ? `&path=${encodeURIComponent(libraryPath || store.libraryPath)}` : '';
  try {
    for (let i = 0; i < mediaFiles.length; i++) {
      const { file, relPath } = mediaFiles[i];
      if (resultEl) {
        resultEl.classList.remove('err');
        resultEl.textContent = `Uploading ${i + 1}/${mediaFiles.length}: ${file.name}...`;
      }
      const upPath = `/api/library/import/upload?batch_id=${encodeURIComponent(batchId)}&rel_path=${encodeURIComponent(relPath)}${libQ}`;
      if (bridge.isTauri) {
        bridge.unpackReply(await bridge.tryTauriInvoke('api_upload', await file.arrayBuffer(), { headers: { 'x-mudroom-path': upPath } }));
      } else {
        const resp = await fetch(`${bridge.baseUrl}${upPath}`, {
          method: 'POST', credentials: 'same-origin', headers: { 'Content-Type': 'application/octet-stream' }, body: file,
        });
        const payload = (resp.headers.get('content-type') || '').includes('application/json') ? await resp.json() : null;
        if (!resp.ok) bridge.failReply(resp.status, payload);
      }
    }
    if (resultEl) resultEl.textContent = 'Indexing uploaded photos...';
    const res = await bridge.request(
      'POST',
      `/api/library/import/upload?batch_id=${encodeURIComponent(batchId)}&finalize=1${libQ}`,
      {}
    );
    store.libraryInitialized = true;
    const summary = formatImportResult(res);
    if (resultEl) resultEl.textContent = summary;
    if (onResult) onResult(summary, res);
    await refreshAll();
    w.done('Import finished', 'ok');
    if (onSuccess) onSuccess(summary, res);
    return summary;
  } catch (err) {
    const msg = `Error: ${/** @type {Error} */ (err).message}`;
    if (resultEl) {
      resultEl.classList.add('err');
      resultEl.textContent = msg;
    }
    if (onResult) onResult(msg, null);
    w.fail(err);
    return null;
  }
}

/**
 * @param {'files' | 'folder'} mode
 * @returns {Promise<{ file: File, relPath: string }[] | null>}
 */
async function pickBrowserFiles(mode) {
  const probeInput = document.createElement('input');
  if (mode === 'folder' && !('webkitdirectory' in probeInput) && typeof (/** @type {any} */ (window).showDirectoryPicker) === 'function') {
    try {
      const dirHandle = await /** @type {any} */ (window).showDirectoryPicker({ mode: 'read' });
      /** @type {{ file: File, relPath: string }[]} */
      const collected = [];
      /** @param {any} handle @param {string} prefix */
      const walk = async (handle, prefix) => {
        for await (const [name, entry] of handle.entries()) {
          if (name.startsWith('.')) continue;
          const rel = prefix ? `${prefix}/${name}` : name;
          if (entry.kind === 'file') {
            collected.push({ file: await entry.getFile(), relPath: rel });
          } else if (entry.kind === 'directory') {
            await walk(entry, rel);
          }
        }
      };
      await walk(dirHandle, '');
      return collected;
    } catch (err) {
      if (/** @type {Error} */ (err)?.name === 'AbortError') return null;
      // Fall through to standard file input if showDirectoryPicker fails.
    }
  }

  return await new Promise((resolve) => {
    const input = document.createElement('input');
    input.type = 'file';
    input.multiple = true;
    input.hidden = true;
    if (mode === 'folder' && 'webkitdirectory' in input) {
      /** @type {any} */ (input).webkitdirectory = true;
    } else {
      input.accept = PHOTO_INPUT_ACCEPT;
    }
    let settled = false;
    const finish = (/** @type {{ file: File, relPath: string }[] | null} */ out) => {
      if (settled) return;
      settled = true;
      input.remove();
      resolve(out);
    };
    input.addEventListener('change', () => {
      const list = Array.from(input.files || []).map((file) => ({
        file,
        relPath: (/** @type {any} */ (file).webkitRelativePath || file.name).replace(/^\/+/, ''),
      }));
      finish(list.length ? list : null);
    });
    input.addEventListener('cancel', () => finish(null));
    document.body.appendChild(input);
    input.click();
  });
}

/**
 * @param {{
 *   mode: 'files' | 'folder',
 *   store: import('../state.js').AppStore,
 *   bridge: import('../bridge.js').TransportBridge,
 *   refreshAll: () => Promise<void>,
 *   libraryPath?: string,
 *   resultEl?: HTMLElement | null,
 *   triggerEl?: HTMLElement | null,
 *   onResult?: (summary: string, res: any) => void,
 *   onSuccess?: (summary: string, res: any) => void,
 * }} opts
 */
export async function pickAndImport(opts) {
  const { mode, bridge, store, refreshAll, libraryPath, resultEl, triggerEl, onResult, onSuccess } = opts;
  const tauriPending = mode === 'folder' ? bridge.pickImportFolder() : bridge.pickImportFiles();
  if (tauriPending) {
    /** @type {ReturnType<typeof beginWorking> | null} */
    let w = null;
    try {
      const picked = await tauriPending;
      const paths = Array.isArray(picked)
        ? picked.map((p) => (typeof p === 'string' ? p.trim() : '')).filter(Boolean)
        : (typeof picked === 'string' && picked.trim() ? [picked.trim()] : []);
      if (!paths.length) return null;
      if (paths.length === 1) {
        return await runImportFromPath({
          store,
          bridge,
          refreshAll,
          sourcePath: paths[0],
          format: 'auto',
          dryRun: false,
          libraryPath,
          resultEl,
          triggerEl,
          onResult,
          onSuccess,
        });
      }
      w = beginWorking(`Importing ${paths.length} photos...`, triggerEl || null);
      let totalCreated = 0;
      let totalScanned = 0;
      let lastRes = null;
      for (let i = 0; i < paths.length; i++) {
        if (resultEl) {
          resultEl.classList.remove('err');
          resultEl.textContent = `Importing ${i + 1}/${paths.length}: ${paths[i].split(/[\\/]/).pop()}...`;
        }
        lastRes = await bridge.libraryImport({
          library_path: libraryPath || store.libraryPath || undefined,
          source_path: paths[i],
          format: 'auto',
          dry_run: false,
        });
        store.libraryInitialized = true;
        const rep = lastRes?.ingest_report;
        if (rep) {
          totalCreated += rep.assets_created ?? 0;
          totalScanned += rep.files_scanned ?? 1;
        } else {
          totalCreated += lastRes?.assets_migrated ?? lastRes?.assets_imported ?? 0;
          totalScanned += 1;
        }
      }
      const summary = `Imported ${totalCreated} new assets (${totalScanned} selected) via native picker`;
      if (resultEl) resultEl.textContent = summary;
      if (onResult) onResult(summary, lastRes);
      await refreshAll();
      w.done('Import finished', 'ok');
      if (onSuccess) onSuccess(summary, lastRes);
      return summary;
    } catch (err) {
      const msg = `Error: ${/** @type {Error} */ (err).message}`;
      if (resultEl) {
        resultEl.classList.add('err');
        resultEl.textContent = msg;
      }
      if (onResult) onResult(msg, null);
      if (store.libraryInitialized) await refreshAll().catch(() => {});
      (w || beginWorking('Picking files...', triggerEl || null)).fail(err);
      return null;
    }
  }
  const picked = await pickBrowserFiles(mode);
  if (!picked) return null;
  return await uploadAndImportFiles({
    bridge,
    store,
    refreshAll,
    files: picked,
    libraryPath,
    resultEl,
    triggerEl,
    onResult,
    onSuccess,
  });
}

/** @param {string} [testId] */
export function buildImportFormatSelect(testId = 'import-modal-format') {
  return /** @type {HTMLSelectElement} */ (
    el(
      'select',
      { 'data-testid': testId },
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
}

/**
 * @param {{
 *   store: import('../state.js').AppStore,
 *   bridge: import('../bridge.js').TransportBridge,
 *   refreshAll: () => Promise<void>,
 * }} ctx
 */
export function openImportModal(ctx) {
  const { store, bridge, refreshAll } = ctx;
  const pathInput = /** @type {HTMLInputElement} */ (
    el('input', {
      type: 'text',
      placeholder: '/path/to/photos, photo.jpg, or catalog.lrcat',
      'data-testid': 'import-modal-path',
    })
  );
  const fmtSelect = buildImportFormatSelect('import-modal-format');
  const dryCheck = /** @type {HTMLInputElement} */ (
    el('input', { type: 'checkbox', checked: false, 'data-testid': 'import-modal-dry' })
  );
  const resultEl = el('div', { class: 'muted mono', 'data-testid': 'import-modal-result' });

  const dropZone = el(
    'div',
    {
      class: 'tonal-panel col',
      style: { gap: '8px', alignItems: 'center', textAlign: 'center', padding: '14px' },
      'data-testid': 'import-modal-dropzone',
      onDragOver: (/** @type {DragEvent} */ e) => {
        e.preventDefault();
      },
      onDrop: async (/** @type {DragEvent} */ e) => {
        e.preventDefault();
        const rawFiles = Array.from(e.dataTransfer?.files || []);
        if (!rawFiles.length) return;
        await uploadAndImportFiles({
          bridge,
          store,
          refreshAll,
          files: rawFiles.map((file) => ({ file, relPath: file.name })),
          resultEl,
          onSuccess: () => closeModal(),
        });
      },
    },
    el('div', { class: 'muted', style: { fontSize: '12px' } }, 'Choose local photos or a folder from your computer, or drop photos here'),
    el(
      'div',
      { class: 'row', style: { gap: '8px' } },
      el('button', {
        type: 'button',
        class: 'btn btn-sm',
        'data-testid': 'import-modal-choose-folder-btn',
        onClick: (/** @type {MouseEvent} */ ev) =>
          pickAndImport({
            mode: 'folder',
            store,
            bridge,
            refreshAll,
            resultEl,
            triggerEl: /** @type {HTMLElement} */ (ev.currentTarget),
            onSuccess: () => closeModal(),
          }),
      }, icon('folder', 14), el('span', null, 'Choose Folder\u2026')),
      el('button', {
        type: 'button',
        class: 'btn btn-sm',
        'data-testid': 'import-modal-choose-files-btn',
        onClick: (/** @type {MouseEvent} */ ev) =>
          pickAndImport({
            mode: 'files',
            store,
            bridge,
            refreshAll,
            resultEl,
            triggerEl: /** @type {HTMLElement} */ (ev.currentTarget),
            onSuccess: () => closeModal(),
          }),
      }, icon('upload', 14), el('span', null, 'Choose Photos\u2026'))
    )
  );

  openModal({
    title: 'Import Photos',
    testId: 'import-modal',
    variant: store.breakpoint === 'mobile' ? 'sheet' : 'center',
    body: el(
      'div',
      { class: 'col', style: { gap: '12px' } },
      dropZone,
      EdRow('Source Path', pathInput),
      EdRow('Format', fmtSelect),
      EdRow('Preview', el('label', { class: 'check' }, dryCheck, 'Dry run without modifying Library')),
      el(
        'div',
        { class: 'row-between' },
        el('div', { class: 'muted', style: { fontSize: '11px' } }, 'Local paths index files in place without copying.'),
        el(
          'button',
          {
            type: 'button',
            class: 'btn btn-primary btn-sm',
            'data-testid': 'import-modal-submit-btn',
            onClick: (/** @type {MouseEvent} */ ev) =>
              runImportFromPath({
                store,
                bridge,
                refreshAll,
                sourcePath: pathInput.value,
                format: fmtSelect.value,
                dryRun: dryCheck.checked,
                resultEl,
                triggerEl: /** @type {HTMLElement} */ (ev.currentTarget),
                onSuccess: (_s, res) => {
                  if (!res?.dry_run) closeModal();
                },
              }),
          },
          icon('download', 14),
          el('span', null, 'Import photos')
        )
      ),
      resultEl
    ),
  });
}
