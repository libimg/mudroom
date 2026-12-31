// @ts-check
import { beginWorking, closeModal, colorLabelHex, el, openModal, plural, toast } from '../dom.js';
import { renderCompareView, renderContactSheetGrid, renderLoupeDetailView } from '../loupe.js';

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
          row.classList.remove('drop-ok', 'drop-bad');
        },
        onDrop: async (/** @type {DragEvent} */ e) => {
          e.preventDefault();
          row.classList.remove('drop-ok', 'drop-bad');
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
      el('span', { class: 'truncate' }, node.label || node.path),
      el(
        'span',
        { class: 'row', style: { gap: '4px', flexShrink: '0' } },
        node.auto_pending_count > 0 ? el('span', { class: 'badge badge-warn' }, `${node.auto_pending_count} auto`) : null,
        el('span', { class: 'muted' }, String(node.subtree_count ?? node.direct_count ?? 0))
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
    { class: 'card col', 'data-testid': 'tag-explorer-card' },
    el(
      'div',
      { class: 'card-title' },
      el('span', null, 'Tag Hierarchy'),
      el('div', { class: 'row', style: { gap: '4px' } },
        store.selectedTag ? el('button', { type: 'button', class: 'btn btn-sm btn-ghost', onClick: () => { store.selectedTag = ''; runSearch(); } }, 'Clear') : null,
        el('button', { type: 'button', class: 'btn btn-sm', 'data-testid': 'tag-crud-open-btn', onClick: openTagCrudModal }, 'Edit Tree')
      )
    ),
    el(
      'div',
      { class: 'tree-list' },
      ...(store.tagTree || []).flatMap((n) => renderTagNode(n, 0)),
      !(store.tagTree || []).length ? el('div', { class: 'muted' }, 'No hierarchical tags yet.') : null
    )
  );

  const openNewCollectionModal = (/** @type {'static' | 'smart' | 'container'} */ defaultType, /** @type {string} */ defaultQuery = '') => {
    const colName = /** @type {HTMLInputElement} */ (el('input', { type: 'text', placeholder: 'Portfolio 2026', 'data-testid': 'collection-name-input' }));
    const colType = /** @type {HTMLSelectElement} */ (
      el(
        'select',
        { 'data-testid': 'collection-type-select' },
        el('option', { value: 'static', selected: defaultType === 'static' }, 'Static Album'),
        el('option', { value: 'smart', selected: defaultType === 'smart' }, 'Smart Collection (DSL)'),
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
      class: 'card col',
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
      { class: 'card-title' },
      el('span', null, 'Collections'),
      el('button', { type: 'button', class: 'btn btn-sm', 'data-testid': 'collection-new-btn', onClick: () => openNewCollectionModal('static') }, '+ New')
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
          el('span', { class: 'truncate' }, `${c.name}`),
          el(
            'span',
            { class: 'row', style: { gap: '4px' } },
            el('span', { class: 'muted' }, String(c.asset_count ?? 0)),
            el(
              'button',
              {
                type: 'button',
                class: 'btn btn-ghost btn-sm',
                style: { minHeight: '20px', padding: '0 4px' },
                onClick: async (/** @type {MouseEvent} */ ev) => {
                  ev.stopPropagation();
                  await bridge.deleteCollection(c.id);
                  if (store.selectedCollection === c.name) store.selectedCollection = '';
                  await refreshCatalog();
                },
              },
              '\u00d7'
            )
          )
        );
      }),
      !(store.collections || []).length ? el('div', { class: 'muted' }, 'Drop tag here for Smart Collection or click + New.') : null
    )
  );

  const leftPane = el('aside', { class: 'catalog-sidebar' }, tagExplorerCard, collectionsCard);

  // --- CENTER PANE: Search DSL + Surface + Publish ---
  const searchInput = /** @type {HTMLInputElement} */ (
    el('input', {
      type: 'search',
      value: store.searchQuery,
      placeholder: 'SEARCH_DSL (e.g. rating:>=4 flag:pick tag:Japan person:Alice)',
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

  const searchBar = el(
    'div',
    { class: 'card col' },
    el(
      'div',
      { class: 'row' },
      el('div', { style: { flex: '1 1 240px', minWidth: '0' } }, searchInput),
      el('button', { type: 'button', class: 'btn btn-primary btn-sm', 'data-testid': 'catalog-search-btn', onClick: () => runSearch(searchInput.value) }, 'Search'),
      el('button', { type: 'button', class: 'btn btn-sm', 'data-testid': 'smart-collection-1click-btn', onClick: () => openNewCollectionModal('smart', searchInput.value.trim() || '*') }, '+ Smart Collection'),
      el('button', { type: 'button', class: 'btn btn-sm', 'data-testid': 'catalog-publish-btn', onClick: openPublishModal }, 'Publish')
    ),
    el(
      'div',
      { class: 'row-between' },
      el('span', { class: 'muted' }, `${plural(assets.length, 'asset')} \u00b7 ${selectedIds.length} selected`),
      el(
        'div',
        { class: 'row' },
        el('button', { type: 'button', class: `btn btn-sm ${store.catalogSurface === 'grid' ? 'btn-active' : ''}`, 'data-testid': 'catalog-grid-tab-btn', onClick: () => { store.catalogSurface = 'grid'; rerender(); } }, 'Grid'),
        el('button', { type: 'button', class: `btn btn-sm ${store.catalogSurface === 'loupe' ? 'btn-active' : ''}`, onClick: () => { store.catalogSurface = 'loupe'; rerender(); } }, 'Loupe'),
        el('button', { type: 'button', class: `btn btn-sm ${store.catalogSurface === 'compare' ? 'btn-active' : ''}`, onClick: () => { store.catalogSurface = 'compare'; rerender(); } }, 'Compare'),
        el('button', {
          type: 'button',
          class: `btn btn-sm ${store.catalogSurface === 'links' ? 'btn-active' : ''}`,
          'data-testid': 'catalog-links-tab-btn',
          onClick: async () => {
            store.catalogSurface = 'links';
            try {
              const res = await bridge.listLinks();
              store.links = res.suggestions || res.links || [];
            } catch {
              // Keep existing links.
            }
            rerender();
          },
        }, `Links (${pendingLinks.length})`)
      )
    )
  );

  let centerSurface;
  if (store.catalogSurface === 'loupe' && active) {
    const detail = store.assetDetails[active.asset_id];
    centerSurface = renderLoupeDetailView({
      asset: active,
      bridge,
      faceRegions: detail?.face_regions || [],
      onClose: () => { store.catalogSurface = 'grid'; rerender(); },
    });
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
              { class: 'card col', 'data-testid': `link-suggestion-${s.id}` },
              el('div', { class: 'row-between' }, el('strong', null, `${s.action} (${Math.round((s.confidence || 0) * 100)}%)`), el('span', { class: 'badge' }, s.status)),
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
        : [el('div', { class: 'card muted' }, 'No pending Tier-3 link suggestions.')])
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
        { class: 'card row-between', style: { borderColor: 'var(--err)', color: 'var(--err)' }, 'data-testid': 'catalog-error-banner' },
        el('span', null, catalogBannerError),
        el('button', { type: 'button', class: 'btn btn-sm', onClick: () => { catalogBannerError = null; rerender(); } }, 'Dismiss')
      )
    : null;

  const centerPane = el('section', { class: 'catalog-center' }, searchBar, bannerNode, centerSurface);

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

  const addTagInput = /** @type {HTMLInputElement} */ (el('input', { type: 'text', placeholder: 'Add tag (e.g. Place|Kyoto)', 'data-testid': 'inspector-tag-input' }));
  const colAssignSel = /** @type {HTMLSelectElement} */ (
    el('select', { 'data-testid': 'inspector-collection-select' }, ...(store.collections || []).map((c) => el('option', { value: c.id }, c.name)))
  );

  const rightPane = el(
    'aside',
    { class: 'catalog-inspector', 'data-testid': 'catalog-inspector' },
    el(
      'div',
      { class: 'card col' },
      el('div', { class: 'card-title' }, el('span', null, `Inspector (${selectedIds.length} selected)`), active ? el('button', { type: 'button', class: 'btn btn-sm btn-primary', 'data-testid': 'inspector-open-edit-btn', onClick: () => onOpenEdit(active.asset_id) }, 'Edit') : null),
      active
        ? el(
            'div',
            { class: 'col' },
            el('div', { class: 'truncate' }, el('strong', null, active.primary_filename || active.short_id)),
            el('div', { class: 'muted mono' }, [active.camera_make, active.camera_model, active.lens].filter(Boolean).join(' · ') || 'No camera EXIF'),
            el('div', { class: 'muted' }, 'Rating'),
            el(
              'div',
              { class: 'row', style: { gap: '4px' } },
              ...[0, 1, 2, 3, 4, 5].map((r) =>
                el(
                  'button',
                  {
                    type: 'button',
                    class: `btn btn-sm ${active.rating === r ? 'btn-active' : ''}`,
                    'data-testid': `inspector-rating-${r}`,
                    onClick: () => mutateSelection({ rating: r }),
                  },
                  r === 0 ? '0' : `${r}\u2605`
                )
              )
            ),
            el('div', { class: 'muted' }, 'Pick Flag'),
            el(
              'div',
              { class: 'row', style: { gap: '4px' } },
              el('button', { type: 'button', class: `btn btn-sm ${active.flag === 'pick' ? 'btn-active' : ''}`, 'data-testid': 'inspector-flag-pick', onClick: () => mutateSelection({ flag: 'pick' }) }, 'Pick'),
              el('button', { type: 'button', class: `btn btn-sm ${!active.flag || active.flag === 'none' || active.flag === 'unflagged' ? 'btn-active' : ''}`, 'data-testid': 'inspector-flag-unflagged', onClick: () => mutateSelection({ flag: 'unflagged' }) }, 'Unflag'),
              el('button', { type: 'button', class: `btn btn-sm ${active.flag === 'reject' ? 'btn-danger' : ''}`, 'data-testid': 'inspector-flag-reject', onClick: () => mutateSelection({ flag: 'reject' }) }, 'Reject')
            ),
            el('div', { class: 'muted' }, 'Color Label'),
            el(
              'div',
              { class: 'row', style: { gap: '6px' } },
              ...['red', 'yellow', 'green', 'blue', 'purple'].map((lbl) =>
                el('button', {
                  type: 'button',
                  class: `btn btn-sm ${active.color_label === lbl ? 'btn-active' : ''}`,
                  title: lbl,
                  'data-testid': `inspector-color-${lbl}`,
                  onClick: () => mutateSelection({ color_label: active.color_label === lbl ? null : lbl }),
                }, el('span', { class: 'color-dot', style: { background: colorLabelHex(lbl) } }), lbl)
              )
            ),
            el('div', { class: 'muted' }, 'Tags'),
            el(
              'div',
              { class: 'row', style: { gap: '4px' } },
              ...(active.tags || []).map((/** @type {string} */ t) =>
                el(
                  'span',
                  { class: 'badge' },
                  t,
                  el('button', { type: 'button', class: 'btn btn-ghost btn-sm', style: { minHeight: '16px', padding: '0 3px' }, onClick: () => mutateSelection({ remove_tags: [t] }) }, '\u00d7')
                )
              )
            ),
            el(
              'div',
              { class: 'row' },
              el('div', { style: { flex: '1 1 120px' } }, addTagInput),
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
              }, '+ Tag')
            ),
            (store.collections || []).length
              ? el(
                  'div',
                  { class: 'row' },
                  el('div', { style: { flex: '1 1 120px' } }, colAssignSel),
                  el('button', { type: 'button', class: 'btn btn-sm', 'data-testid': 'inspector-add-col-btn', onClick: () => mutateSelection({ add_collections: [colAssignSel.value] }) }, '+ Col')
                )
              : null
          )
        : el('div', { class: 'muted' }, 'Select an asset to inspect or mutate.')
    )
  );

  return el('div', { class: 'catalog-layout', 'data-testid': 'view-catalog' }, leftPane, centerPane, rightPane);
}
