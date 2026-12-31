// @ts-check
import { el, colorLabelHex } from './dom.js';
import { icon } from './icons.js';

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
      { class: 'empty-state muted', 'data-testid': `${hostMode}-empty-grid` },
      hostMode === 'io_cull'
        ? 'No items queued for culling. Run a Watcher or open Library assets.'
        : 'No photos match the current filter or search query.'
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
    const ratingVal = Math.max(0, Math.min(5, Number(asset.rating || 0)));
    const starEls = ratingVal > 0
      ? el(
          'span',
          { class: 'stars', title: `${ratingVal} stars` },
          ...Array.from({ length: ratingVal }, () => icon('star', 10, { filled: true }))
        )
      : el('span', { class: 'stars' }, '\u00a0');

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
              { class: `tile-pill tile-pill-right ${flag === 'reject' ? 'tile-pill-reject' : 'tile-pill-pick'}` },
              icon(flag === 'pick' ? 'check' : 'ban', 10),
              flag === 'pick' ? 'Pick' : 'Reject'
            )
          : null
      ),
      el(
        'div',
        { class: 'tile-meta' },
        el('div', { class: 'truncate tile-title', title: asset.primary_filename || id }, asset.primary_filename || asset.short_id || id),
        el(
          'div',
          { class: 'tile-flags' },
          starEls,
          el(
            'span',
            { class: 'row', style: { gap: '5px' } },
            dotColor ? el('span', { class: 'color-dot', style: { background: dotColor }, title: asset.color_label }) : null,
            (asset.tags || []).length > 0 ? el('span', { class: 'muted num' }, `${asset.tags.length}t`) : null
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
        { class: 'empty-state muted', style: { gridColumn: '1 / -1' } },
        `Showing first ${MAX_RENDERED} of ${assets.length} matching photos. Refine your search filter to narrow.`
      )
    );
  }
  return grid;
}

/**
 * Draw an RGB + Luma histogram onto a <canvas> element from an HTMLImageElement, canvas, or server payload.
 * @param {HTMLCanvasElement} canvas
 * @param {HTMLImageElement | HTMLCanvasElement | null} source
 * @param {{ r?: number[], g?: number[], b?: number[], luma?: number[] } | number[] | null} [serverHist]
 */
export function drawRgbHistogram(canvas, source, serverHist = null) {
  const ctx = canvas.getContext('2d');
  if (!ctx) return;
  const w = canvas.width || 280;
  const h = canvas.height || 76;
  ctx.clearRect(0, 0, w, h);

  const rBins = new Uint32Array(64);
  const gBins = new Uint32Array(64);
  const bBins = new Uint32Array(64);
  const lBins = new Uint32Array(64);

  if (serverHist && !Array.isArray(serverHist) && Array.isArray(serverHist.r) && serverHist.r.length >= 64) {
    for (let i = 0; i < 64; i++) {
      rBins[i] = serverHist.r[i] || 0;
      gBins[i] = serverHist.g?.[i] || 0;
      bBins[i] = serverHist.b?.[i] || 0;
      lBins[i] = serverHist.luma?.[i] || 0;
    }
  } else if (Array.isArray(serverHist) && serverHist.length >= 64) {
    for (let i = 0; i < 64; i++) lBins[i] = serverHist[i] || 0;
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
 *   cropAspect?: string,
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
    cropAspect = 'free',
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
                  class: 'btn btn-primary btn-xs',
                  title: 'Confirm face',
                  'aria-label': 'Confirm face',
                  onClick: (/** @type {MouseEvent} */ e) => {
                    e.stopPropagation();
                    onConfirmRegion(reg);
                  },
                },
                icon('check', 10)
              )
            : null,
          onRejectRegion
            ? el(
                'button',
                {
                  type: 'button',
                  class: 'btn btn-danger btn-xs',
                  title: 'Remove face box',
                  'aria-label': 'Remove face box',
                  onClick: (/** @type {MouseEvent} */ e) => {
                    e.stopPropagation();
                    onRejectRegion(reg);
                  },
                },
                icon('x', 10)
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
        const rot = Number(delta.rotation_deg || 0);
        if (Math.abs(rot) > 0.05) {
          const rad = (rot * Math.PI) / 180;
          const zoom = Math.abs(Math.cos(rad)) + Math.abs(Math.sin(rad)) * Math.max(cw / ch, ch / cw);
          ctx.translate(cw / 2, ch / 2);
          ctx.rotate(rad);
          ctx.scale(zoom, zoom);
          ctx.translate(-cw / 2, -ch / 2);
        }
      }
      ctx.drawImage(img, 0, 0, cw, ch);
      ctx.restore();
      if (showClipping) {
        ctx.strokeStyle = 'rgba(248, 81, 73, 0.7)';
        ctx.lineWidth = 2;
        ctx.strokeRect(4, 4, cw - 8, ch - 8);
      }
      if (showCrop) {
        let gx = 0;
        let gy = 0;
        let gw = cw;
        let gh = ch;
        const parts = cropAspect && cropAspect !== 'free' ? cropAspect.split(':').map(Number) : [];
        if (parts.length === 2 && parts[0] > 0 && parts[1] > 0) {
          const targetR = parts[0] / parts[1];
          const curR = cw / Math.max(1, ch);
          if (curR > targetR) {
            gw = Math.round(ch * targetR);
            gx = Math.round((cw - gw) / 2);
          } else {
            gh = Math.round(cw / targetR);
            gy = Math.round((ch - gh) / 2);
          }
          ctx.fillStyle = 'rgba(0, 0, 0, 0.42)';
          if (gx > 0) {
            ctx.fillRect(0, 0, gx, ch);
            ctx.fillRect(gx + gw, 0, cw - gx - gw, ch);
          }
          if (gy > 0) {
            ctx.fillRect(0, 0, cw, gy);
            ctx.fillRect(0, gy + gh, cw, ch - gy - gh);
          }
          ctx.strokeStyle = 'rgba(255, 255, 255, 0.82)';
          ctx.lineWidth = 1.5;
          ctx.strokeRect(gx + 0.5, gy + 0.5, gw - 1, gh - 1);
        }
        ctx.strokeStyle = 'rgba(255, 255, 255, 0.55)';
        ctx.lineWidth = 1;
        for (const frac of [1 / 3, 2 / 3]) {
          ctx.beginPath();
          ctx.moveTo(gx + gw * frac, gy);
          ctx.lineTo(gx + gw * frac, gy + gh);
          ctx.stroke();
          ctx.beginPath();
          ctx.moveTo(gx, gy + gh * frac);
          ctx.lineTo(gx + gw, gy + gh * frac);
          ctx.stroke();
        }
      }
    }
    canvas.style.filter = '';
    canvas.style.transform = '';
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

  const topHud = el(
    'div',
    { class: 'loupe-hud-top' },
    el(
      'div',
      { class: 'hud-pill', 'data-testid': 'loupe-file-hud' },
      el('strong', { class: 'truncate', style: { fontSize: '12px' } }, asset.primary_filename || asset.short_id || asset.asset_id),
      el('span', { class: 'hud-badge' }, 'P3')
    ),
    el(
      'div',
      { class: 'hud-pill-group' },
      el(
        'div',
        { class: 'hud-pill hud-seg', role: 'group', 'aria-label': 'Zoom level', 'data-testid': 'loupe-zoom-hud' },
        ...(['fit', '1:1', '2:1'].map((z) =>
          el(
            'button',
            {
              type: 'button',
              class: `hud-btn ${zoomMode === z ? 'is-active' : ''}`,
              'aria-pressed': zoomMode === z ? 'true' : 'false',
              onClick: () => onZoomChange && onZoomChange(/** @type {any} */ (z)),
            },
            z.toUpperCase()
          )
        ))
      ),
      onClose
        ? el(
            'div',
            { class: 'hud-pill hud-seg' },
            el(
              'button',
              { type: 'button', class: 'hud-btn', title: 'Back to contact sheet (G)', onClick: onClose },
              icon('grid', 13),
              el('span', null, 'Grid')
            )
          )
        : null
    )
  );

  const bottomHud = onToggleOverlay
    ? el(
        'div',
        { class: 'loupe-hud-bottom' },
        el(
          'div',
          { class: 'hud-pill hud-seg', role: 'group', 'aria-label': 'Darkroom overlays', 'data-testid': 'loupe-overlay-hud' },
          el(
            'button',
            {
              type: 'button',
              class: `hud-btn ${beforeAfter ? 'is-active' : ''}`,
              'aria-pressed': beforeAfter ? 'true' : 'false',
              title: 'Before / After (\\)',
              onClick: () => onToggleOverlay('beforeAfter'),
            },
            icon('compare', 13),
            el('span', null, 'Compare')
          ),
          el(
            'button',
            {
              type: 'button',
              class: `hud-btn ${showClipping ? 'is-active' : ''}`,
              'aria-pressed': showClipping ? 'true' : 'false',
              title: 'Clipping warning (J)',
              onClick: () => onToggleOverlay('clipping'),
            },
            icon('alert', 13),
            el('span', null, 'Clip')
          ),
          el(
            'button',
            {
              type: 'button',
              class: `hud-btn ${showCrop ? 'is-active' : ''}`,
              'aria-pressed': showCrop ? 'true' : 'false',
              title: 'Crop rule-of-thirds grid (R)',
              onClick: () => onToggleOverlay('crop'),
            },
            icon('crop', 13),
            el('span', null, 'Crop')
          ),
          el(
            'button',
            {
              type: 'button',
              class: `hud-btn ${showFaces ? 'is-active' : ''}`,
              'aria-pressed': showFaces ? 'true' : 'false',
              title: 'Face overlays (F)',
              onClick: () => onToggleOverlay('faces'),
            },
            icon('faces', 13),
            el('span', null, 'Faces')
          )
        )
      )
    : null;

  return el('div', { class: 'loupe-shell', 'data-testid': 'loupe-detail-view' }, topHud, stage, bottomHud);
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
        { class: 'compare-pane col' },
        el('div', { class: 'row-between' }, el('strong', null, lbl), el('span', { class: 'muted mono' }, 'None')),
        el('div', { class: 'empty-state muted' }, 'Select a second photo to compare.')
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
      { class: 'compare-pane col' },
      el('div', { class: 'row-between' }, el('strong', null, lbl), el('span', { class: 'muted mono truncate' }, a.primary_filename || a.short_id)),
      cImg,
      cFb
    );
  };

  return el(
    'div',
    { class: 'compare-shell col', 'data-testid': 'compare-view' },
    el(
      'div',
      { class: 'stage-bar row-between' },
      el('strong', null, '2-Up Compare'),
      onClose ? el('button', { type: 'button', class: 'btn btn-sm', onClick: onClose }, icon('grid', 13), el('span', null, 'Grid')) : null
    ),
    el('div', { class: 'compare-grid' }, pane(leftAsset, leftLabel), pane(rightAsset, rightLabel))
  );
}
