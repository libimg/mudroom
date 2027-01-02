// @ts-check
import { beginWorking, el, colorLabelHex, toast } from './dom.js';
import { icon } from './icons.js';

/**
 * Shared ContactSheetGrid across I/O -> Cull and Catalog.
 * @param {{
 *   assets: any[],
 *   store: import('./state.js').AppStore,
 *   bridge: import('./bridge.js').TransportBridge,
 *   hostMode: 'io_cull' | 'catalog',
 *   onOpenLoupe?: (asset: any) => void,
 *   onImportPhotos?: () => void,
 *   onDropTag?: (tagPath: string, assetIds: string[]) => void,
 *   onSelectionChange?: () => void,
 *   onTileContextMenu?: (e: MouseEvent, asset: any) => void,
 * }} opts
 * @returns {HTMLElement}
 */
export function renderContactSheetGrid(opts) {
  const { assets, store, bridge, hostMode, onOpenLoupe, onImportPhotos, onDropTag, onSelectionChange, onTileContextMenu } = opts;
  if (!assets.length) {
    const isUnfilteredCatalog = hostMode === 'catalog' && !store.searchQuery && !store.selectedTag && !store.selectedCollection && !store.selectedPersonId;
    return el(
      'div',
      { class: 'empty-state col', style: { alignItems: 'center', gap: '10px' }, 'data-testid': `${hostMode}-empty-grid` },
      el('div', { class: 'muted' }, hostMode === 'io_cull'
        ? 'No items queued for culling. Run a Watcher or open Library assets.'
        : (isUnfilteredCatalog ? 'No photos in this library yet.' : 'No photos match the current filter or search query.')),
      isUnfilteredCatalog && onImportPhotos
        ? el('button', { type: 'button', class: 'btn btn-primary btn-sm', 'data-testid': 'catalog-empty-import-btn', onClick: onImportPhotos }, icon('download', 14), el('span', null, 'Import Photos'))
        : null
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
    const hasTopOverlay = onlineCount === 0 || flag === 'pick' || flag === 'reject' || Boolean(dotColor) || (asset.variant_conflicts || []).length > 0;
    const topOverlay = hasTopOverlay
      ? el(
          'div',
          { class: 'tile-overlay-tl' },
          flag === 'pick'
            ? el('span', { class: 'tile-status-pick', title: 'Picked' }, icon('check', 14))
            : flag === 'reject'
              ? el('span', { class: 'tile-status-reject', title: 'Rejected' }, icon('ban', 14))
              : null,
          dotColor ? el('span', { class: 'color-dot', style: { background: dotColor }, title: asset.color_label }) : null,
          (asset.variant_conflicts || []).length > 0 ? el('span', { class: 'conflict-dot', title: 'Concurrent edit conflict' }) : null,
          onlineCount === 0 ? el('span', { title: 'Offline' }, 'Offline') : null
        )
      : null;
    const starsOverlay = ratingVal > 0
      ? el(
          'div',
          { class: 'tile-overlay-bl' },
          el(
            'span',
            { class: 'stars', title: `${ratingVal} stars` },
            ...Array.from({ length: ratingVal }, () => icon('star', 14, { filled: true }))
          )
        )
      : null;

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
          if (store.breakpoint === 'mobile' && hostMode === 'catalog' && !e.shiftKey && !e.ctrlKey && !e.metaKey && onOpenLoupe) {
            store.setSingleSelection(id);
            onOpenLoupe(asset);
            return;
          }
          store.selectAssetClick(id, e.shiftKey, e.ctrlKey || e.metaKey, assets);
          if (onSelectionChange) onSelectionChange();
        },
        onContextMenu: (/** @type {MouseEvent} */ e) => {
          if (!store.selectedIds.has(id)) {
            store.setSingleSelection(id);
            if (onSelectionChange) onSelectionChange();
          }
          if (onTileContextMenu) onTileContextMenu(e, asset);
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
        topOverlay,
        starsOverlay
      ),
      el('div', { class: 'truncate tile-title', title: asset.primary_filename || id }, asset.primary_filename || asset.short_id || id)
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
 *   pan?: { x: number, y: number },
 *   beforeAfter?: boolean,
 *   showClipping?: boolean,
 *   showCrop?: boolean,
 *   cropAspect?: string,
 *   showFaces?: boolean,
 *   addFaceMode?: boolean,
 *   delta?: any,
 *   previewSrcOverride?: string | null,
 *   faceRegions?: any[],
 *   selectedRegionId?: string | null,
 *   fileMetaExtra?: HTMLElement | null,
 *   topBarExtra?: HTMLElement | null,
 *   hideTopBar?: boolean,
 *   people?: any[],
 *   speedHudText?: string | null,
 *   onToggleOverlay?: (key: string) => void,
 *   onZoomChange?: (zoom: 'fit' | '1:1' | '2:1') => void,
 *   onPanChange?: (pan: { x: number, y: number }) => void,
 *   onSelectRegion?: (region: any) => void,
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
    pan = { x: 0, y: 0 },
    beforeAfter = false,
    showClipping = false,
    showCrop = false,
    cropAspect = 'free',
    showFaces = true,
    addFaceMode = false,
    delta = null,
    previewSrcOverride = null,
    faceRegions = [],
    selectedRegionId = null,
    fileMetaExtra = null,
    topBarExtra = null,
    hideTopBar = false,
    people = [],
    speedHudText = null,
    onToggleOverlay,
    onZoomChange,
    onPanChange,
    onSelectRegion,
    onConfirmRegion,
    onRejectRegion,
    onAddFaceRect,
    onImagePainted,
    onClose,
  } = opts;

  let panX = zoomMode === 'fit' ? 0 : (pan?.x || 0);
  let panY = zoomMode === 'fit' ? 0 : (pan?.y || 0);
  const canvas = /** @type {HTMLCanvasElement} */ (
    el('canvas', { class: 'loupe-canvas', 'data-testid': 'loupe-canvas', dataset: { zoomMode } })
  );
  const frame = el('div', { class: 'loupe-frame' }, canvas);
  if (zoomMode !== 'fit' && (panX || panY)) {
    frame.style.transform = `translate(${panX}px, ${panY}px)`;
  }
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
      const rid = reg.id || reg.region_id || 'r';
      const isRegSelected = Boolean(selectedRegionId && rid === selectedRegionId);
      const box = el(
        'div',
        {
          class: `face-box ${isAuto ? 'auto' : ''} ${isRegSelected ? 'is-selected' : ''}`.trim(),
          style: {
            left: `${(rect.x || 0) * 100}%`,
            top: `${(rect.y || 0) * 100}%`,
            width: `${(rect.w || 0.15) * 100}%`,
            height: `${(rect.h || 0.15) * 100}%`,
          },
          'data-testid': `face-box-${rid}`,
          onClick: onSelectRegion
            ? (/** @type {MouseEvent} */ e) => {
                e.stopPropagation();
                onSelectRegion(reg);
              }
            : undefined,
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
                icon('check', 14)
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
                icon('x', 14)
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

  if (zoomMode !== 'fit' && !addFaceMode) {
    let panning = false;
    let startX = 0;
    let startY = 0;
    stage.addEventListener('pointerdown', (e) => {
      const target = /** @type {HTMLElement | null} */ (e.target);
      if (e.button !== 0 || target?.closest('button, .face-box')) return;
      panning = true;
      try {
        stage.setPointerCapture?.(e.pointerId);
      } catch {
        // Synthetic pointer events without an active pointerId can skip capture.
      }
      stage.classList.add('is-panning');
      startX = e.clientX - panX;
      startY = e.clientY - panY;
    });
    stage.addEventListener('pointermove', (e) => {
      if (!panning) return;
      panX = e.clientX - startX;
      panY = e.clientY - startY;
      frame.style.transform = `translate(${panX}px, ${panY}px)`;
    });
    const endPan = (/** @type {PointerEvent} */ e) => {
      if (!panning) return;
      panning = false;
      try {
        if (stage.hasPointerCapture?.(e.pointerId)) stage.releasePointerCapture(e.pointerId);
      } catch {
        // Ignore if capture was already released.
      }
      stage.classList.remove('is-panning');
      onPanChange?.({ x: panX, y: panY });
    };
    stage.addEventListener('pointerup', endPan);
    stage.addEventListener('pointercancel', endPan);
    stage.addEventListener('dblclick', () => {
      panX = 0;
      panY = 0;
      frame.style.transform = '';
      onPanChange?.({ x: 0, y: 0 });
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
    const scale = zoomMode === '2:1' ? 2 : 1;
    const nw = Math.max(1, img.naturalWidth);
    const nh = Math.max(1, img.naturalHeight);
    let cw;
    let ch;
    if (zoomMode === 'fit') {
      const ratio = Math.min(880 / nw, 540 / nh, 3);
      cw = Math.max(1, Math.round(nw * ratio));
      ch = Math.max(1, Math.round(nh * ratio));
      canvas.style.width = '';
      canvas.style.height = '';
    } else {
      const targetW = nw * scale;
      const targetH = nh * scale;
      const cap = Math.min(1, 4096 / Math.max(targetW, targetH));
      cw = Math.max(1, Math.round(targetW * cap));
      ch = Math.max(1, Math.round(targetH * cap));
      canvas.style.width = `${targetW}px`;
      canvas.style.height = `${targetH}px`;
    }
    canvas.width = cw;
    canvas.height = ch;
    const ctxOpts = showClipping ? { colorSpace: 'display-p3', willReadFrequently: true } : { colorSpace: 'display-p3' };
    const ctx = canvas.getContext('2d', ctxOpts) || canvas.getContext('2d');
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
      if (onImagePainted) onImagePainted(canvas, img);
      if (showClipping) {
        try {
          const imgData = ctx.getImageData(0, 0, cw, ch);
          const d = imgData.data;
          let hi = 0;
          let sh = 0;
          for (let i = 0; i < d.length; i += 4) {
            if (d[i + 3] === 0) continue;
            const r = d[i];
            const g = d[i + 1];
            const b = d[i + 2];
            if (r >= 253 && g >= 253 && b >= 253) {
              d[i] = 248;
              d[i + 1] = 64;
              d[i + 2] = 64;
              d[i + 3] = 255;
              hi++;
            } else if (r <= 2 && g <= 2 && b <= 2) {
              d[i] = 56;
              d[i + 1] = 139;
              d[i + 2] = 253;
              d[i + 3] = 255;
              sh++;
            }
          }
          if (hi > 0 || sh > 0) ctx.putImageData(imgData, 0, 0);
          canvas.dataset.clipHighlights = String(hi);
          canvas.dataset.clipShadows = String(sh);
        } catch {
          canvas.dataset.clipHighlights = '0';
          canvas.dataset.clipShadows = '0';
        }
      } else {
        delete canvas.dataset.clipHighlights;
        delete canvas.dataset.clipShadows;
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
    } else if (onImagePainted) {
      onImagePainted(canvas, img);
    }
    canvas.style.filter = '';
    canvas.style.transform = '';
  };
  img.onerror = () => {
    canvas.width = 480;
    canvas.height = 240;
    const ctx = canvas.getContext('2d');
    if (ctx) {
      const isLight = document.documentElement.dataset.theme === 'light';
      ctx.fillStyle = isLight ? '#f6f6f3' : '#101012';
      ctx.fillRect(0, 0, canvas.width, canvas.height);
      ctx.fillStyle = isLight ? '#52525b' : '#a1a1aa';
      ctx.font = '13px system-ui, sans-serif';
      ctx.textAlign = 'center';
      ctx.fillText('Preview unavailable for this item', canvas.width / 2, canvas.height / 2);
    }
  };
  img.src = imgUrl;

  const topBar = hideTopBar
    ? null
    : el(
    'div',
    { class: 'loupe-topbar' },
    el(
      'div',
      { class: 'loupe-file-meta', 'data-testid': 'loupe-file-hud' },
      el('span', { class: 'loupe-filename truncate' }, asset.primary_filename || asset.short_id || asset.asset_id),
      el('span', { class: 'loupe-colorspace' }, 'P3'),
      fileMetaExtra
    ),
    el(
      'div',
      { class: 'loupe-rail-actions' },
      topBarExtra,
      el(
        'div',
        { class: 'loupe-seg', role: 'group', 'aria-label': 'Zoom level', 'data-testid': 'loupe-zoom-hud' },
        ...(['fit', '1:1', '2:1'].map((z) =>
          el(
            'button',
            {
              type: 'button',
              class: `loupe-rail-btn ${zoomMode === z ? 'is-active' : ''}`,
              'aria-pressed': zoomMode === z ? 'true' : 'false',
              dataset: { zoom: z },
              onClick: () => onZoomChange && onZoomChange(/** @type {any} */ (z)),
            },
            z.toUpperCase()
          )
        ))
      ),
      onClose
        ? el(
            'button',
            { type: 'button', class: 'loupe-rail-btn', title: 'Back to contact sheet (G)', onClick: onClose },
            icon('grid', 14),
            el('span', null, 'Grid')
          )
        : null
    )
  );

  const bottomBar = onToggleOverlay
    ? el(
        'div',
        { class: 'loupe-bottombar' },
        el(
          'div',
          { class: 'loupe-seg', role: 'group', 'aria-label': 'Darkroom overlays', 'data-testid': 'loupe-overlay-hud' },
          el(
            'button',
            {
              type: 'button',
              class: `loupe-rail-btn ${beforeAfter ? 'is-active' : ''}`,
              'aria-pressed': beforeAfter ? 'true' : 'false',
              title: 'Before / After (\\)',
              onClick: () => onToggleOverlay('beforeAfter'),
            },
            icon('compare', 14),
            el('span', null, 'Compare')
          ),
          el(
            'button',
            {
              type: 'button',
              class: `loupe-rail-btn ${showClipping ? 'is-active' : ''}`,
              'aria-pressed': showClipping ? 'true' : 'false',
              title: 'Clipping warning (J)',
              onClick: () => onToggleOverlay('clipping'),
            },
            icon('alert', 14),
            el('span', null, 'Clip')
          ),
          el(
            'button',
            {
              type: 'button',
              class: `loupe-rail-btn ${showCrop ? 'is-active' : ''}`,
              'aria-pressed': showCrop ? 'true' : 'false',
              title: 'Crop rule-of-thirds grid (R)',
              onClick: () => onToggleOverlay('crop'),
            },
            icon('crop', 14),
            el('span', null, 'Crop')
          ),
          el(
            'button',
            {
              type: 'button',
              class: `loupe-rail-btn ${showFaces ? 'is-active' : ''}`,
              'aria-pressed': showFaces ? 'true' : 'false',
              title: 'Face overlays (F)',
              onClick: () => onToggleOverlay('faces'),
            },
            icon('faces', 14),
            el('span', null, 'Faces')
          )
        )
      )
    : null;

  return el('div', { class: `loupe-shell${zoomMode !== 'fit' ? ' is-zoomed' : ''}`, 'data-testid': 'loupe-detail-view' }, topBar, stage, bottomBar);
}

/**
 * Shared 2-up CompareView reused across I/O -> Cull and Catalog (including EditRecipe conflicts & LinkSuggestion triage).
 * Supports comparing two different assets OR two rendered EditRecipe variants (`leftSrc` / `rightSrc`) with synced zoom/pan.
 * @param {{
 *   leftAsset: any,
 *   rightAsset: any,
 *   bridge: import('./bridge.js').TransportBridge,
 *   title?: string,
 *   leftLabel?: string,
 *   rightLabel?: string,
 *   leftMeta?: string,
 *   rightMeta?: string,
 *   leftSrc?: string | Promise<string | null>,
 *   rightSrc?: string | Promise<string | null>,
 *   leftFooter?: HTMLElement | null,
 *   rightFooter?: HTMLElement | null,
 *   headerActions?: HTMLElement | null,
 *   footerBar?: HTMLElement | null,
 *   backLabel?: string,
 *   bodyTestId?: string,
 *   onClose?: () => void,
 * }} opts
 * @returns {HTMLElement}
 */
export function renderCompareView(opts) {
  const {
    leftAsset,
    rightAsset,
    bridge,
    title = '2-Up Compare',
    leftLabel = 'Reference',
    rightLabel = 'Candidate',
    leftMeta,
    rightMeta,
    leftSrc,
    rightSrc,
    leftFooter = null,
    rightFooter = null,
    headerActions = null,
    footerBar = null,
    backLabel,
    bodyTestId,
    onClose,
  } = opts;

  let zoom = /** @type {'fit' | '1.8x' | '2.8x'} */ ('fit');
  let panX = 0;
  let panY = 0;
  /** @type {HTMLImageElement[]} */
  const imgRefs = [];
  /** @type {HTMLButtonElement[]} */
  const zoomBtns = [];

  const syncTransform = () => {
    const scale = zoom === 'fit' ? 1 : zoom === '1.8x' ? 1.8 : 2.8;
    const tx = zoom === 'fit' ? 'none' : `translate(${panX}px, ${panY}px) scale(${scale})`;
    for (const im of imgRefs) {
      im.style.transformOrigin = 'center center';
      im.style.transform = tx;
      im.style.cursor = zoom === 'fit' ? 'default' : 'grab';
    }
    for (const b of zoomBtns) {
      const z = b.dataset.zoom || 'fit';
      b.classList.toggle('is-active', z === zoom);
      b.setAttribute('aria-pressed', z === zoom ? 'true' : 'false');
    }
  };

  const pane = (
    /** @type {any} */ a,
    /** @type {string} */ lbl,
    /** @type {string | undefined} */ meta,
    /** @type {string | Promise<string | null> | undefined} */ srcOverride,
    /** @type {HTMLElement | null} */ paneFooter
  ) => {
    if (!a) {
      return el(
        'div',
        { class: 'compare-pane col' },
        el('div', { class: 'row-between' }, el('strong', null, lbl), el('span', { class: 'muted num' }, 'None')),
        el('div', { class: 'empty-state muted' }, 'Select a second photo to compare.')
      );
    }
    const initUrl = typeof srcOverride === 'string' ? srcOverride : bridge.mediaUrl('preview', a.asset_id);
    const cImg = /** @type {HTMLImageElement} */ (
      el('img', {
        src: initUrl,
        alt: a.primary_filename || a.asset_id,
        class: 'compare-media',
      })
    );
    cImg.draggable = false;
    const cFb = el('div', { class: 'muted', hidden: true }, 'Preview unavailable');
    cImg.addEventListener('error', () => {
      cImg.hidden = true;
      cFb.hidden = false;
    });
    if (srcOverride && typeof srcOverride !== 'string') {
      srcOverride
        .then((u) => {
          if (u) {
            cImg.src = u;
            cImg.hidden = false;
            cFb.hidden = true;
          }
        })
        .catch(() => {});
    }
    imgRefs.push(cImg);
    const mediaBox = el(
      'div',
      {
        class: 'compare-media-box',
        style: { overflow: 'hidden', position: 'relative', flex: '1 1 auto' },
        onPointerMove: (/** @type {PointerEvent} */ e) => {
          if (zoom === 'fit' || e.buttons !== 1) return;
          panX += e.movementX;
          panY += e.movementY;
          syncTransform();
        },
      },
      cImg,
      cFb
    );
    return el(
      'div',
      { class: 'compare-pane col', style: { gap: '8px' } },
      el('div', { class: 'row-between' }, el('strong', null, lbl), el('span', { class: 'muted num truncate' }, meta ?? (a.primary_filename || a.short_id))),
      mediaBox,
      paneFooter
    );
  };

  const zoomSeg = el(
    'div',
    { class: 'loupe-seg', role: 'group', 'aria-label': 'Synced relative zoom' },
    ...(['fit', '1.8x', '2.8x'].map((z) => {
      const label = z === 'fit' ? 'FIT' : z === '1.8x' ? '1.8\u00d7' : '2.8\u00d7';
      const btn = /** @type {HTMLButtonElement} */ (
        el(
          'button',
          {
            type: 'button',
            class: `loupe-rail-btn ${zoom === z ? 'is-active' : ''}`,
            'aria-pressed': zoom === z ? 'true' : 'false',
            title: z === 'fit' ? 'Fit to pane' : `${label} relative magnification`,
            dataset: { zoom: z },
            onClick: () => {
              zoom = /** @type {any} */ (z);
              if (zoom === 'fit') { panX = 0; panY = 0; }
              syncTransform();
            },
          },
          label
        )
      );
      zoomBtns.push(btn);
      return btn;
    }))
  );

  const gridAndFooter = el(
    'div',
    { class: 'conflict-body col', 'data-testid': bodyTestId || undefined },
    el(
      'div',
      { class: 'compare-grid' },
      pane(leftAsset, leftLabel, leftMeta, leftSrc, leftFooter),
      pane(rightAsset, rightLabel, rightMeta, rightSrc, rightFooter)
    ),
    footerBar
  );

  return el(
    'div',
    { class: 'compare-shell col', 'data-testid': 'compare-view' },
    el(
      'div',
      { class: 'stage-bar row-between' },
      el(
        'div',
        { class: 'row', style: { gap: '8px' } },
        backLabel && onClose
          ? el('button', { type: 'button', class: 'btn btn-sm btn-ghost', 'data-testid': 'conflict-back-btn', onClick: onClose }, backLabel)
          : null,
        el('strong', null, title)
      ),
      el(
        'div',
        { class: 'row', style: { gap: '6px' } },
        headerActions,
        zoomSeg,
        !backLabel && onClose ? el('button', { type: 'button', class: 'btn btn-sm', title: 'Back to contact sheet (G)', onClick: onClose }, icon('grid', 14), el('span', null, 'Grid')) : null
      )
    ),
    gridAndFooter
  );
}

/** @param {any} rev @returns {string} */
function formatConflictRev(rev) {
  const actor = rev?.actor_id || 'peer';
  const ms = Number(rev?.wall_ms || 0);
  if (!ms) return actor;
  try {
    const dt = new Date(ms);
    const d = dt.toLocaleDateString([], { month: 'short', day: 'numeric' });
    const t = dt.toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' });
    return `${actor} · ${d} ${t}`;
  } catch {
    return actor;
  }
}

/** @param {any} recipe @returns {string} */
function formatConflictRecipeSummary(recipe) {
  const d = recipe?.edit_delta || {};
  const parts = [];
  if (typeof d.ev_delta === 'number' && Math.abs(d.ev_delta) > 1e-4) parts.push(`EV ${d.ev_delta >= 0 ? '+' : ''}${d.ev_delta.toFixed(2)}`);
  if (typeof d.wb_temp_k === 'number') parts.push(`WB ${Math.round(d.wb_temp_k)}K`);
  if (typeof d.contrast === 'number' && Math.abs(d.contrast) > 1e-4) parts.push(`Contrast ${d.contrast >= 0 ? '+' : ''}${Math.round(d.contrast)}`);
  if (typeof d.saturation === 'number' && Math.abs(d.saturation) > 1e-4) parts.push(`Sat ${d.saturation >= 0 ? '+' : ''}${Math.round(d.saturation)}`);
  if (d.crop) parts.push('Crop');
  if (recipe?.look_profile_id) parts.push(`Look: ${recipe.look_profile_id}`);
  return parts.length ? parts.join(' · ') : 'Neutral / base';
}

/**
 * Calm 2-up CompareView for resolving concurrent EditRecipe conflicts (`Keep A / Keep B / Keep Both`),
 * supporting pairwise `1 of K` stepping and one-click `Apply to all N in batch`.
 * @param {{
 *   conflict: any,
 *   asset?: any,
 *   index?: number,
 *   total?: number,
 *   batchConflicts?: any[],
 *   bridge: import('./bridge.js').TransportBridge,
 *   onStep?: (delta: number) => void,
 *   onResolved?: () => Promise<void> | void,
 *   onClose?: () => void,
 * }} opts
 * @returns {HTMLElement}
 */
export function renderConflictCompareView(opts) {
  const { conflict, asset, index = 0, total = 1, batchConflicts = [], bridge, onStep, onResolved, onClose } = opts;
  const assetName = asset?.primary_filename || asset?.short_id || String(conflict.asset_id).slice(0, 12);
  const stubAsset = asset || { asset_id: conflict.asset_id, primary_filename: assetName };

  const resolveItems = async (/** @type {Array<{ c: any, choice: 'keep_a' | 'keep_b' | 'keep_both' }>} */ items, /** @type {HTMLElement | null} */ btn) => {
    const bar = btn?.closest('[data-testid="conflict-resolution-bar"]');
    const btns = bar ? Array.from(bar.querySelectorAll('button')) : [];
    for (const b of btns) b.disabled = true;
    const w = beginWorking(`Resolving ${items.length > 1 ? `${items.length} conflicts` : 'edit conflict'}...`, btn);
    let done = 0;
    try {
      for (const { c, choice } of items) {
        await bridge.resolveConflict({
          asset_id: c.asset_id,
          variant_id: c.variant_id || 'master',
          conflict_rev: c.conflict_rev,
          choice,
        });
        done++;
      }
      if (onResolved) await onResolved();
      w.done(`Resolved ${done}`, 'ok');
    } catch (err) {
      if (done > 0 && onResolved) await onResolved();
      w.fail(err);
      toast(/** @type {Error} */ (err).message, 'err');
    } finally {
      for (const b of btns) b.disabled = false;
    }
  };

  const countBatchSide = (/** @type {string | null | undefined} */ bid) =>
    bid ? batchConflicts.filter((c) => c.winning_batch_id === bid || c.conflict_batch_id === bid).length : 0;
  const winBatchCount = countBatchSide(conflict.winning_batch_id);
  const confBatchCount = countBatchSide(conflict.conflict_batch_id);
  const batchMaxCount = Math.max(winBatchCount, confBatchCount);
  const resolveBatchSide = (/** @type {'a' | 'b' | 'both'} */ side, /** @type {HTMLElement | null} */ btn) => {
    if (side === 'both') {
      const bothTargets = batchConflicts.filter((c) =>
        (winBatchCount >= 2 && (c.winning_batch_id === conflict.winning_batch_id || c.conflict_batch_id === conflict.winning_batch_id)) ||
        (confBatchCount >= 2 && (c.winning_batch_id === conflict.conflict_batch_id || c.conflict_batch_id === conflict.conflict_batch_id))
      );
      return resolveItems(bothTargets.map((c) => ({ c, choice: 'keep_both' })), btn);
    }
    const chosenBatchId = side === 'a' ? conflict.winning_batch_id : conflict.conflict_batch_id;
    const mapped = batchConflicts
      .map((c) => {
        if (chosenBatchId && c.winning_batch_id === chosenBatchId && c.conflict_batch_id !== chosenBatchId) {
          return { c, choice: /** @type {'keep_a'} */ ('keep_a') };
        }
        if (chosenBatchId && c.conflict_batch_id === chosenBatchId && c.winning_batch_id !== chosenBatchId) {
          return { c, choice: /** @type {'keep_b'} */ ('keep_b') };
        }
        return c === conflict ? { c, choice: /** @type {'keep_a' | 'keep_b'} */ (side === 'a' ? 'keep_a' : 'keep_b') } : null;
      })
      .filter(Boolean);
    return resolveItems(/** @type {any[]} */ (mapped), btn);
  };

  const renderRecipeSrc = (/** @type {any} */ recipe) => {
    const delta = recipe?.edit_delta;
    return delta
      ? bridge
          .editPreviewJson({
            asset_id: conflict.asset_id,
            variant_id: conflict.variant_id || 'master',
            edit_delta: delta,
            max_edge_px: 720,
          })
          .then((res) => (res?.data_b64 && res?.content_type ? `data:${res.content_type};base64,${res.data_b64}` : null))
          .catch(() => null)
      : undefined;
  };

  const stepControls = total > 1 && onStep
    ? el(
        'div',
        { class: 'row', style: { gap: '4px' } },
        el('button', { type: 'button', class: 'btn btn-xs', disabled: index <= 0, 'data-testid': 'conflict-prev-btn', onClick: () => onStep(-1) }, 'Prev'),
        el('span', { class: 'muted num', style: { fontSize: '11px' }, 'data-testid': 'conflict-step-label' }, `${index + 1} of ${total}`),
        el('button', { type: 'button', class: 'btn btn-xs', disabled: index >= total - 1, 'data-testid': 'conflict-next-btn', onClick: () => onStep(1) }, 'Next')
      )
    : null;

  const winUseLabel = `Use A for ${winBatchCount} ${winBatchCount === 1 ? 'conflict' : 'conflicts'}`;
  const confUseLabel = `Use B for ${confBatchCount} ${confBatchCount === 1 ? 'conflict' : 'conflicts'}`;
  const bothCount = batchConflicts.filter((c) =>
    (winBatchCount >= 2 && (c.winning_batch_id === conflict.winning_batch_id || c.conflict_batch_id === conflict.winning_batch_id)) ||
    (confBatchCount >= 2 && (c.winning_batch_id === conflict.conflict_batch_id || c.conflict_batch_id === conflict.conflict_batch_id))
  ).length;

  const batchBar = batchMaxCount >= 2
    ? el(
        'div',
        { class: 'row', style: { gap: '6px', flexWrap: 'wrap', justifyContent: 'center' }, 'data-testid': 'conflict-batch-actions' },
        winBatchCount >= 2
          ? el('button', { type: 'button', class: 'btn btn-xs', 'data-testid': 'conflict-batch-keep-a-btn', onClick: (/** @type {MouseEvent} */ ev) => resolveBatchSide('a', /** @type {HTMLElement} */ (ev.currentTarget)) }, winUseLabel)
          : null,
        confBatchCount >= 2
          ? el('button', { type: 'button', class: 'btn btn-xs', 'data-testid': 'conflict-batch-keep-b-btn', onClick: (/** @type {MouseEvent} */ ev) => resolveBatchSide('b', /** @type {HTMLElement} */ (ev.currentTarget)) }, confUseLabel)
          : null,
        el('button', { type: 'button', class: 'btn btn-xs', 'data-testid': 'conflict-batch-keep-both-btn', onClick: (/** @type {MouseEvent} */ ev) => resolveBatchSide('both', /** @type {HTMLElement} */ (ev.currentTarget)) }, `Keep both for ${bothCount} conflicts`)
      )
    : null;

  const leftFooter = el(
    'div',
    { class: 'row', style: { justifyContent: 'center', width: '100%' } },
    el('button', { type: 'button', class: 'btn btn-sm btn-primary', 'data-testid': 'conflict-keep-a-btn', onClick: (/** @type {MouseEvent} */ ev) => resolveItems([{ c: conflict, choice: 'keep_a' }], /** @type {HTMLElement} */ (ev.currentTarget)) }, 'Keep A')
  );
  const rightFooter = el(
    'div',
    { class: 'row', style: { justifyContent: 'center', width: '100%' } },
    el('button', { type: 'button', class: 'btn btn-sm btn-primary', 'data-testid': 'conflict-keep-b-btn', onClick: (/** @type {MouseEvent} */ ev) => resolveItems([{ c: conflict, choice: 'keep_b' }], /** @type {HTMLElement} */ (ev.currentTarget)) }, 'Keep B')
  );

  const footerBar = el(
    'div',
    { class: 'stage-bar conflict-footer-center' },
    el('button', { type: 'button', class: 'btn btn-sm', 'data-testid': 'conflict-keep-both-btn', onClick: (/** @type {MouseEvent} */ ev) => resolveItems([{ c: conflict, choice: 'keep_both' }], /** @type {HTMLElement} */ (ev.currentTarget)) }, 'Keep Both'),
    batchBar
  );

  const shell = renderCompareView({
    leftAsset: stubAsset,
    rightAsset: stubAsset,
    bridge,
    title: `${assetName} · ${conflict.variant_id || 'master'}`,
    leftLabel: `Variant A (${formatConflictRev(conflict.winning_rev)})`,
    rightLabel: `Variant B (${formatConflictRev(conflict.conflict_rev)})`,
    leftMeta: formatConflictRecipeSummary(conflict.winning_recipe),
    rightMeta: formatConflictRecipeSummary(conflict.conflict_recipe),
    leftSrc: renderRecipeSrc(conflict.winning_recipe),
    rightSrc: renderRecipeSrc(conflict.conflict_recipe),
    leftFooter,
    rightFooter,
    headerActions: stepControls,
    footerBar,
    backLabel: '\u2190 Library',
    bodyTestId: 'conflict-resolution-bar',
    onClose,
  });
  shell.dataset.testid = 'conflict-compare-view';
  return shell;
}
