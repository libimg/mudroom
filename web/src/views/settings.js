// @ts-check
import { beginWorking, el } from '../dom.js';
import { icon } from '../icons.js';

/**
 * Render the Settings View:
 * - Live TOML [io]/[library]/[watch]/[cloud]/[nas] config editor (secret-free env fields)
 * - Settings -> Library lifecycle (mirror / migrate / merge / split)
 * - Dark/Light theme + theme-color-meta sync
 * - Keyboard Shortcuts reference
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
      style: { minHeight: '240px' },
      'data-testid': 'settings-toml-editor',
    })
  );
  const pathIn = /** @type {HTMLInputElement} */ (
    el('input', { type: 'text', value: s.config_path || '', placeholder: 'Optional config.toml save path', 'data-testid': 'settings-path-input' })
  );
  const configStatus = el('div', { class: 'muted mono', 'data-testid': 'settings-status' }, `Source: ${s.source || 'defaults'}${s.config_path ? ` (${s.config_path})` : ''}`);

  // Settings -> Library lifecycle inputs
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
    ['P / U / X', 'Pick / Unflag / Reject (auto-advances in I/O -> Cull)'],
    ['0 \u2013 5', 'Set star rating 0..5'],
    ['6 \u2013 9', 'Set Red / Yellow / Green / Blue color label'],
    ['G / Space / C', 'Switch Grid / Loupe / 2-Up Compare'],
    ['\\ / J / R / F', 'Before|After / Clipping / Crop grid / Face boxes'],
    ['Q/W/E/C/H/S/A/V + Drag', 'Speed-Edit Exposure, Temp, Tint, Contrast, Highlights, Shadows, Clarity, Vibrance'],
  ];

  return el(
    'div',
    { class: 'editorial-scroll', 'data-testid': 'view-settings' },
    el('div', { class: 'editorial-page col' },
      el(
        'div',
        { class: 'grid-2' },
        el(
          'div',
          { class: 'tonal-panel col' },
          el(
            'div',
            { class: 'panel-header' },
            el('h3', { class: 'panel-title' }, 'Configuration (.mudroom.toml)'),
            el('button', {
              type: 'button',
              class: 'btn btn-sm',
              'data-testid': 'settings-theme-btn',
              onClick: () => {
                store.setTheme(store.theme === 'dark' ? 'light' : 'dark');
                rerender();
              },
            }, icon(store.theme === 'dark' ? 'moon' : 'sun', 13), el('span', null, store.theme === 'dark' ? 'Darkroom' : 'Daylight'))
          ),
          configStatus,
          el('label', { class: 'field' }, 'Config File Path (optional)', pathIn),
          el('label', { class: 'field' }, 'Secret-Free Config JSON ([io], [library], [watch], [cloud], [nas])', tomlArea),
          el(
            'div',
            { class: 'row' },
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
          'div',
          { class: 'tonal-panel col' },
          el('h3', { class: 'panel-title' }, 'Library Lifecycle'),
          el('div', { class: 'grid-2' }, el('label', { class: 'field' }, 'Migrate Mode', migTo), el('label', { class: 'field' }, 'Migrate Target Path', migTarget)),
          el('div', { class: 'row' },
            el('button', { type: 'button', class: 'btn btn-sm', 'data-testid': 'lib-migrate-dry-btn', onClick: async (/** @type {MouseEvent} */ ev) => {
              const w = beginWorking('Planning migration...', /** @type {HTMLElement} */ (ev.currentTarget));
              try {
                const r = await bridge.libraryMigrate({ target_path: migTo.value === 'sqlite' ? migTarget.value.trim() : undefined, dry_run: true });
                libOpOut.textContent = JSON.stringify(r);
                w.done('Migrate dry-run ready', 'ok');
              } catch (err) { w.fail(err); }
            } }, 'Migrate Dry-Run'),
            el('button', { type: 'button', class: 'btn btn-sm btn-primary', 'data-testid': 'lib-migrate-apply-btn', onClick: async (/** @type {MouseEvent} */ ev) => {
              const w = beginWorking('Migrating Library...', /** @type {HTMLElement} */ (ev.currentTarget));
              try {
                const r = await bridge.libraryMigrate({ target_path: migTo.value === 'sqlite' ? migTarget.value.trim() : undefined, dry_run: false });
                libOpOut.textContent = JSON.stringify(r);
                await refreshAll();
                w.done('Library migrated', 'ok');
              } catch (err) { w.fail(err); }
            } }, 'Apply Migrate')
          ),
          el('div', { class: 'section-rule' }),
          el('div', { class: 'grid-2' }, el('label', { class: 'field' }, 'Split Query', splitQuery), el('label', { class: 'field' }, 'Split Target Path', splitOut)),
          el('div', { class: 'row' },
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
          el('div', { class: 'section-rule' }),
          el('label', { class: 'field' }, 'Merge Other Library Path', mergeOther),
          el('div', { class: 'row' },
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
          libOpOut
        )
      ),
      el(
        'div',
        { class: 'tonal-panel col' },
        el('h3', { class: 'panel-title' }, 'Keyboard Shortcuts'),
        el(
          'div',
          { class: 'table-wrap' },
          el(
            'table',
            { class: 'data-table' },
            el('thead', null, el('tr', null, el('th', null, 'Shortcut'), el('th', null, 'Action'))),
            el('tbody', null, ...shortcuts.map(([k, desc]) => el('tr', null, el('td', null, el('kbd', { class: 'kbd' }, k)), el('td', null, desc))))
          )
        )
      )
    )
  );
}
