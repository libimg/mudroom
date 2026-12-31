// @ts-check
import { el, colorLabelHex } from './dom.js';

/**
 * Shared ContactSheetGrid across I/O -> Cull and Catalog.
 * @param {{
 *   assets: any[],
 *   store: import('./state.js').AppStore,
 *   bridge: import('./bridge.js').TransportBridge,
 *   hostMode: 'io_cull' | 'catalog',
 *   onOpenLoupe?: (asset: any) => void,
 *   onDropTag?: (tagPath: string, assetIds: string[]) => void,
 *   onSelectionChange?: () => void,
 * }} opts
 * @returns {HTMLElement}
 */
export function renderContactSheetGrid(opts) {
  const { assets, store, bridge, hostMode, onOpenLoupe, onDropTag, onSelectionChange } = opts;
  if (!assets.length) {
    return el(
      'div',
      { class: 'card muted', 'data-testid': `${hostMode}-empty-grid` },
      hostMode === 'io_cull'
        ? 'No items queued for culling. Click "Run Now" on a Watcher or open Library assets.'
        : 'No assets match the current filter or search query.'
    );
  }

  const MAX_RENDERED = 240;
  const visible = assets.slice(0, MAX_RENDERED);
  const grid = el('div', {
    class: 'contact-grid',
    role: 'grid',
    'aria-label': hostMode === 'io_cull' ? 'Cull contact sheet' : 'Catalog contact sheet',
    'data-testid': `${hostMode}-contact-grid`,
  });

  for (const asset of visible) {
    const id = asset.asset_id;
    const isActive = store.activeAssetId === id;
    const isSelected = store.selectedIds.has(id);
    const flag = (asset.flag || 'unflagged').toLowerCase();
    const cls = [
      'tile',
      isActive ? 'active' : '',
      isSelected ? 'selected' : '',
      flag === 'reject' ? 'rejected' : '',
    ]
      .filter(Boolean)
      .join(' ');

    const img = el('img', {
      src: bridge.mediaUrl('thumb', id),
      alt: asset.primary_filename || asset.short_id || id,
      loading: 'lazy',
      decoding: 'async',
    });
    const fallbackEl = el('div', { class: 'tile-fallback', hidden: true }, 'No preview');
    img.addEventListener('error', () => {
      img.hidden = true;
      fallbackEl.hidden = false;
    });

    const onlineCount = (asset.locations || []).filter((/** @type {any} */ l) => l.present).length;
    const dotColor = colorLabelHex(asset.color_label);
    const stars = asset.rating > 0 ? '\u2605'.repeat(Math.min(5, asset.rating)) : '';

    const tile = el(
      'div',
      {
        class: cls,
        role: 'gridcell',
        tabindex: '0',
        draggable: true,
        dataset: { assetId: id },
        'data-testid': `asset-tile-${asset.short_id || id.slice(0, 8)}`,
        onClick: (/** @type {MouseEvent} */ e) => {
          store.selectAssetClick(id, e.shiftKey, e.ctrlKey || e.metaKey, assets);
          if (onSelectionChange) onSelectionChange();
        },
        onDblClick: () => {
          store.setSingleSelection(id);
          if (onOpenLoupe) onOpenLoupe(asset);
        },
        onDragStart: (/** @type {DragEvent} */ e) => {
          if (!store.selectedIds.has(id)) {
            store.setSingleSelection(id);
          }
          const ids = store.getSelectedAssetIds();
          e.dataTransfer?.setData('application/x-mudroom-drag', JSON.stringify({ type: 'assets', asset_ids: ids }));
          e.dataTransfer?.setData('text/plain', ids.join(','));
        },
        onDragOver: (/** @type {DragEvent} */ e) => {
          e.preventDefault();
        },
        onDrop: (/** @type {DragEvent} */ e) => {
          e.preventDefault();
          const raw = e.dataTransfer?.getData('application/x-mudroom-drag');
          if (!raw || !onDropTag) return;
          try {
            const payload = JSON.parse(raw);
            if (payload.type === 'tag' && payload.path) {
              const targetIds = store.selectedIds.has(id) ? store.getSelectedAssetIds() : [id];
              onDropTag(payload.path, targetIds);
            }
          } catch {
            // Ignore non-mudroom drags.
          }
        },
      },
      el(
        'div',
        { class: 'tile-media' },
        img,
        fallbackEl,
        onlineCount === 0
          ? el(
              'span',
              { class: 'tile-pill tile-pill-left' },
              'Offline'
            )
          : null,
        flag === 'pick' || flag === 'reject'
          ? el(
              'span',
              { class: `tile-pill tile-pill-right ${flag === 'reject' ? 'tile-pill-reject' : ''}` },
              flag === 'pick' ? '\u2713 Pick' : 'Reject'
            )
          : null
      ),
      el(
        'div',
        { class: 'tile-meta' },
        el('div', { class: 'truncate', title: asset.primary_filename || id }, asset.primary_filename || asset.short_id || id),
        el(
          'div',
          { class: 'tile-flags' },
          el('span', { class: 'stars' }, stars || '\u00a0'),
          el(
            'span',
            { class: 'row', style: { gap: '4px' } },
            dotColor ? el('span', { class: 'color-dot', style: { background: dotColor }, title: asset.color_label }) : null,
            (asset.tags || []).length > 0 ? el('span', { class: 'muted' }, `${asset.tags.length}t`) : null
          )
        )
      )
    );
    grid.appendChild(tile);
  }

  if (assets.length > MAX_RENDERED) {
    grid.appendChild(
      el(
        'div',
        { class: 'card muted', style: { gridColumn: '1 / -1' } },
        `Showing first ${MAX_RENDERED} of ${assets.length} matching assets. Refine SEARCH_DSL to narrow.`
      )
    );
  }
  return grid;
}

/**
 * Draw an RGB + Luma histogram onto a <canvas> element from an HTMLImageElement or pixel source.
 * @param {HTMLCanvasElement} canvas
 * @param {HTMLImageElement | HTMLCanvasElement | null} source
 * @param {number[] | null} [serverBins]
 */
export function drawRgbHistogram(canvas, source, serverBins = null) {
  const ctx = canvas.getContext('2d');
  if (!ctx) return;
  const w = canvas.width || 280;
  const h = canvas.height || 76;
  ctx.clearRect(0, 0, w, h);

  const rBins = new Uint32Array(64);
  const gBins = new Uint32Array(64);
  const bBins = new Uint32Array(64);
  const lBins = new Uint32Array(64);

  if (serverBins && serverBins.length >= 64) {
    for (let i = 0; i < 64; i++) lBins[i] = serverBins[i] || 0;
  } else if (source) {
    try {
      const tmp = document.createElement('canvas');
      tmp.width = 96;
      tmp.height = 64;
      const tctx = tmp.getContext('2d');
      if (tctx) {
        tctx.drawImage(source, 0, 0, 96, 64);
        const data = tctx.getImageData(0, 0, 96, 64).data;
        for (let i = 0; i < data.length; i += 4) {
          const r = data[i];
          const g = data[i + 1];
          const b = data[i + 2];
          const lum = Math.min(255, Math.round(0.2126 * r + 0.7152 * g + 0.0722 * b));
          rBins[r >> 2] += 1;
          gBins[g >> 2] += 1;
          bBins[b >> 2] += 1;
          lBins[lum >> 2] += 1;
        }
      }
    } catch {
      // Cross-origin or unloaded image fallback: keep empty baseline.
    }
  }

  let peak = 1;
  for (let i = 0; i < 64; i++) {
    peak = Math.max(peak, rBins[i], gBins[i], bBins[i], lBins[i]);
  }

  const drawChannel = (/** @type {Uint32Array} */ bins, /** @type {string} */ color) => {
    ctx.beginPath();
    ctx.moveTo(0, h);
    for (let i = 0; i < 64; i++) {
      const x = (i / 63) * w;
      const y = h - (bins[i] / peak) * (h - 6);
      ctx.lineTo(x, y);
    }
    ctx.lineTo(w, h);
    ctx.closePath();
    ctx.fillStyle = color;
    ctx.fill();
  };

  const isLight = document.documentElement.dataset.theme === 'light';
  ctx.strokeStyle = isLight ? 'rgba(29, 28, 26, 0.08)' : 'rgba(255, 255, 255, 0.08)';
  ctx.lineWidth = 1;
  for (const frac of [0.25, 0.5, 0.75]) {
    const x = Math.round(w * frac) + 0.5;
    ctx.beginPath();
    ctx.moveTo(x, 0);
    ctx.lineTo(x, h);
    ctx.stroke();
  }

  drawChannel(rBins, 'rgba(218, 86, 80, 0.36)');
  drawChannel(gBins, 'rgba(84, 176, 108, 0.36)');
  drawChannel(bBins, 'rgba(92, 148, 218, 0.36)');
  drawChannel(lBins, isLight ? 'rgba(29, 28, 26, 0.22)' : 'rgba(236, 236, 236, 0.24)');
}

/**
 * Shared Display-P3 LoupeDetailView reused across I/O -> Cull, Catalog, Edit, and People.
 * @param {{
 *   asset: any,
 *   bridge: import('./bridge.js').TransportBridge,
 *   zoomMode?: 'fit' | '1:1' | '2:1',
 *   beforeAfter?: boolean,
 *   showClipping?: boolean,
 *   showCrop?: boolean,
 *   showFaces?: boolean,
 *   addFaceMode?: boolean,
 *   delta?: any,
 *   previewSrcOverride?: string | null,
 *   faceRegions?: any[],
 *   people?: any[],
 *   speedHudText?: string | null,
 *   onToggleOverlay?: (key: string) => void,
 *   onZoomChange?: (zoom: 'fit' | '1:1' | '2:1') => void,
 *   onConfirmRegion?: (region: any) => void,
 *   onRejectRegion?: (region: any) => void,
 *   onAddFaceRect?: (rect: { x: number, y: number, w: number, h: number }) => void,
 *   onImagePainted?: (canvas: HTMLCanvasElement, img: HTMLImageElement) => void,
 *   onClose?: () => void,
 * }} opts
 * @returns {HTMLElement}
 */
export function renderLoupeDetailView(opts) {
  const {
    asset,
    bridge,
    zoomMode = 'fit',
    beforeAfter = false,
    showClipping = false,
    showCrop = false,
    showFaces = true,
    addFaceMode = false,
    delta = null,
    previewSrcOverride = null,
    faceRegions = [],
    people = [],
    speedHudText = null,
    onToggleOverlay,
    onZoomChange,
    onConfirmRegion,
    onRejectRegion,
    onAddFaceRect,
    onImagePainted,
    onClose,
  } = opts;

  const canvas = /** @type {HTMLCanvasElement} */ (
    el('canvas', { class: 'loupe-canvas', 'data-testid': 'loupe-canvas' })
  );
  const frame = el('div', { class: 'loupe-frame' }, canvas);
  const stage = el('div', { class: 'loupe-stage', 'data-testid': 'loupe-stage' }, frame);

  // Face RegionRect overlay
  if (showFaces && (faceRegions.length > 0 || addFaceMode)) {
    const personNamesById = new Map(
      people
        .filter((p) => p?.person?.id)
        .map((p) => [String(p.person.id), String(p.person.display_name || p.person.id)])
    );
    const overlay = el('div', { class: 'face-overlay', 'data-testid': 'face-overlay' });
    for (const reg of faceRegions) {
      const rect = reg.rect || { x: 0.25, y: 0.2, w: 0.2, h: 0.25 };
      const isAuto = reg.provenance?.kind === 'auto' || reg.provenance === 'auto';
      const namedId = reg.subject?.Named ? String(reg.subject.Named) : '';
      const label =
        (namedId && personNamesById.get(namedId)) ||
        reg.display_name ||
        namedId ||
        'Unknown';
      const box = el(
        'div',
        {
          class: `face-box ${isAuto ? 'auto' : ''}`,
          style: {
            left: `${(rect.x || 0) * 100}%`,
            top: `${(rect.y || 0) * 100}%`,
            width: `${(rect.w || 0.15) * 100}%`,
            height: `${(rect.h || 0.15) * 100}%`,
          },
          'data-testid': `face-box-${reg.id || reg.region_id || 'r'}`,
        },
        el(
          'div',
          { class: 'face-box-label row', style: { gap: '4px' } },
          el('span', null, label),
          isAuto && onConfirmRegion
            ? el(
                'button',
                {
                  type: 'button',
                  class: 'btn btn-primary btn-sm',
                  style: { minHeight: '18px', padding: '0 4px', fontSize: '10px' },
                  onClick: (/** @type {MouseEvent} */ e) => {
                    e.stopPropagation();
                    onConfirmRegion(reg);
                  },
                },
                '\u2713'
              )
            : null,
          onRejectRegion
            ? el(
                'button',
                {
                  type: 'button',
                  class: 'btn btn-danger btn-sm',
                  style: { minHeight: '18px', padding: '0 4px', fontSize: '10px' },
                  onClick: (/** @type {MouseEvent} */ e) => {
                    e.stopPropagation();
                    onRejectRegion(reg);
                  },
                },
                '\u00d7'
              )
            : null
        )
      );
      overlay.appendChild(box);
    }
    frame.appendChild(overlay);
  }

  if (addFaceMode && onAddFaceRect) {
    /** @type {{ x: number, y: number } | null} */
    let dragStart = null;
    frame.style.cursor = 'crosshair';
    frame.addEventListener('pointerdown', (e) => {
      const r = frame.getBoundingClientRect();
      dragStart = {
        x: Math.max(0, Math.min(1, (e.clientX - r.left) / Math.max(1, r.width))),
        y: Math.max(0, Math.min(1, (e.clientY - r.top) / Math.max(1, r.height))),
      };
    });
    frame.addEventListener('pointerup', (e) => {
      if (!dragStart) return;
      const r = frame.getBoundingClientRect();
      const ex = Math.max(0, Math.min(1, (e.clientX - r.left) / Math.max(1, r.width)));
      const ey = Math.max(0, Math.min(1, (e.clientY - r.top) / Math.max(1, r.height)));
      const x = Math.min(dragStart.x, ex);
      const y = Math.min(dragStart.y, ey);
      const w = Math.max(0.05, Math.abs(ex - dragStart.x));
      const h = Math.max(0.05, Math.abs(ey - dragStart.y));
      dragStart = null;
      onAddFaceRect({ x, y, w: Math.min(1 - x, w), h: Math.min(1 - y, h) });
    });
  }

  if (speedHudText) {
    stage.appendChild(el('div', { class: 'speed-hud', 'data-testid': 'speed-edit-hud' }, speedHudText));
  }

  const tier = zoomMode === 'fit' ? 'preview' : 'full';
  const imgUrl = !beforeAfter && previewSrcOverride ? previewSrcOverride : bridge.mediaUrl(tier, asset.asset_id);
  const img = new Image();
  img.crossOrigin = 'same-origin';
  img.onload = () => {
    const scale = zoomMode === '2:1' ? 2 : zoomMode === '1:1' ? 1 : 1;
    const maxW = zoomMode === 'fit' ? 880 : Math.min(2048, img.naturalWidth * scale);
    const maxH = zoomMode === 'fit' ? 540 : Math.min(2048, img.naturalHeight * scale);
    const ratio = zoomMode === 'fit'
      ? Math.min(maxW / Math.max(1, img.naturalWidth), maxH / Math.max(1, img.naturalHeight), 3)
      : scale;
    const cw = Math.max(240, Math.round(img.naturalWidth * ratio));
    const ch = Math.max(180, Math.round(img.naturalHeight * ratio));
    canvas.width = cw;
    canvas.height = ch;
    const ctx = canvas.getContext('2d', { colorSpace: 'display-p3' }) || canvas.getContext('2d');
    if (ctx) {
      ctx.save();
      if (!beforeAfter && delta && !previewSrcOverride) {
        const bright = Math.max(0.2, Math.min(2.5, Math.pow(2, Number(delta.ev_delta || 0))));
        const cont = Math.max(0.2, Math.min(2.5, 1 + Number(delta.contrast || 0) / 100));
        const sat = Math.max(0, Math.min(2.5, 1 + Number(delta.saturation || 0) / 100));
        ctx.filter = `brightness(${bright.toFixed(2)}) contrast(${cont.toFixed(2)}) saturate(${sat.toFixed(2)})`;
      }
      ctx.drawImage(img, 0, 0, cw, ch);
      ctx.restore();
      if (showClipping) {
        ctx.strokeStyle = 'rgba(248, 81, 73, 0.7)';
        ctx.lineWidth = 2;
        ctx.strokeRect(4, 4, cw - 8, ch - 8);
      }
      if (showCrop) {
        ctx.strokeStyle = 'rgba(255, 255, 255, 0.55)';
        ctx.lineWidth = 1;
        for (const frac of [1 / 3, 2 / 3]) {
          ctx.beginPath();
          ctx.moveTo(cw * frac, 0);
          ctx.lineTo(cw * frac, ch);
          ctx.stroke();
          ctx.beginPath();
          ctx.moveTo(0, ch * frac);
          ctx.lineTo(cw, ch * frac);
          ctx.stroke();
        }
      }
    }
    if (onImagePainted) onImagePainted(canvas, img);
  };
  img.onerror = () => {
    canvas.width = 480;
    canvas.height = 240;
    const ctx = canvas.getContext('2d');
    if (ctx) {
      const isLight = document.documentElement.dataset.theme === 'light';
      ctx.fillStyle = isLight ? '#e7e5de' : '#0c0c0c';
      ctx.fillRect(0, 0, canvas.width, canvas.height);
      ctx.fillStyle = isLight ? '#62605b' : '#989898';
      ctx.font = '13px system-ui, sans-serif';
      ctx.textAlign = 'center';
      ctx.fillText('Preview unavailable for this item', canvas.width / 2, canvas.height / 2);
    }
  };
  img.src = imgUrl;

  const toolbar = el(
    'div',
    { class: 'row-between' },
    el(
      'div',
      { class: 'row' },
      el('strong', { class: 'truncate' }, asset.primary_filename || asset.short_id || asset.asset_id),
      el('span', { class: 'badge badge-accent' }, 'Display-P3')
    ),
    el(
      'div',
      { class: 'row' },
      ...(['fit', '1:1', '2:1'].map((z) =>
        el(
          'button',
          {
            type: 'button',
            class: `btn btn-sm ${zoomMode === z ? 'btn-active' : ''}`,
            onClick: () => onZoomChange && onZoomChange(/** @type {any} */ (z)),
          },
          z.toUpperCase()
        )
      )),
      onToggleOverlay
        ? el('button', { type: 'button', class: `btn btn-sm ${beforeAfter ? 'btn-active' : ''}`, onClick: () => onToggleOverlay('beforeAfter') }, '\\ Before|After')
        : null,
      onToggleOverlay
        ? el('button', { type: 'button', class: `btn btn-sm ${showClipping ? 'btn-active' : ''}`, onClick: () => onToggleOverlay('clipping') }, 'J Clip')
        : null,
      onToggleOverlay
        ? el('button', { type: 'button', class: `btn btn-sm ${showCrop ? 'btn-active' : ''}`, onClick: () => onToggleOverlay('crop') }, 'R Crop')
        : null,
      onToggleOverlay
        ? el('button', { type: 'button', class: `btn btn-sm ${showFaces ? 'btn-active' : ''}`, onClick: () => onToggleOverlay('faces') }, 'F Faces')
        : null,
      onClose
        ? el('button', { type: 'button', class: 'btn btn-sm', onClick: onClose }, 'Grid (G)')
        : null
    )
  );

  return el('div', { class: 'loupe-shell', 'data-testid': 'loupe-detail-view' }, toolbar, stage);
}

/**
 * Shared 2-up CompareView reused across I/O -> Cull and Catalog (including LinkSuggestion triage).
 * @param {{
 *   leftAsset: any,
 *   rightAsset: any,
 *   bridge: import('./bridge.js').TransportBridge,
 *   leftLabel?: string,
 *   rightLabel?: string,
 *   onClose?: () => void,
 * }} opts
 * @returns {HTMLElement}
 */
export function renderCompareView(opts) {
  const { leftAsset, rightAsset, bridge, leftLabel = 'Reference', rightLabel = 'Candidate', onClose } = opts;
  const pane = (/** @type {any} */ a, /** @type {string} */ lbl) => {
    if (!a) {
      return el(
        'div',
        { class: 'card col' },
        el('div', { class: 'row-between' }, el('strong', null, lbl), el('span', { class: 'muted mono' }, 'None')),
        el('div', { class: 'muted' }, 'Select a second asset to compare.')
      );
    }
    const cImg = el('img', {
      src: bridge.mediaUrl('preview', a.asset_id),
      alt: a.primary_filename || a.asset_id,
      class: 'compare-media',
    });
    const cFb = el('div', { class: 'muted', hidden: true }, 'Preview unavailable');
    cImg.addEventListener('error', () => {
      cImg.hidden = true;
      cFb.hidden = false;
    });
    return el(
      'div',
      { class: 'card col' },
      el('div', { class: 'row-between' }, el('strong', null, lbl), el('span', { class: 'muted mono' }, a.primary_filename || a.short_id)),
      cImg,
      cFb
    );
  };

  return el(
    'div',
    { class: 'card col', 'data-testid': 'compare-view' },
    el(
      'div',
      { class: 'row-between' },
      el('strong', null, '2-Up CompareView (Synchronized)'),
      onClose ? el('button', { type: 'button', class: 'btn btn-sm', onClick: onClose }, 'Close Compare') : null
    ),
    el('div', { class: 'compare-grid' }, pane(leftAsset, leftLabel), pane(rightAsset, rightLabel))
  );
}
