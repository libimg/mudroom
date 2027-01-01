// @ts-check
import { beginWorking, el, plural, toast } from '../dom.js';
import { icon } from '../icons.js';
import { StatusBadge } from '../components/index.js';
import { renderLoupeDetailView } from '../loupe.js';

let addFaceMode = false;
/** @type {string | null} */
let selectedPersonId = null;
let assignPersonIdDraft = '';
/** @type {Record<string, any[]>} */
const localRegions = {};
/** @type {Record<string, { x: number, y: number, w: number, h: number }>} */
const drawnRects = {};

/**
 * Render the People View:
 * - Named People Grid + Unnamed Clusters Strip
 * - Rename, Merge, Split, Dismiss actions
 * - Shared LoupeDetailView with RegionRect overlay + Add Face drag
 * @param {{
 *   store: import('../state.js').AppStore,
 *   bridge: import('../bridge.js').TransportBridge,
 *   refreshPeople: () => Promise<void>,
 *   refreshCatalog: () => Promise<void>,
 *   rerender: () => void,
 * }} ctx
 * @returns {HTMLElement}
 */
export function renderPeopleView(ctx) {
  const { store, bridge, refreshPeople, refreshCatalog, rerender } = ctx;
  const overview = store.peopleOverview || { people: [], clusters: [] };
  const people = overview.people || [];
  const clusters = (overview.clusters || []).filter((/** @type {any} */ c) => !c.hidden);
  if (people.length > 0 && (!selectedPersonId || !people.some((/** @type {any} */ p) => p.person.id === selectedPersonId))) {
    selectedPersonId = people[0].person.id;
  }
  const selectedPerson = people.find((/** @type {any} */ p) => p.person.id === selectedPersonId) || null;

  const assets = store.assets || [];
  const active = assets.find((a) => a.asset_id === store.activeAssetId) || assets[0] || null;
  if (active && !store.activeAssetId) store.activeAssetId = active.asset_id;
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
        { class: 'row-between', style: { gap: '8px' } },
        el('div', { class: 'row', style: { gap: '8px', minWidth: '0' } },
          el('span', { class: 'avatar-dot' }, initial),
          el('strong', { class: 'truncate' }, p.person.display_name)
        ),
        el('span', { class: 'muted num', style: { fontSize: '11px', flexShrink: '0' } }, `${plural(p.asset_count, 'photo')} \u00b7 ${plural(p.region_count, 'face')}`)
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
          icon('x', 13)
        )
      )
    );
  });

  const splitNameIn = /** @type {HTMLInputElement} */ (el('input', { type: 'text', placeholder: 'Split to new person name...', 'data-testid': 'people-split-name' }));
  const addFaceLabelSpan = el('span', null, '');
  const updateAddFaceLabel = () => {
    const lbl = assignPersonIdDraft.trim() || selectedPerson?.person?.display_name || '';
    addFaceLabelSpan.textContent = addFaceMode ? 'Cancel Draw' : (lbl ? `Add face for ${lbl}` : 'Add unassigned face');
  };
  const assignPersonIn = /** @type {HTMLInputElement} */ (
    el('input', {
      type: 'text',
      value: assignPersonIdDraft,
      placeholder: selectedPerson ? `Assign (${selectedPerson.person.display_name})` : 'Person ID (optional)',
      'data-testid': 'people-region-person-id',
      onInput: () => {
        assignPersonIdDraft = assignPersonIn.value;
        updateAddFaceLabel();
      },
    })
  );
  updateAddFaceLabel();

  const loupeSection = active
    ? el(
        'section',
        { class: 'people-stage studio-stage' },
        el(
          'div',
          { class: 'stage-bar row-between' },
          el('span', { class: 'row', style: { gap: '6px' } },
            icon('faces', 14),
            el('strong', { style: { fontSize: '13px' } }, selectedPerson ? selectedPerson.person.display_name : 'Face Regions')
          ),
          el(
            'div',
            { class: 'ppl-bar' },
            assignPersonIn,
            el(
              'button',
              {
                type: 'button',
                class: `btn btn-sm ${addFaceMode ? 'btn-active' : 'btn-primary'}`,
                'data-testid': 'people-add-face-toggle',
                onClick: () => {
                  addFaceMode = !addFaceMode;
                  rerender();
                },
              },
              icon(addFaceMode ? 'x' : 'plus', 13),
              addFaceLabelSpan
            )
          )
        ),
        renderLoupeDetailView({
          asset: active,
          bridge,
          zoomMode: store.loupeZoom,
          pan: store.loupePan,
          showFaces: true,
          addFaceMode,
          faceRegions,
          people,
          onZoomChange: (z) => {
            store.loupeZoom = z;
            if (z === 'fit') store.loupePan = { x: 0, y: 0 };
            rerender();
          },
          onPanChange: (p) => {
            store.loupePan = p;
          },
          onConfirmRegion: async (reg) => {
            try {
              const pid = reg.subject?.Named || assignPersonIn.value.trim() || people[0]?.person?.id;
              if (!pid) throw new Error('Specify or create a person before confirming');
              const res = await bridge.peopleConfirm({ asset_id: active.asset_id, region_id: reg.id || reg.region_id, person_id: pid });
              store.peopleOverview = res.overview || store.peopleOverview;
              const det = await bridge.assetDetail(active.asset_id);
              store.assetDetails[active.asset_id] = det;
              rerender();
              toast('Confirmed face region', 'ok');
            } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
          },
          onRejectRegion: async (reg) => {
            try {
              const res = await bridge.peopleReject({ asset_id: active.asset_id, region_id: reg.id || reg.region_id, reason: 'not-a-face' });
              store.peopleOverview = res.overview || store.peopleOverview;
              const det = await bridge.assetDetail(active.asset_id);
              store.assetDetails[active.asset_id] = det;
              rerender();
              toast('Rejected face region', 'ok');
            } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
          },
          onAddFaceRect: async (rect) => {
            try {
              addFaceMode = false;
              const pid = assignPersonIn.value.trim() || selectedPersonId || people[0]?.person?.id || undefined;
              const rid = `reg-${Date.now()}`;
              drawnRects[rid] = rect;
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
              await refreshPeople();
              rerender();
              toast('Added face region', 'ok');
            } catch (err) { toast(/** @type {Error} */ (err).message, 'err'); }
          },
        })
      )
    : el('section', { class: 'people-stage studio-stage' }, el('div', { class: 'empty-state muted' }, 'Open or import photos to label faces.'));

  const directoryRail = el(
    'aside',
    { class: 'people-rail studio-rail studio-rail-start' },
    el(
      'div',
      { class: 'rail-section col' },
      el('div', { class: 'rail-header' },
        el('span', { class: 'rail-title num' }, `People (${people.length}) \u00b7 Clusters (${clusters.length})`)
      ),
      ...peopleCards,
      ...clusterCards,
      !peopleCards.length && !clusterCards.length
        ? el('div', { class: 'muted', style: { fontSize: '12px' } }, 'No people or face clusters yet. Draw a face box on the photo to create one.')
        : null
    ),
    faceRegions.length
      ? el(
          'div',
          { class: 'rail-section col' },
          el('span', { class: 'rail-title' }, 'Split Active Face'),
          el('div', { class: 'inline-action-row' },
            splitNameIn,
            el(
              'button',
              {
                type: 'button',
                class: 'btn btn-xs',
                'data-testid': 'people-split-btn',
                onClick: async () => {
                  if (!active || !faceRegions.length) return;
                  const srcPid =
                    selectedPersonId ||
                    (faceRegions[0].subject?.Named ? String(faceRegions[0].subject.Named) : '') ||
                    people[0]?.person?.id;
                  if (!srcPid) {
                    toast('Select or create a named person to split from', 'warn');
                    return;
                  }
                  try {
                    const dname = splitNameIn.value.trim() || 'Split Person';
                    const res = await bridge.peopleSplit({
                      source_person_id: srcPid,
                      target_person_id: `p-split-${Date.now()}`,
                      target_display_name: dname,
                      regions: [{ asset_id: active.asset_id, region_id: faceRegions[0].id || faceRegions[0].region_id }],
                    });
                    store.peopleOverview = res.overview || store.peopleOverview;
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
      : null
  );

  return el('div', { class: 'people-layout', 'data-testid': 'view-people' }, directoryRail, loupeSection);
}
