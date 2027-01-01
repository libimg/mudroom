// @ts-check
import { beginWorking, closeModal, colorLabelHex, el, openModal, plural, toast } from '../dom.js';
import { icon } from '../icons.js';
import { SegmentedBar, StatusBadge } from '../components/index.js';
import { renderCompareView, renderConflictCompareView, renderContactSheetGrid, renderLoupeDetailView } from '../loupe.js';

/** @type {string | null} */
let catalogBannerError = null;

/**
 * Render the 3-pane Catalog Workspace:
 * - Left: Tag Hierarchy Explorer (CRUD + DnD) + Collections
 * - Center: SEARCH_DSL bar + ContactSheetGrid / Loupe / Compare / Link Triage + Publish
 * - Right: Batch Asset Inspector
 * @param {{
 *   store: import('../state.js').AppStore,
 *   bridge: import('../bridge.js').TransportBridge,
 *   refreshCatalog: () => Promise<void>,
 *   rerender: () => void,
 *   onOpenEdit: (assetId: string) => void,
 * }} ctx
 * @returns {HTMLElement}
 */
export function renderCatalogView(ctx) {
  const { store, bridge, refreshCatalog, rerender, onOpenEdit } = ctx;
  const assets = store.assets || [];
  const selectedIds = store.getSelectedAssetIds();
  const active = assets.find((a) => a.asset_id === store.activeAssetId) || assets[0] || null;
  if (active && !store.activeAssetId) store.activeAssetId = active.asset_id;

  /** @param {string} [qOverride] */
  const runSearch = async (qOverride) => {
    const q = qOverride !== undefined ? qOverride : store.searchQuery;
    store.searchQuery = q;
    try {
      const res = await bridge.catalogSearch({
        catalog_path: store.libraryPath || '',
        query: q,
        tag: store.selectedTag || undefined,
        collection: store.selectedCollection || undefined,
        limit: 200,
      });
      store.assets = res.hits || [];
      if (res.facets) store.facets = res.facets;
      rerender();
    } catch (err) {
      toast(/** @type {Error} */ (err).message, 'err');
    }
  };

  // --- LEFT PANE: Tag Hierarchy Explorer + Collections ---
  const renderTagNode = (/** @type {any} */ node, /** @type {number} */ depth) => {
    const isSel = store.selectedTag === node.path;
    const row = el(
      'div',
      {
        class: `tree-row ${isSel ? 'selected' : ''}`,
        style: { paddingLeft: `${6 + depth * 12}px` },
        draggable: true,
        'data-testid': `tag-node-${node.path}`,
        onClick: () => {
          store.selectedTag = isSel ? '' : node.path;
          runSearch();
        },
        onDragStart: (/** @type {DragEvent} */ e) => {
          e.dataTransfer?.setData('application/x-mudroom-drag', JSON.stringify({ type: 'tag', path: node.path }));
          e.dataTransfer?.setData('text/plain', node.path);
        },
        onDragOver: (/** @type {DragEvent} */ e) => {
          e.preventDefault();
          row.classList.add('drop-ok');
        },
        onDragLeave: () => {
          row.classList.remove('drop-ok');
        },
        onDrop: async (/** @type {DragEvent} */ e) => {
          e.preventDefault();
          row.classList.remove('drop-ok');
          const raw = e.dataTransfer?.getData('application/x-mudroom-drag');
          if (!raw) return;
          try {
            const payload = JSON.parse(raw);
            if (payload.type === 'assets' && Array.isArray(payload.asset_ids)) {
              await bridge.catalogAddTag({ asset_ids: payload.asset_ids, tag: node.path });
              await refreshCatalog();
              rerender();
              toast(`Tagged ${plural(payload.asset_ids.length, 'photo')} with "${node.label}"`, 'ok');
            } else if (payload.type === 'tag' && payload.path) {
              await bridge.catalogReparentTag({ from_tag: payload.path, new_parent: node.path });
              await refreshCatalog();
              rerender();
              toast(`Moved "${payload.path}" under "${node.path}"`, 'ok');
            }
          } catch (err) {
            catalogBannerError = /** @type {Error} */ (err).message;
            toast(catalogBannerError, 'err');
            rerender();
          }
        },
      },
      el('span', { class: 'row', style: { gap: '6px', minWidth: '0', flexWrap: 'nowrap' } },
        icon('tag', 12),
        el('span', { class: 'truncate' }, node.label || node.path)
      ),
      el(
        'span',
        { class: 'row', style: { gap: '4px', flexShrink: '0' } },
        node.auto_pending_count > 0 ? el('span', { class: 'status-chip status-warn' }, `${node.auto_pending_count} auto`) : null,
        el('span', { class: 'muted num' }, String(node.subtree_count ?? node.direct_count ?? 0))
      )
    );
    const out = [row];
    for (const child of node.children || []) out.push(...renderTagNode(child, depth + 1));
    return out;
  };

  const openTagCrudModal = () => {
    const srcTag = /** @type {HTMLInputElement} */ (el('input', { type: 'text', value: store.selectedTag || '', placeholder: 'Place|Japan' }));
    const argInput = /** @type {HTMLInputElement} */ (el('input', { type: 'text', placeholder: 'New leaf / new parent / target tag' }));
    const collMode = /** @type {HTMLSelectElement} */ (
      el('select', null, el('option', { value: 'error' }, 'Error on collision'), el('option', { value: 'merge' }, 'Merge on collision'))
    );
    openModal({
      title: 'Tag Hierarchy Operations',
      testId: 'tag-crud-modal',
      body: el(
        'div',
        { class: 'col' },
        el('label', { class: 'field' }, 'Source Tag Path', srcTag),
        el('label', { class: 'field' }, 'Target / New Leaf / New Parent (blank = root)', argInput),
        el('label', { class: 'field' }, 'Collision Policy', collMode),
        el(
          'div',
          { class: 'row' },
          el('button', {
            type: 'button',
            class: 'btn btn-sm btn-primary',
            'data-testid': 'tag-create-apply-btn',
            onClick: async () => {
              try {
                if (!selectedIds.length) throw new Error('Select at least 1 asset to assign a new tag');
                await bridge.catalogAddTag({ asset_ids: selectedIds, tag: srcTag.value.trim() });
                await refreshCatalog();
                closeModal();
                toast('Tag created & applied', 'ok');
              } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
            },
          }, '+ Create & Tag Selected'),
          el('button', {
            type: 'button',
            class: 'btn btn-sm',
            'data-testid': 'tag-rename-btn',
            onClick: async () => {
              try {
                await bridge.catalogRenameTag({ from_tag: srcTag.value.trim(), to_tag: argInput.value.trim() });
                await refreshCatalog();
                closeModal();
                toast('Tag renamed', 'ok');
              } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
            },
          }, 'Rename'),
          el('button', {
            type: 'button',
            class: 'btn btn-sm',
            'data-testid': 'tag-reparent-btn',
            onClick: async () => {
              try {
                await bridge.catalogReparentTag({
                  from_tag: srcTag.value.trim(),
                  new_parent: argInput.value.trim() || null,
                });
                await refreshCatalog();
                closeModal();
                toast('Tag reparented', 'ok');
              } catch (err) {
                catalogBannerError = /** @type {Error} */ (err).message;
                toast(catalogBannerError, 'err');
                rerender();
              }
            },
          }, 'Reparent'),
          el('button', {
            type: 'button',
            class: 'btn btn-sm',
            'data-testid': 'tag-merge-btn',
            onClick: async () => {
              try {
                await bridge.catalogMergeTag({ from_tag: srcTag.value.trim(), to_tag: argInput.value.trim() });
                await refreshCatalog();
                closeModal();
                toast('Tags merged', 'ok');
              } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
            },
          }, 'Merge'),
          el('button', {
            type: 'button',
            class: 'btn btn-sm btn-danger',
            'data-testid': 'tag-delete-btn',
            onClick: async () => {
              try {
                await bridge.catalogDeleteTag({ tag: srcTag.value.trim(), recursive: true });
                if (store.selectedTag === srcTag.value.trim()) store.selectedTag = '';
                await refreshCatalog();
                closeModal();
                toast('Tag deleted', 'ok');
              } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
            },
          }, 'Delete')
        )
      ),
    });
  };

  const tagExplorerCard = el(
    'div',
    { class: 'rail-section col', 'data-testid': 'tag-explorer-card' },
    el(
      'div',
      { class: 'rail-header' },
      el('span', { class: 'rail-title' }, 'Tags'),
      el('div', { class: 'row', style: { gap: '4px' } },
        store.selectedTag ? el('button', { type: 'button', class: 'btn btn-xs btn-ghost', onClick: () => { store.selectedTag = ''; runSearch(); } }, 'Clear') : null,
        el('button', { type: 'button', class: 'btn btn-xs btn-ghost', 'data-testid': 'tag-crud-open-btn', title: 'Manage tag tree', onClick: openTagCrudModal }, icon('edit', 12), el('span', null, 'Edit'))
      )
    ),
    el(
      'div',
      { class: 'tree-list' },
      ...(store.tagTree || []).flatMap((n) => renderTagNode(n, 0)),
      !(store.tagTree || []).length ? el('div', { class: 'muted', style: { fontSize: '12px' } }, 'No tags yet.') : null
    )
  );

  const openNewCollectionModal = (/** @type {'static' | 'smart' | 'container'} */ defaultType, /** @type {string} */ defaultQuery = '') => {
    const colName = /** @type {HTMLInputElement} */ (el('input', { type: 'text', placeholder: 'Portfolio 2026', 'data-testid': 'collection-name-input' }));
    const colType = /** @type {HTMLSelectElement} */ (
      el(
        'select',
        { 'data-testid': 'collection-type-select' },
        el('option', { value: 'static', selected: defaultType === 'static' }, 'Static Album'),
        el('option', { value: 'smart', selected: defaultType === 'smart' }, 'Smart Collection'),
        el('option', { value: 'container', selected: defaultType === 'container' }, 'Container Set')
      )
    );
    const colQuery = /** @type {HTMLInputElement} */ (el('input', { type: 'text', value: defaultQuery, placeholder: 'rating:>=4 flag:pick', 'data-testid': 'collection-query-input' }));
    openModal({
      title: 'Create Collection',
      testId: 'collection-create-modal',
      body: el(
        'div',
        { class: 'col' },
        el('label', { class: 'field' }, 'Name', colName),
        el('label', { class: 'field' }, 'Kind', colType),
        el('label', { class: 'field' }, 'Smart Query (when Smart)', colQuery),
        el(
          'button',
          {
            type: 'button',
            class: 'btn btn-primary',
            'data-testid': 'collection-save-btn',
            onClick: async () => {
              try {
                const t = colType.value;
                await bridge.upsertCollection({
                  name: colName.value.trim(),
                  role: t === 'smart' ? 'smart_album' : t === 'container' ? 'folder' : 'album',
                  smart_query: t === 'smart' ? (colQuery.value.trim() || '*') : undefined,
                });
                await refreshCatalog();
                closeModal();
                toast('Collection created', 'ok');
              } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
            },
          },
          'Save Collection'
        )
      ),
    });
  };

  const collectionsCard = el(
    'div',
    {
      class: 'rail-section col',
      'data-testid': 'collections-card',
      onDragOver: (/** @type {DragEvent} */ e) => e.preventDefault(),
      onDrop: async (/** @type {DragEvent} */ e) => {
        e.preventDefault();
        const raw = e.dataTransfer?.getData('application/x-mudroom-drag');
        if (!raw) return;
        try {
          const payload = JSON.parse(raw);
          if (payload.type === 'tag' && payload.path) {
            openNewCollectionModal('smart', `tag:${payload.path}|*`);
          }
        } catch {
          // Ignore.
        }
      },
    },
    el(
      'div',
      { class: 'rail-header' },
      el('span', { class: 'rail-title' }, 'Collections'),
      el('button', { type: 'button', class: 'btn btn-xs btn-ghost', 'data-testid': 'collection-new-btn', title: 'New collection', onClick: () => openNewCollectionModal('static') }, icon('plus', 12), el('span', null, 'New'))
    ),
    el(
      'div',
      { class: 'tree-list' },
      ...(store.collections || []).map((c) => {
        const isSel = store.selectedCollection === c.name || store.selectedCollection === c.id;
        return el(
          'div',
          {
            class: `tree-row ${isSel ? 'selected' : ''}`,
            'data-testid': `collection-row-${c.id}`,
            onClick: () => {
              store.selectedCollection = isSel ? '' : c.name;
              runSearch();
            },
            onDragOver: (/** @type {DragEvent} */ e) => e.preventDefault(),
            onDrop: async (/** @type {DragEvent} */ e) => {
              e.preventDefault();
              e.stopPropagation();
              const k = typeof c.kind === 'string' ? c.kind : c.kind?.type;
              if (k === 'smart') {
                toast('Smart Collections update automatically from their filter query', 'warn');
                return;
              }
              const raw = e.dataTransfer?.getData('application/x-mudroom-drag');
              if (!raw) return;
              try {
                const payload = JSON.parse(raw);
                if (payload.type === 'assets' && Array.isArray(payload.asset_ids)) {
                  await bridge.mutateCollectionItems({ action: 'add_items', id: c.id, asset_ids: payload.asset_ids });
                  await refreshCatalog();
                  rerender();
                  toast(`Added ${plural(payload.asset_ids.length, 'photo')} to "${c.name}"`, 'ok');
                }
              } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
            },
          },
          el('span', { class: 'row', style: { gap: '6px', minWidth: '0', flexWrap: 'nowrap' } },
            icon('folder', 12),
            el('span', { class: 'truncate' }, `${c.name}`)
          ),
          el(
            'span',
            { class: 'row', style: { gap: '4px', flexShrink: '0' } },
            el('span', { class: 'muted num' }, String(c.asset_count ?? 0)),
            el(
              'button',
              {
                type: 'button',
                class: 'btn btn-ghost btn-xs',
                'aria-label': `Delete ${c.name}`,
                onClick: async (/** @type {MouseEvent} */ ev) => {
                  ev.stopPropagation();
                  await bridge.deleteCollection(c.id);
                  if (store.selectedCollection === c.name) store.selectedCollection = '';
                  await refreshCatalog();
                },
              },
              icon('x', 11)
            )
          )
        );
      }),
      !(store.collections || []).length ? el('div', { class: 'muted', style: { fontSize: '12px' } }, 'Drop tag or click + New.') : null
    )
  );

  const openSaveViewModal = () => {
    const viewNameIn = /** @type {HTMLInputElement} */ (
      el('input', { type: 'text', placeholder: 'e.g. Selects 4+', 'data-testid': 'saved-view-name-input' })
    );
    openModal({
      title: 'Save Synced View',
      testId: 'saved-view-modal',
      body: el(
        'div',
        { class: 'col' },
        el('label', { class: 'field' }, 'View Name', viewNameIn),
        el('div', { class: 'muted mono', style: { fontSize: '11px' } }, `Query: "${store.searchQuery || '*'}"${store.selectedTag ? ` · tag:${store.selectedTag}` : ''}${store.selectedCollection ? ` · col:${store.selectedCollection}` : ''}`),
        el('button', {
          type: 'button',
          class: 'btn btn-primary',
          'data-testid': 'saved-view-save-btn',
          onClick: async () => {
            try {
              const name = viewNameIn.value.trim();
              if (!name) throw new Error('View name is required');
              const slug = (name.toLowerCase().replace(/[^a-z0-9._-]+/g, '-').replace(/\.{2,}/g, '-').replace(/^-+|-+$/g, '').slice(0, 128)) || `view-${Date.now()}`;
              await bridge.upsertWorkspaceDoc('catalog', slug, {
                schema_version: 1,
                payload: {
                  name,
                  query: store.searchQuery || '',
                  tag: store.selectedTag || '',
                  collection: store.selectedCollection || '',
                  surface: store.catalogSurface || 'grid',
                },
              });
              await refreshCatalog();
              closeModal();
              rerender();
              toast(`Saved view "${name}"`, 'ok');
            } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
          },
        }, 'Save View')
      ),
    });
  };

  const catalogSavedDocs = (store.workspaceDocs || []).filter((d) => d.namespace === 'catalog');
  const savedViewsCard = el(
    'div',
    { class: 'rail-section col', 'data-testid': 'saved-views-card' },
    el(
      'div',
      { class: 'rail-header' },
      el('span', { class: 'rail-title' }, 'Saved Views'),
      el('button', { type: 'button', class: 'btn btn-xs btn-ghost', 'data-testid': 'saved-view-add-btn', title: 'Save current search & filters as a synced view', onClick: openSaveViewModal }, icon('plus', 12), el('span', null, 'Save'))
    ),
    el(
      'div',
      { class: 'tree-list' },
      ...catalogSavedDocs.map((doc) => {
        const p = doc.payload || {};
        const label = p.name || doc.doc_id;
        return el(
          'div',
          {
            class: 'tree-row',
            'data-testid': `saved-view-row-${doc.doc_id}`,
            onClick: () => {
              store.searchQuery = p.query || '';
              store.selectedTag = p.tag || '';
              store.selectedCollection = p.collection || '';
              if (p.surface) store.catalogSurface = p.surface;
              runSearch(store.searchQuery);
            },
          },
          el('span', { class: 'row', style: { gap: '6px', minWidth: '0', flexWrap: 'nowrap' } },
            icon('search', 12),
            el('span', { class: 'truncate' }, label)
          ),
          el('button', {
            type: 'button',
            class: 'btn btn-ghost btn-xs',
            'data-testid': `saved-view-del-${doc.doc_id}`,
            'aria-label': `Delete view ${label}`,
            onClick: async (/** @type {MouseEvent} */ ev) => {
              ev.stopPropagation();
              try {
                await bridge.deleteWorkspaceDoc('catalog', doc.doc_id);
                await refreshCatalog();
                rerender();
              } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
            },
          }, icon('x', 11))
        );
      }),
      !catalogSavedDocs.length ? el('div', { class: 'muted', style: { fontSize: '12px' } }, 'Click + Save to sync a view.') : null
    )
  );

  const leftPane = el('aside', { class: 'catalog-sidebar studio-rail studio-rail-start' }, tagExplorerCard, collectionsCard, savedViewsCard);

  // --- CENTER PANE: Search + Surface + Publish ---
  const searchInput = /** @type {HTMLInputElement} */ (
    el('input', {
      type: 'search',
      value: store.searchQuery,
      placeholder: 'Search photos (e.g. rating:>=4 flag:pick tag:Japan)',
      'data-testid': 'catalog-search-input',
      onKeyDown: (/** @type {KeyboardEvent} */ e) => {
        if (e.key === 'Enter') runSearch(searchInput.value);
      },
    })
  );

  const openPublishModal = () => {
    const destInput = /** @type {HTMLInputElement} */ (
      el('input', { type: 'text', placeholder: 'file:///tmp/published or applephotos://Album', 'data-testid': 'publish-dest-input' })
    );
    const offlineSel = /** @type {HTMLSelectElement} */ (
      el(
        'select',
        { 'data-testid': 'publish-offline-select' },
        el('option', { value: 'skip_offline' }, 'Skip Offline'),
        el('option', { value: 'use_proxy_if_available' }, 'Use SmartProxy2048 if Offline'),
        el('option', { value: 'fail_if_any_offline' }, 'Fail if Any Offline')
      )
    );
    const summaryEl = el('div', { class: 'muted mono', 'data-testid': 'publish-summary' });
    const runPub = async (/** @type {boolean} */ dryRun, /** @type {HTMLElement | null} */ btn = null) => {
      const w = beginWorking(dryRun ? 'Computing publish plan...' : 'Publishing assets...', btn);
      try {
        const rawDest = destInput.value.trim();
        const res = await bridge.publishCatalog({
          asset_ids: selectedIds.length ? selectedIds : undefined,
          query: !selectedIds.length && store.searchQuery ? store.searchQuery : undefined,
          destination_uri: rawDest.startsWith('/') ? `file://${rawDest}` : rawDest,
          offline_policy: offlineSel.value === 'use_proxy_if_available' ? 'use_proxy' : offlineSel.value === 'fail_if_any_offline' ? 'fail' : 'skip',
          dry_run: dryRun,
        });
        if (dryRun && res.plan) {
          const s = res.plan.summary;
          summaryEl.textContent = `Plan: new=${s.new_count}, modified=${s.modified_count}, unchanged=${s.unchanged_count}, offline_blocked=${s.offline_blocked_count}, removed=${s.removed_count}`;
          w.done('Publish plan ready', 'ok');
        } else if (res.report) {
          summaryEl.textContent = `Published=${res.report.published}, skipped_unchanged=${res.report.skipped_unchanged}, skipped_offline=${res.report.skipped_offline}`;
          w.done(`Published ${plural(res.report.published, 'item')}`, 'ok');
        } else {
          w.done('Publish complete', 'ok');
        }
      } catch (err) {
        w.fail(err);
      }
    };

    openModal({
      title: `Publish Selection (${selectedIds.length || assets.length} assets)`,
      testId: 'publish-modal',
      body: el(
        'div',
        { class: 'col' },
        el('label', { class: 'field' }, 'Destination URI', destInput),
        el('label', { class: 'field' }, 'Offline Policy', offlineSel),
        el(
          'div',
          { class: 'row' },
          el('button', { type: 'button', class: 'btn', 'data-testid': 'publish-dry-run-btn', onClick: (/** @type {MouseEvent} */ ev) => runPub(true, /** @type {HTMLElement} */ (ev.currentTarget)) }, 'Dry-Run Diff'),
          el('button', { type: 'button', class: 'btn btn-primary', 'data-testid': 'publish-execute-btn', onClick: (/** @type {MouseEvent} */ ev) => runPub(false, /** @type {HTMLElement} */ (ev.currentTarget)) }, 'Execute Publish')
        ),
        summaryEl
      ),
    });
  };

  const pendingLinks = (store.links || []).filter((l) => l.status === 'pending');

  const pendingConflicts = store.conflicts || [];
  const conflictTabItems = [
    { id: 'grid', label: 'Grid', icon: 'grid', testId: 'catalog-grid-tab-btn' },
    { id: 'loupe', label: 'Loupe', icon: 'eye' },
    { id: 'compare', label: 'Compare', icon: 'compare' },
    { id: 'links', label: `Links (${pendingLinks.length})`, icon: 'link', num: true, testId: 'catalog-links-tab-btn' },
    ...(pendingConflicts.length > 0
      ? [{ id: 'conflicts', label: `Conflicts (${pendingConflicts.length})`, icon: 'alert', num: true, testId: 'catalog-conflicts-tab-btn' }]
      : []),
  ];

  const isMobile = store.breakpoint === 'mobile';
  const filterBtn = isMobile
    ? el('button', {
        type: 'button',
        class: 'sf-btn',
        'aria-label': 'Jump to tags and collections',
        title: 'Tags & Collections',
        'data-testid': 'catalog-filters-btn',
        onClick: () => document.querySelector('.catalog-sidebar')?.scrollIntoView({ behavior: 'smooth', block: 'start' }),
      }, icon('tag', 13))
    : null;
  const searchField = el(
    'div',
    { class: 'search-field', style: isMobile ? undefined : { flex: '1 1 200px', minWidth: '0' } },
    icon('search', 14),
    searchInput,
    filterBtn
  );
  const searchBtn = el('button', { type: 'button', class: 'btn btn-sm', 'data-testid': 'catalog-search-btn', onClick: () => runSearch(searchInput.value) }, 'Search');
  const smartBtn = el('button', { type: 'button', class: 'btn btn-sm btn-ghost', 'data-testid': 'smart-collection-1click-btn', title: 'Save search as Smart Collection', onClick: () => openNewCollectionModal('smart', searchInput.value.trim() || '*') }, icon('sparkles', 13), el('span', null, 'Smart'));
  const publishBtn = el('button', { type: 'button', class: 'btn btn-sm', 'data-testid': 'catalog-publish-btn', title: 'Export / Publish selection', onClick: openPublishModal }, icon('upload', 13), el('span', null, 'Publish'));
  const countLabel = el('span', { class: 'muted num', style: { fontSize: '11.5px', whiteSpace: 'nowrap' } }, `${plural(assets.length, 'photo')} · ${selectedIds.length} selected`);
  const modeTabs = SegmentedBar({
    full: isMobile,
    role: 'tablist',
    ariaLabel: 'Library view mode',
    value: store.catalogSurface,
    items: conflictTabItems,
    onSelect: async (id) => {
      store.catalogSurface = /** @type {any} */ (id);
      if (id === 'links') {
        try {
          const res = await bridge.listLinks();
          store.links = res.suggestions || res.links || [];
        } catch {
          // Keep existing links.
        }
      } else if (id === 'conflicts') {
        store.activeConflictAssetId = null;
        store.activeConflictIdx = 0;
      }
      rerender();
    },
  });

  const searchBar = isMobile
    ? el(
        'div',
        { class: 'stage-bar col' },
        el('div', { class: 'cat-sr' }, searchField, searchBtn),
        el('div', { class: 'cat-mr' }, countLabel, el('div', { class: 'cat-ma' }, smartBtn, publishBtn)),
        el('div', { class: 'cat-tr', 'data-tabs': String(conflictTabItems.length) }, modeTabs)
      )
    : el(
        'div',
        { class: 'stage-bar col' },
        el('div', { class: 'row', style: { gap: '6px' } }, searchField, searchBtn, smartBtn, publishBtn),
        el('div', { class: 'row-between' }, countLabel, modeTabs)
      );

  if (store.activeConflictAssetId && pendingConflicts.length > 0) {
    const matchIdx = pendingConflicts.findIndex((c) => c.asset_id === store.activeConflictAssetId);
    if (matchIdx >= 0) store.activeConflictIdx = matchIdx;
    store.activeConflictAssetId = null;
  }
  const resolvedConflictIdx = pendingConflicts.length > 0
    ? Math.max(0, Math.min(store.activeConflictIdx || 0, pendingConflicts.length - 1))
    : 0;
  const activeConflict = pendingConflicts[resolvedConflictIdx] || null;
  const winBid = activeConflict?.winning_batch_id || null;
  const confBid = activeConflict?.conflict_batch_id || null;
  const batchConflicts = (winBid || confBid)
    ? pendingConflicts.filter((c) =>
        (winBid && (c.winning_batch_id === winBid || c.conflict_batch_id === winBid)) ||
        (confBid && (c.winning_batch_id === confBid || c.conflict_batch_id === confBid))
      )
    : [];

  let centerSurface;
  if (store.catalogSurface === 'loupe' && active) {
    const detail = store.assetDetails[active.asset_id];
    centerSurface = renderLoupeDetailView({
      asset: active,
      bridge,
      zoomMode: store.loupeZoom,
      pan: store.loupePan,
      faceRegions: detail?.face_regions || [],
      onZoomChange: (z) => {
        store.loupeZoom = z;
        if (z === 'fit') store.loupePan = { x: 0, y: 0 };
        rerender();
      },
      onPanChange: (p) => {
        store.loupePan = p;
      },
      onClose: () => { store.catalogSurface = 'grid'; rerender(); },
    });
  } else if (store.catalogSurface === 'conflicts') {
    if (activeConflict) {
      const targetAsset = assets.find((a) => a.asset_id === activeConflict.asset_id) || null;
      centerSurface = renderConflictCompareView({
        conflict: activeConflict,
        asset: targetAsset,
        index: resolvedConflictIdx,
        total: pendingConflicts.length,
        batchConflicts,
        bridge,
        onStep: (delta) => {
          const nextIdx = Math.max(0, Math.min(pendingConflicts.length - 1, resolvedConflictIdx + delta));
          store.activeConflictIdx = nextIdx;
          store.activeConflictAssetId = null;
          rerender();
        },
        onResolved: async () => {
          store.activeConflictAssetId = null;
          await refreshCatalog();
          const remaining = (store.conflicts || []).length;
          if (!remaining) {
            store.activeConflictIdx = 0;
            store.catalogSurface = 'grid';
          } else if (store.activeConflictIdx >= remaining) {
            store.activeConflictIdx = remaining - 1;
          }
          rerender();
        },
        onClose: () => { store.activeConflictAssetId = null; store.catalogSurface = 'grid'; rerender(); },
      });
    } else {
      centerSurface = el('div', { class: 'empty-state muted' }, 'No pending edit conflicts.');
    }
  } else if (store.catalogSurface === 'compare') {
    const sel = selectedIds.map((id) => assets.find((a) => a.asset_id === id)).filter(Boolean);
    centerSurface = renderCompareView({
      leftAsset: sel[0] || assets[0] || null,
      rightAsset: sel[1] || assets[1] || null,
      bridge,
      onClose: () => { store.catalogSurface = 'grid'; rerender(); },
    });
  } else if (store.catalogSurface === 'links') {
    const list = store.links || [];
    centerSurface = el(
      'div',
      { class: 'col', 'data-testid': 'catalog-links-panel' },
      ...(list.length
        ? list.map((s) =>
            el(
              'div',
              { class: 'tonal-panel col', 'data-testid': `link-suggestion-${s.id}` },
              el('div', { class: 'row-between' }, el('strong', null, `${s.action} (${Math.round((s.confidence || 0) * 100)}%)`), StatusBadge({ text: s.status, tone: 'muted' })),
              el('div', { class: 'muted' }, s.rationale || ''),
              renderCompareView({
                leftAsset: { asset_id: s.target_asset_id, primary_filename: String(s.target_asset_id).slice(0, 12) },
                rightAsset: { asset_id: s.incoming_asset_id, primary_filename: s.incoming_location?.rel_path || String(s.incoming_asset_id).slice(0, 12) },
                bridge,
                leftLabel: 'Existing Target',
                rightLabel: 'Incoming Candidate',
              }),
              s.status === 'pending'
                ? el(
                    'div',
                    { class: 'row' },
                    el('button', { type: 'button', class: 'btn btn-sm btn-primary', 'data-testid': `link-confirm-${s.id}`, onClick: async () => { await bridge.resolveLink(s.id, true); const r = await bridge.listLinks(); store.links = r.suggestions || r.links || []; await refreshCatalog(); toast('Link confirmed', 'ok'); } }, 'Confirm Link'),
                    el('button', { type: 'button', class: 'btn btn-sm btn-danger', 'data-testid': `link-reject-${s.id}`, onClick: async () => { await bridge.resolveLink(s.id, false); const r = await bridge.listLinks(); store.links = r.suggestions || r.links || []; rerender(); toast('Link rejected', 'ok'); } }, 'Reject')
                  )
                : null
            )
          )
        : [el('div', { class: 'empty-state muted' }, 'No pending link suggestions.')])
    );
  } else {
    centerSurface = renderContactSheetGrid({
      assets,
      store,
      bridge,
      hostMode: 'catalog',
      onOpenLoupe: () => { store.catalogSurface = 'loupe'; rerender(); },
      onDropTag: async (tagPath, targetIds) => {
        try {
          await bridge.catalogAddTag({ asset_ids: targetIds, tag: tagPath });
          await refreshCatalog();
          toast(`Tagged ${plural(targetIds.length, 'asset')}`, 'ok');
        } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
      },
      onSelectionChange: () => rerender(),
    });
  }

  const bannerNode = catalogBannerError
    ? el(
        'div',
        { class: 'inline-banner row-between', style: { borderColor: 'var(--err)', color: 'var(--err)' }, 'data-testid': 'catalog-error-banner' },
        el('span', null, catalogBannerError),
        el('button', { type: 'button', class: 'btn btn-xs', onClick: () => { catalogBannerError = null; rerender(); } }, 'Dismiss')
      )
    : null;

  const conflictBanner = pendingConflicts.length > 0 && store.catalogSurface !== 'conflicts'
    ? el(
        'div',
        { class: 'inline-banner row-between', style: { borderColor: 'var(--warn)' }, 'data-testid': 'catalog-conflict-banner' },
        el('span', null, `${plural(pendingConflicts.length, 'edit conflict')} waiting for calm review`),
        el('button', {
          type: 'button',
          class: 'btn btn-xs',
          'data-testid': 'conflict-review-btn',
          onClick: () => {
            store.activeConflictAssetId = pendingConflicts[0].asset_id;
            store.activeConflictIdx = 0;
            store.catalogSurface = 'conflicts';
            rerender();
          },
        }, 'Review in Compare')
      )
    : null;

  const centerPane = el('section', { class: 'catalog-center studio-stage' }, searchBar, bannerNode, conflictBanner, el('div', { class: 'stage-scroll' }, centerSurface));

  // --- RIGHT PANE: Batch Asset Inspector ---
  const mutateSelection = async (/** @type {Record<string, any>} */ body) => {
    if (!selectedIds.length) return;
    const snap = store.applyOptimisticAssetPatch(selectedIds, body);
    rerender();
    try {
      if (body.add_tags?.length) {
        for (const tag of body.add_tags) await bridge.catalogAddTag({ asset_ids: selectedIds, tag });
      } else if (body.remove_tags?.length) {
        for (const tag of body.remove_tags) await bridge.catalogRemoveTag({ asset_ids: selectedIds, tag });
      } else if (body.add_collections?.length) {
        for (const id of body.add_collections) await bridge.mutateCollectionItems({ action: 'add_items', id, asset_ids: selectedIds });
      } else {
        await bridge.catalogRateFlagLabel({ asset_ids: selectedIds, ...body });
      }
      await refreshCatalog();
      rerender();
    } catch (err) {
      store.restoreAssetsSnapshot(snap);
      rerender();
      toast(/** @type {Error} */ (err).message, 'err');
    }
  };

  const addTagInput = /** @type {HTMLInputElement} */ (el('input', { type: 'text', placeholder: 'Add tag (Place|Kyoto)', 'data-testid': 'inspector-tag-input' }));
  const colAssignSel = /** @type {HTMLSelectElement} */ (
    el('select', { 'data-testid': 'inspector-collection-select' }, ...(store.collections || []).map((c) => el('option', { value: c.id }, c.name)))
  );

  const rightPane = el(
    'aside',
    { class: 'catalog-inspector studio-rail studio-rail-end', 'data-testid': 'catalog-inspector' },
    el(
      'div',
      { class: 'rail-section col' },
      el('div', { class: 'rail-header' }, el('span', { class: 'rail-title num' }, `Inspector (${selectedIds.length})`), active ? el('button', { type: 'button', class: 'btn btn-xs btn-primary', 'data-testid': 'inspector-open-edit-btn', onClick: () => onOpenEdit(active.asset_id) }, icon('edit', 12), el('span', null, 'Edit')) : null),
      active
        ? el(
            'div',
            { class: 'col insp-grid', style: { gap: '12px' } },
            el('div', { class: 'col', style: { gap: '2px' } },
              el('div', { class: 'truncate', style: { fontWeight: '600', fontSize: '13px' } }, active.primary_filename || active.short_id),
              el('div', { class: 'muted mono', style: { fontSize: '11px' } }, [active.camera_make, active.camera_model, active.lens].filter(Boolean).join(' · ') || 'No camera EXIF'),
              el('div', { class: 'row', style: { gap: '4px', marginTop: '4px' }, 'data-testid': 'inspector-replica-status' },
                StatusBadge({
                  text: active.has_known_original
                    ? `Original Known (${active.distinct_non_dead_copies ?? 1}/${active.min_copies ?? 1})`
                    : 'No Known Original',
                  tone: active.has_known_original && (active.distinct_non_dead_copies ?? 1) >= (active.min_copies ?? 1) ? 'ok' : 'warn',
                }),
                StatusBadge({
                  text: active.is_reachable_here ? 'Reachable' : 'Remote / Offline',
                  tone: active.is_reachable_here ? 'ok' : 'muted',
                })
              ),
              (active.variant_conflicts || []).length > 0
                ? el('button', {
                    type: 'button',
                    class: 'btn btn-xs',
                    style: { marginTop: '4px', alignSelf: 'flex-start' },
                    'data-testid': 'inspector-resolve-conflict-btn',
                    onClick: () => {
                      store.activeConflictAssetId = active.asset_id;
                      store.activeConflictIdx = 0;
                      store.catalogSurface = 'conflicts';
                      rerender();
                    },
                  }, `Resolve ${plural(active.variant_conflicts.length, 'Edit Conflict')}`)
                : null
            ),
            el('div', { class: 'inspector-field' },
              el('span', { class: 'field-label' }, 'Rating'),
              el(
                'div',
                { class: 'star-strip', role: 'group', 'aria-label': 'Star rating' },
                el(
                  'button',
                  {
                    type: 'button',
                    class: `star-clear ${(active.rating || 0) === 0 ? 'is-active' : ''}`,
                    title: 'Clear rating (0)',
                    'aria-label': 'Clear rating',
                    'data-testid': 'inspector-rating-0',
                    onClick: () => mutateSelection({ rating: 0 }),
                  },
                  icon('ban', 12)
                ),
                ...[1, 2, 3, 4, 5].map((r) =>
                  el(
                    'button',
                    {
                      type: 'button',
                      class: `star-btn ${(active.rating || 0) >= r ? 'is-filled' : ''}`,
                      title: `${r} star${r > 1 ? 's' : ''} (${r})`,
                      'aria-label': `${r} star`,
                      'data-testid': `inspector-rating-${r}`,
                      onClick: () => mutateSelection({ rating: r }),
                    },
                    icon('star', 16, { filled: (active.rating || 0) >= r })
                  )
                )
              )
            ),
            el('div', { class: 'inspector-field' },
              el('span', { class: 'field-label' }, 'Flag'),
              SegmentedBar({
                full: true,
                role: 'group',
                ariaLabel: 'Pick flag',
                value: active.flag === 'pick' ? 'pick' : active.flag === 'reject' ? 'reject' : 'unflagged',
                items: [
                  { id: 'pick', label: 'Pick', icon: 'check', testId: 'inspector-flag-pick' },
                  { id: 'unflagged', label: 'Unflag', icon: 'flag', testId: 'inspector-flag-unflagged' },
                  { id: 'reject', label: 'Reject', icon: 'ban', danger: true, testId: 'inspector-flag-reject' },
                ],
                onSelect: (flag) => mutateSelection({ flag }),
              })
            ),
            el('div', { class: 'inspector-field' },
              el('span', { class: 'field-label' }, 'Color Label'),
              el(
                'div',
                { class: 'swatch-strip', role: 'group', 'aria-label': 'Color label' },
                ...['red', 'yellow', 'green', 'blue', 'purple'].map((lbl) =>
                  el('button', {
                    type: 'button',
                    class: `swatch-btn ${active.color_label === lbl ? 'is-active' : ''}`,
                    title: lbl,
                    'aria-label': lbl,
                    'aria-pressed': active.color_label === lbl ? 'true' : 'false',
                    'data-testid': `inspector-color-${lbl}`,
                    style: { background: colorLabelHex(lbl) },
                    onClick: () => mutateSelection({ color_label: active.color_label === lbl ? null : lbl }),
                  })
                )
              )
            ),
            el('div', { class: 'section-rule' }),
            el('div', { class: 'inspector-field' },
              el('span', { class: 'field-label' }, 'Tags'),
              (active.tags || []).length
                ? el(
                    'div',
                    { class: 'row', style: { gap: '4px' } },
                    ...(active.tags || []).map((/** @type {string} */ t) =>
                      el(
                        'span',
                        { class: 'tag-chip' },
                        el('span', { class: 'truncate' }, t),
                        el('button', { type: 'button', class: 'chip-remove', 'aria-label': `Remove ${t}`, onClick: () => mutateSelection({ remove_tags: [t] }) }, icon('x', 10))
                      )
                    )
                  )
                : null,
              el(
                'div',
                { class: 'inline-action-row' },
                addTagInput,
                el('button', {
                  type: 'button',
                  class: 'btn btn-sm',
                  'data-testid': 'inspector-add-tag-btn',
                  onClick: () => {
                    const val = addTagInput.value.trim();
                    if (!val) return;
                    addTagInput.value = '';
                    mutateSelection({ add_tags: [val] });
                  },
                }, icon('plus', 12), el('span', null, 'Tag'))
              )
            ),
            (store.collections || []).length
              ? el(
                  'div',
                  { class: 'inspector-field' },
                  el('span', { class: 'field-label' }, 'Add to Collection'),
                  el(
                    'div',
                    { class: 'inline-action-row' },
                    colAssignSel,
                    el('button', { type: 'button', class: 'btn btn-sm', 'data-testid': 'inspector-add-col-btn', onClick: () => mutateSelection({ add_collections: [colAssignSel.value] }) }, icon('plus', 12), el('span', null, 'Add'))
                  )
                )
              : null
          )
        : el('div', { class: 'muted', style: { fontSize: '12px' } }, 'Select a photo to inspect or rate.')
    )
  );

  return el('div', { class: 'catalog-layout', 'data-testid': 'view-catalog' }, leftPane, centerPane, rightPane);
}
