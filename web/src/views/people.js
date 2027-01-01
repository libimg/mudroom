// @ts-check
import { beginWorking, el, openModal, plural, toast } from '../dom.js';
import { icon } from '../icons.js';
import { StatusBadge } from '../components/index.js';
import { renderLoupeDetailView } from '../loupe.js';

let addFaceMode = false;
/** @type {string | null} */
let selectedPersonId = null;
/** @type {string} */
let lastSyncedFilterPersonId = '';
/** @type {string | null} */
let selectedRegionId = null;
let assignPersonIdDraft = '';
/** @type {Record<string, any[]>} */
const localRegions = {};
/** @type {Record<string, { x: number, y: number, w: number, h: number }>} */
const drawnRects = {};

/**
 * Compute synchronized face-region & selected-person state for an asset.
 * Shared between the Library People view and the Detail/Edit Faces inspector.
 * @param {import('../state.js').AppStore} store
 * @param {any} active
 */
export function getPeopleLoupeState(store, active) {
  const overview = store.peopleOverview || { people: [], clusters: [] };
  const people = overview.people || [];
  const clusters = (overview.clusters || []).filter((/** @type {any} */ c) => !c.hidden);
  const filterPid = store.selectedPersonId || '';
  if (filterPid !== lastSyncedFilterPersonId) {
    lastSyncedFilterPersonId = filterPid;
    if (filterPid && people.some((/** @type {any} */ p) => p.person.id === filterPid)) {
      selectedPersonId = filterPid;
    }
  }
  if (!people.length) {
    selectedPersonId = null;
  } else if (!selectedPersonId || !people.some((/** @type {any} */ p) => p.person.id === selectedPersonId)) {
    selectedPersonId = (filterPid && people.some((/** @type {any} */ p) => p.person.id === filterPid)) ? filterPid : people[0].person.id;
  }
  const selectedPerson = people.find((/** @type {any} */ p) => p.person.id === selectedPersonId) || null;
  const activeDetail = active ? store.assetDetails[active.asset_id] : null;
  const overviewRegions = active ? (overview.asset_regions?.[active.asset_id] || []) : [];
  const rawServerRegions = overviewRegions.length
    ? overviewRegions
    : (activeDetail?.face_regions || active?.face_regions || []);
  const serverRegions = rawServerRegions.map((/** @type {any} */ r) => {
    const rid = r.id || r.region_id;
    const cachedRect = rid ? drawnRects[rid] : null;
    const isFullFrame = r.rect && r.rect.x === 0 && r.rect.y === 0 && r.rect.w === 1 && r.rect.h === 1;
    return (cachedRect && isFullFrame) ? { ...r, rect: cachedRect } : r;
  });
  const faceRegions = serverRegions.length ? serverRegions : (active ? (localRegions[active.asset_id] || []) : []);
  const activeRegion = faceRegions.find((/** @type {any} */ r) => (r.id || r.region_id) === selectedRegionId) || faceRegions[0] || null;
  const activeRegionId = activeRegion ? (activeRegion.id || activeRegion.region_id) : null;
  if (!faceRegions.length) selectedRegionId = null;
  else if (activeRegionId !== selectedRegionId) selectedRegionId = activeRegionId;
  return { overview, people, clusters, selectedPerson, faceRegions, activeRegion, activeRegionId, addFaceMode };
}

/**
 * Shared face-region & people actions handler for LoupeDetailView.
 * @param {{
 *   store: import('../state.js').AppStore,
 *   bridge: import('../bridge.js').TransportBridge,
 *   active: any,
 *   people: any[],
 *   refreshPeople: () => Promise<void>,
 *   rerender: () => void,
 * }} ctx
 */
export function buildFaceRegionHandlers(ctx) {
  const { store, bridge, active, people, refreshPeople, rerender } = ctx;
  return {
    onSelectRegion: (/** @type {any} */ reg) => {
      selectedRegionId = reg.id || reg.region_id;
      const namedPid = reg.subject?.Named ? String(reg.subject.Named) : '';
      if (namedPid) selectedPersonId = namedPid;
      rerender();
    },
    onConfirmRegion: async (/** @type {any} */ reg) => {
      try {
        const pid = reg.subject?.Named || assignPersonIdDraft.trim() || selectedPersonId || people[0]?.person?.id;
        if (!pid) throw new Error('Specify or create a person before confirming');
        const res = await bridge.peopleConfirm({ asset_id: active.asset_id, region_id: reg.id || reg.region_id, person_id: pid });
        store.peopleOverview = res.overview || store.peopleOverview;
        const det = await bridge.assetDetail(active.asset_id);
        store.assetDetails[active.asset_id] = det;
        rerender();
        toast('Confirmed face region', 'ok');
      } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
    },
    onRejectRegion: async (/** @type {any} */ reg) => {
      try {
        const res = await bridge.peopleReject({ asset_id: active.asset_id, region_id: reg.id || reg.region_id, reason: 'not-a-face' });
        store.peopleOverview = res.overview || store.peopleOverview;
        const det = await bridge.assetDetail(active.asset_id);
        store.assetDetails[active.asset_id] = det;
        rerender();
        toast('Rejected face region', 'ok');
      } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
    },
    onAddFaceRect: async (/** @type {{ x: number, y: number, w: number, h: number }} */ rect) => {
      try {
        addFaceMode = false;
        const pid = assignPersonIdDraft.trim() || selectedPersonId || undefined;
        const rid = `reg-${Date.now()}`;
        drawnRects[rid] = rect;
        selectedRegionId = rid;
        const res = await bridge.peopleRegion({
          asset_id: active.asset_id,
          region_id: rid,
          person_id: pid,
          display_name: pid || undefined,
          rect,
        });
        localRegions[active.asset_id] = [
          ...(localRegions[active.asset_id] || []),
          { region_id: rid, rect, display_name: pid || 'Face', subject: pid ? { Named: pid } : 'Unassigned' },
        ];
        store.peopleOverview = res.overview || store.peopleOverview;
        const det = await bridge.assetDetail(active.asset_id);
        store.assetDetails[active.asset_id] = det;
        assignPersonIdDraft = '';
        await refreshPeople();
        rerender();
        toast('Added face region', 'ok');
      } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
    },
  };
}

/**
 * Build directory & face-split/merge sections shared by Library People view and Detail/Edit Faces tab.
 * @param {{
 *   store: import('../state.js').AppStore,
 *   bridge: import('../bridge.js').TransportBridge,
 *   refreshPeople: () => Promise<void>,
 *   refreshCatalog: () => Promise<void>,
 *   rerender: () => void,
 *   includeDrawControls?: boolean,
 * }} ctx
 */
export function buildPeopleSections(ctx) {
  const { store, bridge, refreshCatalog, rerender, includeDrawControls = false } = ctx;
  const assets = store.assets || [];
  const active = assets.find((a) => a.asset_id === store.activeAssetId) || assets[0] || null;
  if (active && !store.activeAssetId) store.activeAssetId = active.asset_id;
  const { people, clusters, selectedPerson, faceRegions, activeRegion, activeRegionId } = getPeopleLoupeState(store, active);

  const mergeSrc = /** @type {HTMLSelectElement} */ (
    el('select', { 'data-testid': 'people-merge-src' }, ...people.map((p) => el('option', { value: p.person.id }, `${p.person.display_name} (${p.person.id})`)))
  );
  const mergeDst = /** @type {HTMLSelectElement} */ (
    el('select', { 'data-testid': 'people-merge-dst' }, ...people.map((p) => el('option', { value: p.person.id }, `${p.person.display_name} (${p.person.id})`)))
  );

  const peopleCards = people.map((p) => {
    const pid = p.person.id;
    const initial = (p.person.display_name || '?').trim().slice(0, 1).toUpperCase();
    const isSel = selectedPersonId === pid;
    const renameIn = /** @type {HTMLInputElement} */ (
      el('input', { type: 'text', value: p.person.display_name, 'data-testid': `person-name-input-${pid}` })
    );
    return el(
      'div',
      {
        class: `person-row col ${isSel ? 'selected' : ''}`,
        'data-testid': `person-card-${pid}`,
        onClick: () => {
          if (!isSel) {
            selectedPersonId = pid;
            rerender();
          }
        },
      },
      el(
        'div',
        { class: 'row', style: { gap: '8px', flexWrap: 'nowrap', minWidth: '0' } },
        el('span', { class: 'avatar-dot' }, initial),
        el('div', { class: 'col', style: { gap: '1px', minWidth: '0', flex: '1 1 auto' } },
          el('strong', { class: 'truncate', style: { fontSize: '13px', fontWeight: '600' } }, p.person.display_name),
          el('span', { class: 'muted num', style: { fontSize: '11px' } }, `${plural(p.asset_count, 'photo')} \u00b7 ${plural(p.region_count, 'face')}`)
        )
      ),
      isSel
        ? el(
            'div',
            { class: 'inline-action-row', onClick: (/** @type {MouseEvent} */ ev) => ev.stopPropagation() },
            renameIn,
            el(
              'button',
              {
                type: 'button',
                class: 'btn btn-xs',
                'data-testid': `person-rename-btn-${pid}`,
                onClick: async (/** @type {MouseEvent} */ ev) => {
                  const nextName = renameIn.value.trim();
                  if (!nextName) {
                    toast('Enter a display name', 'warn');
                    return;
                  }
                  const w = beginWorking('Renaming person...', /** @type {HTMLElement} */ (ev.currentTarget));
                  try {
                    const res = await bridge.peopleRename({
                      person_id: pid,
                      display_name: nextName,
                    });
                    store.peopleOverview = res.overview || store.peopleOverview;
                    if (store.activeAssetId) {
                      delete localRegions[store.activeAssetId];
                      store.assetDetails[store.activeAssetId] = await bridge.assetDetail(store.activeAssetId);
                    }
                    await refreshCatalog();
                    rerender();
                    w.done('Person renamed', 'ok');
                  } catch (err) { w.fail(err); }
                },
              },
              'Rename'
            )
          )
        : null
    );
  });

  const clusterCards = clusters.map((c) => {
    const cid = c.cluster_id;
    const nameIn = /** @type {HTMLInputElement} */ (
      el('input', { type: 'text', placeholder: 'Name this person...', 'data-testid': `cluster-name-input-${cid}` })
    );
    return el(
      'div',
      { class: 'person-row col', 'data-testid': `cluster-card-${cid}` },
      el(
        'div',
        { class: 'row-between' },
        el('strong', { class: 'mono', style: { fontSize: '12px' } }, cid),
        StatusBadge({ text: plural(c.region_count, 'face'), tone: 'warn', className: 'num' })
      ),
      el(
        'div',
        { class: 'ppl-ca' },
        nameIn,
        el(
          'button',
          {
            type: 'button',
            class: 'btn btn-sm',
            'data-testid': `cluster-name-btn-${cid}`,
            onClick: async () => {
              try {
                const res = await bridge.peopleNameCluster({
                  cluster_id: cid,
                  person_id: `p-${String(cid).replace(/[^a-zA-Z0-9_-]/g, '')}`,
                  display_name: nameIn.value.trim(),
                });
                store.peopleOverview = res.overview || store.peopleOverview;
                await refreshCatalog();
                rerender();
                toast('Cluster named', 'ok');
              } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
            },
          },
          'Name'
        ),
        el(
          'button',
          {
            type: 'button',
            class: 'btn btn-sm btn-danger',
            title: 'Dismiss cluster',
            'aria-label': 'Dismiss cluster',
            'data-testid': `cluster-dismiss-btn-${cid}`,
            onClick: async () => {
              try {
                const res = await bridge.peopleDismiss({ cluster_id: cid });
                store.peopleOverview = res.overview || store.peopleOverview;
                rerender();
                toast('Cluster dismissed', 'ok');
              } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
            },
          },
          icon('x', 14)
        )
      )
    );
  });

  const isMobile = store.breakpoint === 'mobile';
  const splitNameIn = /** @type {HTMLInputElement} */ (el('input', { type: 'text', placeholder: 'New person name\u2026', 'data-testid': 'people-split-name' }));
  const addFaceLabelSpan = el('span', null, '');
  const updateAddFaceLabel = () => {
    const lbl = assignPersonIdDraft.trim() || selectedPerson?.person?.display_name || '';
    addFaceLabelSpan.textContent = addFaceMode ? 'Cancel Draw' : (lbl ? `Add face for ${lbl}` : 'Add unassigned face');
  };
  const assignPersonIn = /** @type {HTMLInputElement} */ (
    el('input', {
      type: 'text',
      value: assignPersonIdDraft,
      placeholder: 'Assign person\u2026',
      title: selectedPerson ? `Assign (${selectedPerson.person.display_name})` : 'Person ID or name (optional)',
      'data-testid': 'people-region-person-id',
      onInput: () => {
        assignPersonIdDraft = assignPersonIn.value;
        updateAddFaceLabel();
      },
    })
  );
  updateAddFaceLabel();

  const buildDirectorySections = () => [
    selectedPerson
      ? el(
          'div',
          { class: 'ppl-selected-head row-between', 'data-testid': 'people-selected-head' },
          el('div', { class: 'row', style: { gap: '8px', minWidth: '0' } },
            el('span', { class: 'avatar-dot' }, (selectedPerson.person.display_name || '?').trim().slice(0, 1).toUpperCase()),
            el('strong', { class: 'truncate' }, selectedPerson.person.display_name)
          ),
          el('span', { class: 'muted num', style: { fontSize: '11px', flexShrink: '0' } }, `${plural(selectedPerson.asset_count, 'photo')} · ${plural(selectedPerson.region_count, 'face')}`)
        )
      : null,
    el(
      'div',
      { class: 'rail-section col' },
      el('div', { class: 'rail-header' },
        el('span', { class: 'rail-title num' }, `People (${people.length}) · Clusters (${clusters.length})`)
      ),
      ...peopleCards,
      ...clusterCards,
      !peopleCards.length && !clusterCards.length
        ? el('div', { class: 'muted', style: { fontSize: '12px' } }, 'No people or face clusters yet. Draw a face box on the photo to create one.')
        : null
    ),
    faceRegions.length && activeRegion
      ? el(
          'div',
          { class: 'rail-section col' },
          el('span', { class: 'rail-title' }, `Split Selected Face${activeRegion.display_name ? ` (${activeRegion.display_name})` : ''}`),
          el('div', { class: 'inline-action-row' },
            splitNameIn,
            el(
              'button',
              {
                type: 'button',
                class: 'btn btn-xs',
                'data-testid': 'people-split-btn',
                onClick: async () => {
                  if (!active || !activeRegion) return;
                  const srcPid =
                    (activeRegion.subject?.Named ? String(activeRegion.subject.Named) : '') ||
                    selectedPersonId ||
                    people[0]?.person?.id;
                  if (!srcPid) {
                    toast('Select or create a named person to split from', 'warn');
                    return;
                  }
                  try {
                    const dname = splitNameIn.value.trim() || 'Split Person';
                    const targetPid = `p-split-${Date.now()}`;
                    const res = await bridge.peopleSplit({
                      source_person_id: srcPid,
                      target_person_id: targetPid,
                      target_display_name: dname,
                      regions: [{ asset_id: active.asset_id, region_id: activeRegion.id || activeRegion.region_id }],
                    });
                    store.peopleOverview = res.overview || store.peopleOverview;
                    const created = (store.peopleOverview?.people || []).find((/** @type {any} */ p) => p.person?.id === targetPid || p.person?.display_name === dname);
                    if (created?.person?.id) selectedPersonId = created.person.id;
                    delete localRegions[active.asset_id];
                    store.assetDetails[active.asset_id] = await bridge.assetDetail(active.asset_id);
                    await refreshCatalog();
                    rerender();
                    toast('Split face to new person', 'ok');
                  } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
                },
              },
              'Split'
            )
          )
        )
      : null,
    people.length >= 2
      ? el(
          'details',
          { class: 'rail-section ed-details' },
          el('summary', null, 'Merge People'),
          el('div', { class: 'col', style: { gap: '6px' } },
            mergeSrc,
            mergeDst,
            el(
              'button',
              {
                type: 'button',
                class: 'btn btn-sm',
                'data-testid': 'people-merge-btn',
                onClick: async () => {
                  try {
                    const res = await bridge.peopleMerge({ source_person_id: mergeSrc.value, target_person_id: mergeDst.value });
                    store.peopleOverview = res.overview || store.peopleOverview;
                    await refreshCatalog();
                    rerender();
                    toast('Merged people', 'ok');
                  } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
                },
              },
              'Merge People'
            )
          )
        )
      : null,
  ].filter(Boolean);

  const addFaceBtn = el(
    'button',
    {
      type: 'button',
      class: `btn btn-xs ${addFaceMode ? 'btn-active' : 'btn-primary'}`,
      'data-testid': 'people-add-face-toggle',
      onClick: () => {
        addFaceMode = !addFaceMode;
        rerender();
      },
    },
    icon(addFaceMode ? 'x' : 'plus', 14),
    addFaceLabelSpan
  );

  const directorySections = buildDirectorySections();
  return {
    people,
    clusters,
    selectedPerson,
    faceRegions,
    activeRegion,
    activeRegionId,
    active,
    assignPersonIn,
    addFaceBtn,
    sections: includeDrawControls && active
      ? [
          el(
            'div',
            { class: 'rail-section col', style: { gap: '8px' }, 'data-testid': 'faces-draw-controls' },
            el('span', { class: 'rail-title' }, `Face Regions (${faceRegions.length})`),
            el('div', { class: 'inline-action-row' }, assignPersonIn, addFaceBtn)
          ),
          ...directorySections,
        ]
      : directorySections,
    directorySections,
    buildDirectorySections,
  };
}

/**
 * Render the People & Faces inspector tab inside Detail / Edit View.
 * @param {{
 *   store: import('../state.js').AppStore,
 *   bridge: import('../bridge.js').TransportBridge,
 *   refreshPeople: () => Promise<void>,
 *   refreshCatalog: () => Promise<void>,
 *   rerender: () => void,
 * }} ctx
 * @returns {HTMLElement}
 */
export function renderFacesInspector(ctx) {
  const { sections } = buildPeopleSections({ ...ctx, includeDrawControls: true });
  return el('div', { class: 'col', style: { gap: '0' }, 'data-testid': 'edit-card-faces' }, .../** @type {Node[]} */ (sections));
}

/**
 * Render the People Workspace (embedded inside Library when managing people/clusters):
 * - Named People Directory + Unnamed Clusters Strip
 * - Rename, Merge, Split, Dismiss actions
 * - Shared LoupeDetailView with RegionRect overlay + Add Face drag
 * @param {{
 *   store: import('../state.js').AppStore,
 *   bridge: import('../bridge.js').TransportBridge,
 *   refreshPeople: () => Promise<void>,
 *   refreshCatalog: () => Promise<void>,
 *   rerender: () => void,
 *   onClose?: () => void,
 * }} ctx
 * @returns {HTMLElement}
 */
export function renderPeopleView(ctx) {
  const { store, bridge, refreshPeople, rerender, onClose } = ctx;
  const { people, clusters, faceRegions, activeRegionId, active, assignPersonIn, addFaceBtn, directorySections, buildDirectorySections } = buildPeopleSections(ctx);
  const isMobile = store.breakpoint === 'mobile';

  const livePeopleSheet = isMobile ? document.querySelector('[data-testid="people-sheet-body"]') : null;
  if (livePeopleSheet) {
    livePeopleSheet.replaceChildren(.../** @type {Node[]} */ (directorySections));
  }

  const openPeopleSheet = () => {
    openModal({
      title: `People (${people.length}) \u00b7 Clusters (${clusters.length})`,
      testId: 'people-directory-sheet',
      variant: 'sheet',
      body: el('div', { class: 'col', 'data-testid': 'people-sheet-body' }, .../** @type {Node[]} */ (buildDirectorySections())),
    });
  };

  const topBarExtra = el(
    'div',
    { class: 'ppl-topbar-draw' },
    isMobile
      ? el(
          'button',
          { type: 'button', class: 'btn btn-xs', 'data-testid': 'people-directory-btn', onClick: openPeopleSheet },
          icon('people', 14),
          el('span', { class: 'num' }, `People (${people.length})`)
        )
      : null,
    assignPersonIn,
    addFaceBtn
  );

  const handlers = buildFaceRegionHandlers({ store, bridge, active, people, refreshPeople, rerender });

  const loupeSection = active
    ? el(
        'section',
        { class: 'people-stage studio-stage' },
        renderLoupeDetailView({
          asset: active,
          bridge,
          zoomMode: store.loupeZoom,
          pan: store.loupePan,
          showFaces: true,
          addFaceMode,
          faceRegions,
          selectedRegionId: activeRegionId,
          topBarExtra,
          people,
          ...handlers,
          onZoomChange: (z) => {
            store.loupeZoom = z;
            if (z === 'fit') store.loupePan = { x: 0, y: 0 };
            rerender();
          },
          onPanChange: (p) => {
            store.loupePan = p;
          },
          onClose,
        })
      )
    : el(
        'section',
        { class: 'people-stage studio-stage' },
        el(
          'div',
          { class: 'empty-state col', style: { alignItems: 'center', gap: '10px' } },
          el('div', { class: 'muted' }, 'Open or import photos to label faces.'),
          onClose
            ? el('button', { type: 'button', class: 'btn btn-sm', 'data-testid': 'people-back-library-btn', onClick: onClose }, '\u2190 Library')
            : null
        )
      );

  const directoryRail = !isMobile
    ? el(
        'aside',
        { class: 'people-rail studio-rail studio-rail-start' },
        .../** @type {Node[]} */ (directorySections)
      )
    : null;

  return el('div', { class: 'people-layout', 'data-testid': 'view-people' }, directoryRail, loupeSection);
}
