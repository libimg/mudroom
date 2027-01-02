// @ts-check
import { beginWorking, closeModal, colorLabelHex, el, openModal, plural, toast } from '../dom.js';
import { icon } from '../icons.js';
import { openContextMenu } from '../menu.js';
import { buildCatalogQuery } from '../state.js';
import { SegmentedBar, StatusBadge } from '../components/index.js';
import { renderCompareView, renderConflictCompareView, renderContactSheetGrid, renderLoupeDetailView } from '../loupe.js';

/** @type {string | null} */
let catalogBannerError = null;
/** @type {number | null} */
let searchDebounceTimer = null;
let searchSeq = 0;
/** @type {any} */
let proposalsModule = null;
let proposalsInFlight = false;
let proposalsInitialized = false;

/** @param {any} ctx */
async function refreshProposalsInCatalog(ctx) {
  if (proposalsInFlight || !ctx.store.libraryInitialized) return;
  proposalsInFlight = true;
  ctx.store._proposalsDirty = false;
  try {
    const res = await ctx.bridge.request('GET', '/api/proposals?status=staged');
    ctx.store.stagedProposals = res.proposals || [];
    if (ctx.store.stagedProposals.length > 0 && !proposalsModule) {
      proposalsModule = await import('./proposals.js');
    }
  } catch {
    // Ignore transient errors.
  } finally {
    proposalsInFlight = false;
  }
  if (ctx.store._proposalsDirty) {
    await refreshProposalsInCatalog(ctx);
    return;
  }
  ctx.rerender();
}

/** @param {import('../state.js').AppStore} store */
export function getCatalogHeaderContext(store) {
  const viewAssets = store.catalogSurface === 'cull' ? store.getCullAssets() : (store.assets || []);
  if (store.catalogSurface === 'people') return 'People';
  if (store.selectedPersonId) {
    const pHit = (store.peopleOverview?.people || []).find((p) => p.person?.id === store.selectedPersonId);
    return `${pHit?.person?.display_name || store.selectedPersonId} \u00b7 ${plural(viewAssets.length, 'photo')}`;
  }
  if (store.selectedCollection) return `${store.selectedCollection} \u00b7 ${plural(viewAssets.length, 'photo')}`;
  if (store.selectedTag) return `${store.selectedTag.split('|').pop() || store.selectedTag} \u00b7 ${plural(viewAssets.length, 'photo')}`;
  return plural(viewAssets.length, 'photo');
}

/**
 * Render the 3-pane Library / Contact Workspace:
 * - Left: All Photos + People + Tag Hierarchy Explorer + Collections + Saved Views (or Browse sheet on mobile)
 * - Center: 1-row toolbar + ContactSheetGrid / Compare / Cull / Links / Conflict Compare / People
 * - Right: Batch Asset Inspector (or Info sheet on mobile)
 * @param {{
 *   store: import('../state.js').AppStore,
 *   bridge: import('../bridge.js').TransportBridge,
 *   refreshAll?: () => Promise<void>,
 *   refreshCatalog: () => Promise<void>,
 *   refreshProposals?: () => Promise<void>,
 *   refreshPeople?: () => Promise<void>,
 *   peopleModule?: any,
 *   proposalsModule?: any,
 *   onOpenPeople?: () => Promise<void> | void,
 *   onOpenAgent?: (opts?: any) => Promise<void> | void,
 *   rerender: () => void,
 *   onOpenEdit: (assetId: string) => void,
 * }} ctx
 * @returns {HTMLElement}
 */
export function renderCatalogView(ctx) {
  const { store, bridge, refreshAll, refreshCatalog, refreshPeople, peopleModule, onOpenPeople, onOpenAgent, rerender, onOpenEdit } = ctx;
  const isCullMode = store.catalogSurface === 'cull';
  const assets = store.assets || [];
  const viewAssets = isCullMode ? store.getCullAssets() : assets;
  const active = store.resolveActiveInList(viewAssets) || null;
  const selectedIds = store.getSelectedAssetIds();

  const rerenderKeepSearchFocus = () => {
    const cur = document.activeElement;
    const wasSearch = cur instanceof HTMLInputElement && cur.dataset.testid === 'catalog-search-input';
    const selStart = wasSearch ? cur.selectionStart : null;
    const selEnd = wasSearch ? cur.selectionEnd : null;
    rerender();
    if (wasSearch) {
      const nextInp = /** @type {HTMLInputElement | null} */ (document.querySelector('[data-testid="catalog-search-input"]'));
      if (nextInp) {
        nextInp.focus();
        if (selStart !== null && selEnd !== null) nextInp.setSelectionRange(selStart, selEnd);
      }
    }
  };

  /** @param {string} [qOverride] */
  const runSearch = async (qOverride) => {
    if (searchDebounceTimer !== null) {
      window.clearTimeout(searchDebounceTimer);
      searchDebounceTimer = null;
    }
    const q = qOverride !== undefined ? qOverride : store.searchQuery;
    store.searchQuery = q;
    const seq = ++searchSeq;
    try {
      const res = await bridge.catalogSearch({
        catalog_path: store.libraryPath || '',
        query: buildCatalogQuery(store),
        tag: store.selectedTag || undefined,
        collection: store.selectedCollection || undefined,
        limit: 200,
      });
      if (seq !== searchSeq) return;
      store.assets = res.hits || [];
      if (res.facets) store.facets = res.facets;
      rerenderKeepSearchFocus();
    } catch (err) {
      if (seq !== searchSeq) return;
      toast(/** @type {Error} */ (err).message, 'err');
    }
  };

  // --- LEFT PANE: All Photos + People + Tag Hierarchy Explorer + Collections + Saved Views ---
  const isAllPhotosActive = !store.selectedTag && !store.selectedCollection && !store.selectedPersonId && !store.searchQuery && store.catalogSurface === 'grid';
  const allPhotosCard = el(
    'div',
    { class: 'rail-section col', style: { paddingTop: '10px', paddingBottom: '10px' }, 'data-testid': 'catalog-all-photos-card' },
    el(
      'div',
      {
        class: `tree-row ${isAllPhotosActive ? 'selected' : ''}`,
        'data-testid': 'catalog-all-photos-btn',
        onClick: () => {
          store.selectedTag = '';
          store.selectedCollection = '';
          store.selectedPersonId = '';
          store.searchQuery = '';
          store.catalogSurface = 'grid';
          if (store.breakpoint === 'mobile') closeModal();
          runSearch('');
        },
      },
      el('span', { class: 'row', style: { gap: '6px', minWidth: '0', flexWrap: 'nowrap' } },
        icon('grid', 14),
        el('span', { class: 'truncate' }, 'All Photos')
      ),
      el('span', { class: 'muted num' }, String(store.facets?.total ?? assets.length))
    )
  );

  const overview = store.peopleOverview || { people: [], clusters: [] };
  const peopleList = overview.people || [];
  const unnamedClusters = (overview.clusters || []).filter((/** @type {any} */ c) => !c.hidden);
  const openPeopleSurface = () => {
    store.catalogSurface = 'people';
    if (store.breakpoint === 'mobile') closeModal();
    if (onOpenPeople) onOpenPeople();
    else rerender();
  };
  const peopleSidebarCard = el(
    'div',
    { class: 'rail-section col', 'data-testid': 'people-sidebar-card' },
    el(
      'div',
      { class: 'rail-header' },
      el('span', { class: 'rail-title num' }, `People (${peopleList.length})`),
      el('div', { class: 'row', style: { gap: '4px' } },
        store.selectedPersonId
          ? el('button', { type: 'button', class: 'btn btn-xs btn-ghost', onClick: () => { store.selectedPersonId = ''; runSearch(); } }, 'Clear')
          : null,
        el('button', {
          type: 'button',
          class: `btn btn-xs ${store.catalogSurface === 'people' ? 'btn-active' : 'btn-ghost'}`,
          'data-testid': 'people-manage-btn',
          title: 'Open People & face recognition',
          onClick: openPeopleSurface,
        }, icon('people', 14), el('span', null, 'Manage'))
      )
    ),
    el(
      'div',
      { class: 'tree-list' },
      ...peopleList.map((/** @type {any} */ p) => {
        const pid = p.person.id;
        const isSel = store.selectedPersonId === pid && store.catalogSurface !== 'people';
        return el(
          'div',
          {
            class: `tree-row ${isSel ? 'selected' : ''}`,
            'data-testid': `person-sidebar-row-${pid}`,
            onClick: () => {
              store.selectedPersonId = isSel ? '' : pid;
              store.catalogSurface = 'grid';
              if (store.breakpoint === 'mobile') closeModal();
              runSearch();
            },
          },
          el('span', { class: 'row', style: { gap: '6px', minWidth: '0', flexWrap: 'nowrap' } },
            icon('people', 14),
            el('span', { class: 'truncate' }, p.person.display_name || pid)
          ),
          el('span', { class: 'muted num' }, String(p.asset_count ?? 0))
        );
      }),
      unnamedClusters.length > 0
        ? el(
            'div',
            {
              class: `tree-row ${store.catalogSurface === 'people' ? 'selected' : ''}`,
              'data-testid': 'people-clusters-open-btn',
              onClick: openPeopleSurface,
            },
            el('span', { class: 'row', style: { gap: '6px', minWidth: '0', flexWrap: 'nowrap' } },
              icon('faces', 14),
              el('span', { class: 'truncate' }, 'Unnamed Faces')
            ),
            el('span', { class: 'status-chip status-warn num' }, String(unnamedClusters.length))
          )
        : null,
      !peopleList.length && !unnamedClusters.length
        ? el('div', { class: 'muted', style: { fontSize: '12px' } }, 'No recognized people yet.')
        : null
    )
  );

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
          store.catalogSurface = 'grid';
          if (store.breakpoint === 'mobile') closeModal();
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
        icon('tag', 14),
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
        el('button', { type: 'button', class: 'btn btn-xs btn-ghost', 'data-testid': 'tag-crud-open-btn', title: 'Manage tag tree', onClick: openTagCrudModal }, icon('pencil', 14), el('span', null, 'Edit'))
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
      el('button', { type: 'button', class: 'btn btn-xs btn-ghost', 'data-testid': 'collection-new-btn', title: 'New collection', onClick: () => openNewCollectionModal('static') }, icon('plus', 14), el('span', null, 'New'))
    ),
    el(
      'div',
      { class: 'tree-list' },
      ...(store.collections || []).map((c) => {
        const isSel = store.selectedCollection === c.name || store.selectedCollection === c.id;
        const delCollection = async () => {
          try {
            await bridge.deleteCollection(c.id);
            if (isSel) store.selectedCollection = '';
            await refreshCatalog();
            rerender();
          } catch (err) {
            toast(/** @type {Error} */ (err).message, 'err');
          }
        };
        return el(
          'div',
          {
            class: `tree-row ${isSel ? 'selected' : ''}`,
            'data-testid': `collection-row-${c.id}`,
            onClick: () => {
              store.selectedCollection = isSel ? '' : c.name;
              store.catalogSurface = 'grid';
              if (store.breakpoint === 'mobile') closeModal();
              runSearch();
            },
            onContextMenu: (/** @type {MouseEvent} */ e) => {
              openContextMenu(e, [
                {
                  label: isSel ? 'Show All Photos' : `Filter "${c.name}"`,
                  onSelect: () => {
                    store.selectedCollection = isSel ? '' : c.name;
                    runSearch();
                  },
                },
                'sep',
                { label: 'Delete Collection', danger: true, confirm: true, onSelect: delCollection },
              ]);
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
            icon('folder', 14),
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
                class: 'btn btn-ghost btn-xs tree-row-del',
                'aria-label': `Delete ${c.name}`,
                onClick: async (/** @type {MouseEvent} */ ev) => {
                  ev.stopPropagation();
                  await delCollection();
                },
              },
              icon('x', 14)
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
                  person_id: store.selectedPersonId || '',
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
      el('button', { type: 'button', class: 'btn btn-xs btn-ghost', 'data-testid': 'saved-view-add-btn', title: 'Save current search & filters as a synced view', onClick: openSaveViewModal }, icon('plus', 14), el('span', null, 'Save'))
    ),
    el(
      'div',
      { class: 'tree-list' },
      ...catalogSavedDocs.map((doc) => {
        const p = doc.payload || {};
        const label = p.name || doc.doc_id;
        const applyDoc = () => {
          store.searchQuery = p.query || '';
          store.selectedTag = p.tag || '';
          store.selectedCollection = p.collection || '';
          store.selectedPersonId = p.person_id || '';
          store.catalogSurface = (p.surface && p.surface !== 'loupe') ? p.surface : 'grid';
          if (store.breakpoint === 'mobile') closeModal();
          runSearch(store.searchQuery);
        };
        const delDoc = async () => {
          try {
            await bridge.deleteWorkspaceDoc('catalog', doc.doc_id);
            await refreshCatalog();
            rerender();
          } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
        };
        return el(
          'div',
          {
            class: 'tree-row',
            'data-testid': `saved-view-row-${doc.doc_id}`,
            onClick: applyDoc,
            onContextMenu: (/** @type {MouseEvent} */ e) => {
              openContextMenu(e, [
                { label: `Open "${label}"`, onSelect: applyDoc },
                'sep',
                { label: 'Delete View', danger: true, confirm: true, onSelect: delDoc },
              ]);
            },
          },
          el('span', { class: 'row', style: { gap: '6px', minWidth: '0', flexWrap: 'nowrap' } },
            icon('search', 14),
            el('span', { class: 'truncate' }, label)
          ),
          el('button', {
            type: 'button',
            class: 'btn btn-ghost btn-xs tree-row-del',
            'data-testid': `saved-view-del-${doc.doc_id}`,
            'aria-label': `Delete view ${label}`,
            onClick: (/** @type {MouseEvent} */ ev) => {
              ev.stopPropagation();
              delDoc();
            },
          }, icon('x', 14))
        );
      }),
      !catalogSavedDocs.length ? el('div', { class: 'muted', style: { fontSize: '12px' } }, 'Click + Save to sync a view.') : null
    )
  );

  const isMobile = store.breakpoint === 'mobile';

  // --- CENTER PANE: 1-Row Toolbar + Surface + Publish ---
  const searchClearBtn = el('button', {
    type: 'button',
    class: 'sf-btn',
    hidden: !store.searchQuery,
    'aria-label': 'Clear search',
    title: 'Clear search',
    'data-testid': 'catalog-search-clear',
    onClick: () => {
      searchInput.value = '';
      searchClearBtn.hidden = true;
      runSearch('');
    },
  }, icon('x', 14));

  const searchInput = /** @type {HTMLInputElement} */ (
    el('input', {
      type: 'search',
      value: store.searchQuery,
      placeholder: 'Search photos\u2026',
      title: 'Search photos (e.g. rating:>=4 flag:pick)',
      'data-testid': 'catalog-search-input',
      onInput: () => {
        store.searchQuery = searchInput.value;
        searchClearBtn.hidden = !searchInput.value;
        if (searchDebounceTimer !== null) window.clearTimeout(searchDebounceTimer);
        searchDebounceTimer = window.setTimeout(() => runSearch(searchInput.value), 220);
      },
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
    { id: 'grid', label: 'Grid', icon: 'grid', title: 'Grid (G)', testId: 'catalog-grid-tab-btn' },
    { id: 'compare', label: 'Compare', icon: 'compare', title: '2-Up Compare (C)', testId: 'catalog-compare-tab-btn' },
    { id: 'cull', label: `Cull${store.queuedCullIds.length ? ` (${store.queuedCullIds.length})` : ''}`, icon: 'check', num: true, title: 'Cull queue', testId: 'catalog-cull-tab-btn' },
    ...(pendingLinks.length > 0
      ? [{ id: 'links', label: `Links (${pendingLinks.length})`, icon: 'link', num: true, testId: 'catalog-links-tab-btn' }]
      : []),
    ...(pendingConflicts.length > 0
      ? [{ id: 'conflicts', label: `Conflicts (${pendingConflicts.length})`, icon: 'alert', num: true, testId: 'catalog-conflicts-tab-btn' }]
      : []),
  ];

  const searchField = el(
    'div',
    { class: 'search-field', style: isMobile ? undefined : { flex: '1 1 180px', maxWidth: '300px', minWidth: '120px' } },
    icon('search', 14),
    searchInput,
    searchClearBtn
  );
  const openImportPhotosModal = async () => {
    const mod = await import('./import.js');
    mod.openImportModal({
      store,
      bridge,
      refreshAll: refreshAll || (async () => { await refreshCatalog(); rerender(); }),
    });
  };
  const importBtn = el('button', { type: 'button', class: 'btn btn-sm btn-ghost', 'data-testid': 'catalog-import-btn', 'aria-label': 'Import photos', title: 'Import photos or catalog', onClick: openImportPhotosModal }, icon('download', 14), isMobile ? null : el('span', null, 'Import'));
  const agentBtn = el('button', { type: 'button', class: 'btn btn-sm btn-ghost', 'data-testid': 'catalog-agent-btn', 'aria-label': 'AI Workflows', title: 'AI Workflows (⌘K)', onClick: () => onOpenAgent?.() }, icon('terminal', 14), isMobile ? null : el('span', null, 'AI'));
  const smartBtn = el('button', { type: 'button', class: 'btn btn-sm btn-ghost', 'data-testid': 'smart-collection-1click-btn', title: 'Save search as Smart Collection', onClick: () => openNewCollectionModal('smart', searchInput.value.trim() || '*') }, icon('sparkles', 14), el('span', null, 'Smart'));
  const publishBtn = el('button', { type: 'button', class: 'btn btn-sm btn-ghost', 'data-testid': 'catalog-publish-btn', title: 'Export / Publish selection', onClick: openPublishModal }, icon('upload', 14), el('span', null, 'Publish'));
  const inspectorToggleBtn = el('button', {
    type: 'button',
    class: `btn btn-sm ${store.catalogInspectorOpen ? 'btn-active' : 'btn-ghost'}`,
    'data-testid': 'catalog-inspector-toggle',
    'aria-pressed': store.catalogInspectorOpen ? 'true' : 'false',
    title: 'Toggle Info Inspector (I)',
    onClick: () => {
      store.catalogInspectorOpen = !store.catalogInspectorOpen;
      rerender();
    },
  }, icon('info', 14), el('span', null, 'Info'));
  const countLabel = el('span', { class: 'muted num', style: { fontSize: '11px', whiteSpace: 'nowrap' } }, selectedIds.length > 1 ? `${viewAssets.length} · ${selectedIds.length} sel` : plural(viewAssets.length, 'photo'));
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

  const openBrowseSheet = () => {
    openModal({
      title: 'Browse Library',
      testId: 'catalog-browse-sheet',
      variant: 'sheet',
      body: el('div', { class: 'col' }, allPhotosCard, peopleSidebarCard, tagExplorerCard, collectionsCard, savedViewsCard),
    });
  };

  let openInfoSheet = () => {};

  const searchBar = isMobile
    ? el(
        'div',
        { class: 'stage-bar col' },
        el(
          'div',
          { class: 'cat-sr' },
          searchField,
          agentBtn,
          el('button', { type: 'button', class: 'btn btn-sm', 'data-testid': 'catalog-filters-btn', title: 'Tags & Collections', onClick: openBrowseSheet }, icon('tag', 14), el('span', null, 'Browse')),
          el('button', { type: 'button', class: 'btn btn-sm', 'data-testid': 'catalog-info-btn', title: 'Photo Info & Actions (I)', onClick: () => openInfoSheet() }, icon('info', 14), el('span', null, 'Info'))
        ),
        el('div', { class: 'cat-tr', 'data-tabs': String(conflictTabItems.length) }, modeTabs)
      )
    : el(
        'div',
        { class: 'stage-bar cat-toolbar' },
        el('div', { class: 'cat-toolbar-left' }, searchField, modeTabs),
        el('div', { class: 'cat-toolbar-right' }, countLabel, importBtn, agentBtn, smartBtn, publishBtn, inspectorToggleBtn)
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

  const commitCull = async (/** @type {Record<string, any>} */ patch) => {
    const valid = new Set(viewAssets.map((/** @type {any} */ a) => a.asset_id));
    const ids = store.getSelectedAssetIds().filter((/** @type {string} */ id) => valid.has(id));
    if (!ids.length) return;
    const byId = new Map(viewAssets.map((/** @type {any} */ a) => [a.asset_id, a]));
    const snap = store.applyOptimisticAssetPatch(ids, patch);
    const anchorId = store.activeAssetId || ids[0];
    if (store.cullAutoAdvance && anchorId) {
      const idx = viewAssets.findIndex((/** @type {any} */ a) => a.asset_id === anchorId);
      if (idx >= 0 && idx + 1 < viewAssets.length) {
        store.setSingleSelection(viewAssets[idx + 1].asset_id);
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

  const cullStrip = isCullMode
    ? el(
        'div',
        { class: 'cat-cull-strip', 'data-testid': 'cull-strip' },
        el(
          'div',
          { class: 'row', style: { gap: '8px', flexWrap: 'wrap' } },
          SegmentedBar({
            role: 'tablist',
            ariaLabel: 'Cull surface',
            value: store.cullSurface,
            items: [
              { id: 'grid', label: 'Grid', icon: 'grid', title: 'Grid (G)' },
              { id: 'loupe', label: 'Loupe', icon: 'eye', title: 'Loupe (Space)' },
              { id: 'compare', label: 'Compare', icon: 'compare', title: 'Compare (C)' },
            ],
            onSelect: (id) => { store.cullSurface = /** @type {any} */ (id); rerender(); },
          }),
          el(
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
          ),
          store.queuedCullIds.length > 0
            ? el('button', { type: 'button', class: 'btn btn-xs btn-ghost', 'data-testid': 'cull-show-all-btn', onClick: () => { store.queuedCullIds = []; rerender(); } }, 'Show All')
            : null
        ),
        el(
          'div',
          { class: 'row', style: { gap: '8px', flexWrap: 'wrap' } },
          SegmentedBar({
            role: 'group',
            ariaLabel: 'Cull flag',
            value: active?.flag === 'pick' ? 'pick' : active?.flag === 'reject' ? 'reject' : 'unflagged',
            items: [
              { id: 'pick', label: 'Pick', icon: 'check', title: 'Pick (P)', testId: 'cull-pick-btn' },
              { id: 'unflagged', label: 'Unflag', icon: 'flag', title: 'Unflag (U)', testId: 'cull-unflag-btn' },
              { id: 'reject', label: 'Reject', icon: 'ban', danger: true, title: 'Reject (X)', testId: 'cull-reject-btn' },
            ],
            onSelect: (flag) => commitCull({ flag }),
          }),
          el(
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
                title: `${r} star${r > 1 ? 's' : ''} (${r})`,
                'aria-label': `${r} star`,
                'aria-pressed': (active?.rating || 0) >= r ? 'true' : 'false',
                'data-testid': `cull-star-${r}`,
                onClick: () => commitCull({ rating: r }),
              }, icon('star', 14, { filled: (active?.rating || 0) >= r }))
            )
          )
        )
      )
    : null;

  let centerSurface;
  if (isCullMode) {
    if (store.cullSurface === 'loupe' && active) {
      centerSurface = renderLoupeDetailView({
        asset: active,
        bridge,
        zoomMode: store.loupeZoom,
        pan: store.loupePan,
        onZoomChange: (z) => { store.loupeZoom = z; if (z === 'fit') store.loupePan = { x: 0, y: 0 }; rerender(); },
        onPanChange: (p) => { store.loupePan = p; },
        onClose: () => { store.cullSurface = 'grid'; rerender(); },
      });
    } else if (store.cullSurface === 'compare') {
      const sel = selectedIds.map((id) => viewAssets.find((a) => a.asset_id === id)).filter(Boolean);
      centerSurface = renderCompareView({
        leftAsset: sel[0] || viewAssets[0] || null,
        rightAsset: sel[1] || viewAssets[1] || null,
        bridge,
        onClose: () => { store.cullSurface = 'grid'; rerender(); },
      });
    } else {
      centerSurface = renderContactSheetGrid({
        assets: viewAssets,
        store,
        bridge,
        hostMode: 'cull',
        onOpenLoupe: () => { store.cullSurface = 'loupe'; rerender(); },
        onSelectionChange: () => rerender(),
        onTileContextMenu: (e, asset) => {
          openContextMenu(e, [
            { label: 'Pick', shortcut: 'P', onSelect: () => commitCull({ flag: 'pick' }) },
            { label: 'Unflag', shortcut: 'U', onSelect: () => commitCull({ flag: 'unflagged' }) },
            { label: 'Reject', shortcut: 'X', danger: true, onSelect: () => commitCull({ flag: 'reject' }) },
            'sep',
            { label: 'Open Loupe', shortcut: 'Space', onSelect: () => { store.cullSurface = 'loupe'; rerender(); } },
            { label: 'Edit', shortcut: 'E', onSelect: () => onOpenEdit(asset.asset_id) },
          ]);
        },
      });
    }
  } else if (store.catalogSurface === 'people') {
    if (peopleModule?.renderPeopleView) {
      centerSurface = peopleModule.renderPeopleView({
        store,
        bridge,
        refreshPeople: refreshPeople || (async () => {}),
        refreshCatalog,
        rerender,
        onClose: () => { store.catalogSurface = 'grid'; rerender(); },
      });
    } else {
      if (onOpenPeople) onOpenPeople();
      centerSurface = el('div', { class: 'empty-state muted' }, 'Loading People...');
    }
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
            if (store.catalogSurface === 'conflicts') store.catalogSurface = 'grid';
          } else if (store.activeConflictIdx >= remaining) {
            store.activeConflictIdx = remaining - 1;
          }
          rerender();
        },
        onClose: () => { store.activeConflictAssetId = null; store.catalogSurface = 'grid'; rerender(); },
      });
    } else {
      centerSurface = el(
        'div',
        { class: 'empty-state col', style: { alignItems: 'center', gap: '10px' } },
        el('div', { class: 'muted' }, 'No pending edit conflicts.'),
        el('button', { type: 'button', class: 'btn btn-sm', 'data-testid': 'conflict-back-library-btn', onClick: () => { store.catalogSurface = 'grid'; rerender(); } }, '\u2190 Library')
      );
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
      onOpenLoupe: (asset) => onOpenEdit(asset.asset_id),
      onImportPhotos: openImportPhotosModal,
      onDropTag: async (tagPath, targetIds) => {
        try {
          await bridge.catalogAddTag({ asset_ids: targetIds, tag: tagPath });
          await refreshCatalog();
          toast(`Tagged ${plural(targetIds.length, 'asset')}`, 'ok');
        } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
      },
      onSelectionChange: () => rerender(),
      onTileContextMenu: (e, asset) => {
        openContextMenu(e, [
          { label: 'Pick', shortcut: 'P', onSelect: () => mutateSelection({ flag: 'pick' }) },
          { label: 'Unflag', shortcut: 'U', onSelect: () => mutateSelection({ flag: 'unflagged' }) },
          { label: 'Reject', shortcut: 'X', danger: true, onSelect: () => mutateSelection({ flag: 'reject' }) },
          'sep',
          { label: 'Open Detail / Edit', shortcut: 'Space / E', onSelect: () => onOpenEdit(asset.asset_id) },
        ]);
      },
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

  const isPeopleSurface = store.catalogSurface === 'people';
  const isConflictMode = store.catalogSurface === 'conflicts' && Boolean(activeConflict);
  if (store.libraryInitialized && (!proposalsInitialized || store._proposalsDirty)) {
    proposalsInitialized = true;
    refreshProposalsInCatalog(ctx);
  }
  const proposalBanner = (!(isConflictMode || isPeopleSurface) && proposalsModule?.renderProposalBanner)
    ? proposalsModule.renderProposalBanner({
        store,
        bridge,
        refreshCatalog,
        refreshProposals: () => refreshProposalsInCatalog(ctx),
        onOpenAgent,
        rerender,
      })
    : null;
  const centerPane = el(
    'section',
    { class: 'catalog-center studio-stage' },
    (isConflictMode || isPeopleSurface) ? null : searchBar,
    (isConflictMode || isPeopleSurface) ? null : cullStrip,
    bannerNode,
    (isConflictMode || isPeopleSurface) ? null : conflictBanner,
    proposalBanner,
    el('div', { class: 'stage-scroll' }, centerSurface)
  );

  // --- RIGHT PANE: Batch Asset Inspector ---
  const mutateSelection = createCatalogMutator({ store, bridge, refreshCatalog, rerender });

  const buildInspectorBody = () =>
    renderAssetInspectorBody({
      store,
      bridge,
      active,
      refreshCatalog,
      rerender,
      mutateSelection,
      onOpenConflict: (assetId) => {
        closeModal();
        store.activeConflictAssetId = assetId;
        store.activeConflictIdx = 0;
        store.catalogSurface = 'conflicts';
        rerender();
      },
    });

  const renderInfoSheetContent = () => [
    el('div', { class: 'row-between' },
      el('span', { class: 'muted num', style: { fontSize: '12px' } }, plural(viewAssets.length, 'photo')),
      el('div', { class: 'row', style: { gap: '6px' } },
        active ? el('button', { type: 'button', class: 'btn btn-xs btn-primary', title: 'Edit photo (E)', 'data-testid': 'inspector-open-edit-btn', onClick: () => { closeModal(); onOpenEdit(active.asset_id); } }, icon('edit', 14), el('span', null, 'Edit')) : null,
        importBtn,
        smartBtn,
        publishBtn
      )
    ),
    buildInspectorBody(),
  ];

  const liveInfoBody = isMobile ? document.querySelector('[data-testid="catalog-info-sheet-body"]') : null;
  if (liveInfoBody) {
    liveInfoBody.replaceChildren(...renderInfoSheetContent());
  }

  openInfoSheet = () => {
    openModal({
      title: active ? (active.primary_filename || 'Photo Info') : 'Photo Info',
      testId: 'catalog-info-sheet',
      variant: 'sheet',
      body: el('div', { class: 'col', style: { gap: '12px' }, 'data-testid': 'catalog-info-sheet-body' }, ...renderInfoSheetContent()),
    });
  };

  const leftPane = !isMobile && !isConflictMode
    ? el('aside', { class: 'catalog-sidebar studio-rail studio-rail-start' }, allPhotosCard, peopleSidebarCard, tagExplorerCard, collectionsCard, savedViewsCard)
    : null;

  const rightPane = !isMobile && !isConflictMode && !isPeopleSurface && store.catalogInspectorOpen
    ? el(
        'aside',
        { class: 'catalog-inspector studio-rail studio-rail-end', 'data-testid': 'catalog-inspector' },
        el(
          'div',
          { class: 'rail-section col' },
          el('div', { class: 'rail-header' }, el('span', { class: 'rail-title num' }, selectedIds.length > 1 ? `Info · ${selectedIds.length}` : 'Info'), active ? el('button', { type: 'button', class: 'btn btn-xs btn-primary', title: 'Edit photo (E)', 'data-testid': 'inspector-open-edit-btn', onClick: () => onOpenEdit(active.asset_id) }, icon('edit', 14), el('span', null, 'Edit')) : null),
          buildInspectorBody()
        )
      )
    : null;

  const layoutCls = `catalog-layout ${isConflictMode ? 'is-conflict-mode' : ((!store.catalogInspectorOpen || isPeopleSurface) ? 'no-inspector' : '')}`.trim();
  return el('div', { class: layoutCls, 'data-testid': 'view-catalog' }, leftPane, centerPane, rightPane);
}

/**
 * Shared batch/single catalog mutation helper (ratings, flags, labels, tags, collections).
 * @param {{
 *   store: import('../state.js').AppStore,
 *   bridge: import('../bridge.js').TransportBridge,
 *   refreshCatalog: () => Promise<void>,
 *   rerender: () => void,
 * }} ctx
 */
export function createCatalogMutator(ctx) {
  const { store, bridge, refreshCatalog, rerender } = ctx;
  return async (/** @type {Record<string, any>} */ body) => {
    const targetIds = store.getSelectedAssetIds();
    if (!targetIds.length) return;
    const snap = store.applyOptimisticAssetPatch(targetIds, body);
    rerender();
    try {
      if (body.add_tags?.length) {
        for (const tag of body.add_tags) await bridge.catalogAddTag({ asset_ids: targetIds, tag });
      } else if (body.remove_tags?.length) {
        for (const tag of body.remove_tags) await bridge.catalogRemoveTag({ asset_ids: targetIds, tag });
      } else if (body.add_collections?.length) {
        for (const id of body.add_collections) await bridge.mutateCollectionItems({ action: 'add_items', id, asset_ids: targetIds });
      } else {
        await bridge.catalogRateFlagLabel({ asset_ids: targetIds, ...body });
      }
      await refreshCatalog();
      rerender();
    } catch (err) {
      store.restoreAssetsSnapshot(snap);
      rerender();
      toast(/** @type {Error} */ (err).message, 'err');
    }
  };
}

/**
 * Shared Batch/Single Asset Inspector body (Rating, Flag, Color Label, Tags, Collections, Replica Status).
 * Used in Contact View Info inspector/sheet and Detail/Edit View Info tab.
 * @param {{
 *   store: import('../state.js').AppStore,
 *   bridge: import('../bridge.js').TransportBridge,
 *   active: any,
 *   refreshCatalog: () => Promise<void>,
 *   rerender: () => void,
 *   mutateSelection?: (body: Record<string, any>) => Promise<void>,
 *   onOpenConflict?: (assetId: string) => void,
 * }} ctx
 * @returns {HTMLElement}
 */
export function renderAssetInspectorBody(ctx) {
  const { store, bridge, active, refreshCatalog, rerender, onOpenConflict } = ctx;
  const mutateSelection = ctx.mutateSelection || createCatalogMutator({ store, bridge, refreshCatalog, rerender });

  const addTagInput = /** @type {HTMLInputElement} */ (el('input', { type: 'text', placeholder: 'Add tag\u2026', title: 'Add tag (e.g. Place|Kyoto)', 'data-testid': 'inspector-tag-input' }));
  const colAssignSel = /** @type {HTMLSelectElement} */ (
    el('select', { 'data-testid': 'inspector-collection-select' }, ...(store.collections || []).map((c) => el('option', { value: c.id }, c.name)))
  );
  const exifLine = active ? [active.camera_make, active.camera_model, active.lens].filter(Boolean).join(' · ') : '';
  const copies = active ? (active.distinct_non_dead_copies ?? 1) : 1;
  const availText = active
    ? (active.has_known_original
        ? `${plural(copies, 'copy', 'copies')} · ${active.is_reachable_here ? 'Local' : 'Remote'}`
        : `No original · ${active.is_reachable_here ? 'Local' : 'Remote'}`)
    : '';
  return active
    ? el(
        'div',
        { class: 'col insp-grid', style: { gap: '12px' } },
        el('div', { class: 'col', style: { gap: '2px' } },
          el('div', { class: 'truncate', style: { fontWeight: '600', fontSize: '13px' } }, active.primary_filename || active.short_id),
          exifLine ? el('div', { class: 'muted num', style: { fontSize: '11px' } }, exifLine) : null,
          el('div', { class: 'row', style: { gap: '4px', marginTop: '4px' }, 'data-testid': 'inspector-replica-status' },
            StatusBadge({
              text: availText,
              tone: active.has_known_original && active.is_reachable_here ? 'muted' : 'warn',
            })
          ),
          (active.variant_conflicts || []).length > 0
            ? el('button', {
                type: 'button',
                class: 'btn btn-xs',
                style: { marginTop: '4px', alignSelf: 'flex-start' },
                'data-testid': 'inspector-resolve-conflict-btn',
                onClick: () => onOpenConflict && onOpenConflict(active.asset_id),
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
              icon('clear', 14)
            ),
            ...[1, 2, 3, 4, 5].map((r) =>
              el(
                'button',
                {
                  type: 'button',
                  class: `star-btn ${(active.rating || 0) >= r ? 'is-filled' : ''}`,
                  title: `${r} star${r > 1 ? 's' : ''} (${r})`,
                  'aria-label': `${r} star`,
                  'aria-pressed': (active.rating || 0) >= r ? 'true' : 'false',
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
              { id: 'pick', label: 'Pick', icon: 'check', title: 'Pick (P)', testId: 'inspector-flag-pick' },
              { id: 'unflagged', label: 'Unflag', icon: 'flag', title: 'Unflag (U)', testId: 'inspector-flag-unflagged' },
              { id: 'reject', label: 'Reject', icon: 'ban', danger: true, title: 'Reject (X)', testId: 'inspector-flag-reject' },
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
                ...(active.tags || []).map((/** @type {string} */ t) => {
                  const leaf = t.split('|').filter(Boolean).pop() || t;
                  return el(
                    'span',
                    { class: 'tag-chip', title: t },
                    el('span', { class: 'truncate' }, leaf),
                    el('button', { type: 'button', class: 'chip-remove', 'aria-label': `Remove ${t}`, onClick: () => mutateSelection({ remove_tags: [t] }) }, icon('x', 14))
                  );
                })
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
            }, icon('plus', 14), el('span', null, 'Tag'))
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
                el('button', { type: 'button', class: 'btn btn-sm', 'data-testid': 'inspector-add-col-btn', onClick: () => mutateSelection({ add_collections: [colAssignSel.value] }) }, icon('plus', 14), el('span', null, 'Add'))
              )
            )
          : null
      )
    : el('div', { class: 'muted', style: { fontSize: '12px' } }, 'Select a photo to inspect or rate.');
}

/** @param {KeyboardEvent} e @param {any} ctx */
export function handleCatalogKeyDown(e, ctx) {
  const { store, bridge, refreshCatalog, renderApp, navigateTo } = ctx;
  const assets = store.getActiveViewAssets();
  const active = store.resolveActiveInList(assets);
  if (!assets.length || !active) return;
  const isCull = store.catalogSurface === 'cull';
  const idx = Math.max(0, assets.findIndex((/** @type {any} */ a) => a.asset_id === active.asset_id));
  const validIds = new Set(assets.map((/** @type {any} */ a) => a.asset_id));
  const advanceIfCull = () => {
    if (isCull && store.cullAutoAdvance) {
      const next = assets[idx + 1];
      if (next) store.setSingleSelection(next.asset_id);
    }
  };
  const applyPatch = (/** @type {Record<string, any>} */ patch) => {
    const ids = store.getSelectedAssetIds().filter((/** @type {string} */ id) => validIds.has(id));
    if (!ids.length) return;
    const byId = new Map(assets.map((/** @type {any} */ a) => [a.asset_id, a]));
    const snap = store.applyOptimisticAssetPatch(ids, patch);
    advanceIfCull();
    renderApp();
    const req = isCull
      ? bridge.cullDecide({
          session_id: 'default',
          decisions: ids.map((id) => ({
            key: id,
            asset_id: id,
            ...patch,
            copy: (patch.flag !== undefined ? patch.flag : byId.get(id)?.flag) !== 'reject',
          })),
          persist_to_catalog: true,
        })
      : bridge.catalogRateFlagLabel({ asset_ids: ids, ...patch });
    req
      .then(() => refreshCatalog())
      .then(renderApp)
      .catch((/** @type {any} */ err) => {
        store.restoreAssetsSnapshot(snap);
        renderApp();
        toast(/** @type {Error} */ (err).message, 'err');
      });
  };
  const lower = e.key.toLowerCase();
  if (e.key === 'ArrowRight' || e.key === 'ArrowDown') {
    const next = assets[Math.min(assets.length - 1, idx + 1)];
    if (next) { store.setSingleSelection(next.asset_id); renderApp(); }
  } else if (e.key === 'ArrowLeft' || e.key === 'ArrowUp') {
    const prev = assets[Math.max(0, idx - 1)];
    if (prev) { store.setSingleSelection(prev.asset_id); renderApp(); }
  } else if (lower === 'g') {
    if (isCull) store.cullSurface = 'grid';
    else store.catalogSurface = 'grid';
    renderApp();
  } else if ((e.key === ' ' || e.key === 'Enter' || lower === 'e') && store.activeAssetId) {
    const target = /** @type {HTMLElement | null} */ (e.target);
    if ((e.key === ' ' || e.key === 'Enter') && target?.closest?.('button, a, summary, input, [role="button"], [role="tab"]')) {
      return;
    }
    if ((e.key === ' ' || e.key === 'Enter') && (store.catalogSurface === 'people' || store.catalogSurface === 'conflicts' || store.catalogSurface === 'links')) {
      return;
    }
    e.preventDefault();
    if (isCull && e.key === ' ') {
      store.cullSurface = 'loupe';
      renderApp();
    } else {
      navigateTo('edit');
    }
  } else if (lower === 'c' && store.activeAssetId) {
    if (isCull) store.cullSurface = 'compare';
    else store.catalogSurface = 'compare';
    renderApp();
  } else if (lower === 'i') {
    store.catalogInspectorOpen = !store.catalogInspectorOpen;
    renderApp();
  } else if (e.key.length === 1 && '012345'.includes(e.key) && store.activeAssetId) {
    applyPatch({ rating: Number(e.key) });
  } else if (e.key.length === 1 && '6789'.includes(e.key) && store.activeAssetId) {
    const map = /** @type {Record<string, string>} */ ({ '6': 'red', '7': 'yellow', '8': 'green', '9': 'blue' });
    applyPatch({ color_label: map[e.key] });
  } else if (['p', 'u', 'x'].includes(lower) && store.activeAssetId) {
    applyPatch({ flag: lower === 'p' ? 'pick' : lower === 'x' ? 'reject' : 'unflagged' });
  }
}
