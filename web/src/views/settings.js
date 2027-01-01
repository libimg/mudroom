// @ts-check
import { beginWorking, el } from '../dom.js';
import { icon } from '../icons.js';
import { EdRow } from '../components/index.js';

/**
 * Render the Settings View (centered 700px editorial column).
 * @param {{
 *   store: import('../state.js').AppStore,
 *   bridge: import('../bridge.js').TransportBridge,
 *   refreshAll: () => Promise<void>,
 *   rerender: () => void,
 * }} ctx
 * @returns {HTMLElement}
 */
export function renderSettingsView(ctx) {
  const { store, bridge, refreshAll, rerender } = ctx;
  const s = store.settings || { config_path: null, source: 'defaults', config: {} };
  const initialConfigJson = s.config ? JSON.stringify(s.config, null, 2) : (s.toml || '{}');

  const tomlArea = /** @type {HTMLTextAreaElement} */ (
    el('textarea', {
      value: initialConfigJson,
      style: { minHeight: '220px' },
      'data-testid': 'settings-toml-editor',
    })
  );
  const pathIn = /** @type {HTMLInputElement} */ (
    el('input', { type: 'text', value: s.config_path || '', placeholder: 'Optional config.toml save path', 'data-testid': 'settings-path-input' })
  );
  const configStatus = el('div', { class: 'muted mono', 'data-testid': 'settings-status' }, `Source: ${s.source || 'defaults'}${s.config_path ? ` (${s.config_path})` : ''}`);

  const migTarget = /** @type {HTMLInputElement} */ (el('input', { type: 'text', placeholder: '/path/to/export.sqlite', 'data-testid': 'lib-migrate-target' }));
  const migTo = /** @type {HTMLSelectElement} */ (
    el('select', { 'data-testid': 'lib-migrate-to' }, el('option', { value: 'sqlite' }, 'SQLite'), el('option', { value: 'in_place' }, 'In-Place'))
  );
  const splitQuery = /** @type {HTMLInputElement} */ (el('input', { type: 'text', placeholder: 'Filter query (e.g. rating:>=3)', 'data-testid': 'lib-split-query' }));
  const splitOut = /** @type {HTMLInputElement} */ (el('input', { type: 'text', placeholder: '/path/to/travel_slice', 'data-testid': 'lib-split-out' }));
  const mergeOther = /** @type {HTMLInputElement} */ (el('input', { type: 'text', placeholder: '/path/to/other_library.sqlite', 'data-testid': 'lib-merge-other' }));
  const libOpOut = el('div', { class: 'muted mono', 'data-testid': 'lib-lifecycle-result' });

  const shortcuts = [
    ['\u2190 / \u2192 / \u2191 / \u2193', 'Navigate grid or filmstrip frames'],
    ['P / U / X', 'Pick / Unflag / Reject (auto-advances in Library \u2192 Cull)'],
    ['0 \u2013 5', 'Set star rating 0..5'],
    ['6 \u2013 9', 'Set Red / Yellow / Green / Blue color label'],
    ['G / Space / C', 'Switch Grid / Loupe / 2-Up Compare'],
    ['I', 'Toggle Library Info inspector'],
    ['\\ / J / R / F', 'Before|After / Clipping / Crop grid / Face boxes'],
    ['Q/W/E/C/H/S/A/V + Drag', 'Speed-Edit Exposure, Temp, Tint, Contrast, Highlights, Shadows, Clarity, Vibrance'],
  ];

  const canInstall = Boolean(/** @type {any} */ (window).__mudroomCanInstall?.());

  return el(
    'div',
    { class: 'editorial-scroll', 'data-testid': 'view-settings' },
    el(
      'div',
      { class: 'editorial-col' },
      el(
        'section',
        { class: 'col', style: { paddingBottom: '16px' } },
        el(
          'div',
          { class: 'ed-head', style: { paddingBottom: '0' } },
          el('div', null,
            el('h1', { class: 'ed-h1' }, 'Appearance'),
            el('p', { class: 'ed-sub' }, 'Theme, desktop app installation, and keyboard bindings.')
          )
        ),
        EdRow(
          'Theme',
          el(
            'div',
            { class: 'row', style: { gap: '8px' } },
            el('button', {
              type: 'button',
              class: 'btn btn-sm',
              'data-testid': 'settings-theme-btn',
              onClick: () => {
                store.setTheme(store.theme === 'dark' ? 'light' : 'dark');
                rerender();
              },
            }, icon(store.theme === 'dark' ? 'moon' : 'sun', 14), el('span', null, store.theme === 'dark' ? 'Darkroom' : 'Daylight'))
          )
        ),
        canInstall
          ? EdRow(
              'Desktop App',
              el(
                'div',
                { class: 'row', style: { gap: '8px' } },
                el(
                  'button',
                  {
                    id: 'install-btn',
                    type: 'button',
                    class: 'btn btn-sm',
                    'data-testid': 'settings-install-btn',
                    onClick: () => /** @type {any} */ (window).__mudroomTriggerInstall?.(),
                  },
                  icon('download', 14),
                  el('span', null, 'Install Mudroom')
                )
              )
            )
          : null
      ),

      el(
        'section',
        { class: 'ed-section' },
        el('div', { class: 'ed-section-head' }, el('h2', { class: 'ed-section-title' }, 'Keyboard Shortcuts')),
        el(
          'div',
          { class: 'table-wrap' },
          el(
            'table',
            { class: 'data-table rt' },
            el('tbody', null, ...shortcuts.map(([k, desc]) =>
              el('tr', null, el('td', { 'data-label': 'Shortcut' }, el('kbd', { class: 'kbd' }, k)), el('td', { class: 'muted', 'data-label': 'Action' }, desc))
            ))
          )
        )
      ),

      el(
        'details',
        { class: 'ed-details', 'data-testid': 'settings-advanced-details' },
        el('summary', null, 'Advanced \u00b7 Configuration & Library Tools'),
        el(
          'div',
          { class: 'col', style: { gap: '18px' } },
          el(
            'section',
            { class: 'ed-section' },
            el('div', { class: 'ed-section-head' },
              el('h2', { class: 'ed-section-title' }, 'Configuration'),
              configStatus
            ),
            EdRow('Config File Path', pathIn),
            EdRow('Config JSON', tomlArea, true),
            el(
              'div',
              { class: 'ed-actions' },
              el('button', {
                type: 'button',
                class: 'btn btn-primary',
                'data-testid': 'settings-save-btn',
                onClick: async (/** @type {MouseEvent} */ ev) => {
                  const w = beginWorking('Validating & saving config...', /** @type {HTMLElement} */ (ev.currentTarget));
                  try {
                    const parsedCfg = JSON.parse(tomlArea.value || '{}');
                    const res = await bridge.settingsSave({
                      config: parsedCfg,
                      config_path: pathIn.value.trim() || undefined,
                    });
                    store.settings = { ...store.settings, ...res };
                    tomlArea.value = JSON.stringify(res.config || parsedCfg, null, 2);
                    configStatus.textContent = res.saved
                      ? `Saved to ${res.config_path || 'config.toml'}`
                      : `Validated (${res.config_path || 'in-memory'})`;
                    rerender();
                    w.done('Settings validated & saved', 'ok');
                  } catch (err) {
                    configStatus.textContent = `Error: ${/** @type {Error} */ (err).message}`;
                    w.fail(err);
                  }
                },
              }, icon('check', 14), el('span', null, 'Validate & Save')),
              el('button', {
                type: 'button',
                class: 'btn',
                onClick: async (/** @type {MouseEvent} */ ev) => {
                  const w = beginWorking('Reloading config...', /** @type {HTMLElement} */ (ev.currentTarget));
                  try {
                    store.settings = await bridge.settingsGet();
                    rerender();
                    w.done('Config reloaded', 'ok');
                  } catch (err) {
                    w.fail(err);
                  }
                },
              }, icon('reset', 14), el('span', null, 'Reload'))
            )
          ),

          el(
            'section',
            { class: 'ed-section' },
            el('div', { class: 'ed-section-head' }, el('h2', { class: 'ed-section-title' }, 'Library Lifecycle')),
            EdRow('Migrate Library', el('div', { class: 'grid-2' }, migTo, migTarget)),
            el('div', { class: 'ed-actions' },
              el('button', { type: 'button', class: 'btn btn-sm', 'data-testid': 'lib-migrate-dry-btn', onClick: async (/** @type {MouseEvent} */ ev) => {
                const w = beginWorking('Planning migration...', /** @type {HTMLElement} */ (ev.currentTarget));
                try {
                  const r = await bridge.libraryMigrate({ target_path: migTo.value === 'sqlite' ? migTarget.value.trim() : undefined, dry_run: true });
                  libOpOut.textContent = JSON.stringify(r);
                  w.done('Migrate dry-run ready', 'ok');
                } catch (err) { w.fail(err); }
              } }, 'Migrate Dry-Run'),
              el('button', { type: 'button', class: 'btn btn-sm', 'data-testid': 'lib-migrate-apply-btn', onClick: async (/** @type {MouseEvent} */ ev) => {
                const w = beginWorking('Migrating Library...', /** @type {HTMLElement} */ (ev.currentTarget));
                try {
                  const r = await bridge.libraryMigrate({ target_path: migTo.value === 'sqlite' ? migTarget.value.trim() : undefined, dry_run: false });
                  libOpOut.textContent = JSON.stringify(r);
                  await refreshAll();
                  w.done('Library migrated', 'ok');
                } catch (err) { w.fail(err); }
              } }, 'Apply Migrate')
            ),
            EdRow('Split Library', el('div', { class: 'grid-2' }, splitQuery, splitOut)),
            el('div', { class: 'ed-actions' },
              el('button', { type: 'button', class: 'btn btn-sm', 'data-testid': 'lib-split-dry-btn', onClick: async (/** @type {MouseEvent} */ ev) => {
                const w = beginWorking('Planning Library split...', /** @type {HTMLElement} */ (ev.currentTarget));
                try {
                  const r = await bridge.librarySplit({ target_path: splitOut.value.trim(), query: splitQuery.value.trim() || undefined, dry_run: true });
                  libOpOut.textContent = JSON.stringify(r);
                  w.done('Split dry-run ready', 'ok');
                } catch (err) { w.fail(err); }
              } }, 'Split Dry-Run'),
              el('button', { type: 'button', class: 'btn btn-sm', 'data-testid': 'lib-split-apply-btn', onClick: async (/** @type {MouseEvent} */ ev) => {
                const w = beginWorking('Splitting Library...', /** @type {HTMLElement} */ (ev.currentTarget));
                try {
                  const r = await bridge.librarySplit({ target_path: splitOut.value.trim(), query: splitQuery.value.trim() || undefined, dry_run: false });
                  libOpOut.textContent = JSON.stringify(r);
                  w.done('Library split complete', 'ok');
                } catch (err) { w.fail(err); }
              } }, 'Split Library')
            ),
            EdRow('Merge Library', mergeOther),
            el('div', { class: 'ed-actions' },
              el('button', { type: 'button', class: 'btn btn-sm', 'data-testid': 'lib-merge-dry-btn', onClick: async (/** @type {MouseEvent} */ ev) => {
                const w = beginWorking('Planning Library merge...', /** @type {HTMLElement} */ (ev.currentTarget));
                try {
                  const r = await bridge.libraryMerge({ sources: mergeOther.value.trim() ? [mergeOther.value.trim()] : [], dry_run: true });
                  libOpOut.textContent = JSON.stringify(r);
                  w.done('Merge dry-run ready', 'ok');
                } catch (err) { w.fail(err); }
              } }, 'Merge Dry-Run'),
              el('button', { type: 'button', class: 'btn btn-sm', 'data-testid': 'lib-merge-apply-btn', onClick: async (/** @type {MouseEvent} */ ev) => {
                const w = beginWorking('Merging Library...', /** @type {HTMLElement} */ (ev.currentTarget));
                try {
                  const r = await bridge.libraryMerge({ sources: mergeOther.value.trim() ? [mergeOther.value.trim()] : [], dry_run: false });
                  libOpOut.textContent = JSON.stringify(r);
                  await refreshAll();
                  w.done('Library merged', 'ok');
                } catch (err) { w.fail(err); }
              } }, 'Merge Library')
            ),
            el('div', { class: 'ed-actions' }, libOpOut)
          )
        )
      )
    )
  );
}
