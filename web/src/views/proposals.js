// @ts-check
import { beginWorking, closeModal, el, openModal, plural, toast } from '../dom.js';

/**
 * Format compact counts summary: `+N picks · M rejects · K ratings · [C conflicts]`.
 * @param {any} prop
 */
function formatProposalSummary(prop) {
  const c = prop.counts || {};
  const parts = [`Proposal: "${prop.title}"`];
  parts.push(`+${c.picks || 0} picks`);
  parts.push(`${c.rejects || 0} rejects`);
  parts.push(`${c.ratings_changed || 0} ratings`);
  if ((c.conflicts || 0) > 0) {
    parts.push(`${c.conflicts} conflicts`);
  }
  const extraOps = (prop.op_count || 0) - ((c.picks || 0) + (c.rejects || 0) + (c.ratings_changed || 0));
  if (extraOps > 0) {
    parts.push(`+${extraOps} other`);
  }
  return parts.join(' \u00b7 ');
}

/**
 * Show a toast with a 1-click Undo button for an accepted proposal batch.
 * @param {{
 *   store: import('../state.js').AppStore,
 *   bridge: import('../bridge.js').TransportBridge,
 *   refreshCatalog: () => Promise<void>,
 *   refreshProposals?: () => Promise<void>,
 *   rerender: () => void,
 * }} ctx
 * @param {{ proposal_id: string, title: string, batch_id: string, applied_ops: number }} info
 */
function showUndoToast(ctx, info) {
  const root = document.getElementById('toast-root');
  if (!root) return;
  const undoBtn = el('button', {
    type: 'button',
    class: 'btn btn-xs btn-primary',
    'data-testid': 'proposal-toast-undo-btn',
    onClick: async (/** @type {Event} */ e) => {
      e.stopPropagation();
      await triggerUndo(ctx, info.batch_id);
      item.remove();
    },
  }, 'Undo');
  const item = el(
    'div',
    {
      class: 'toast',
      'data-testid': 'proposal-undo-toast',
      style: { display: 'flex', alignItems: 'center', gap: '8px' },
    },
    el('span', { class: 'truncate' }, `Applied "${info.title}" (${plural(info.applied_ops, 'change')})`),
    undoBtn
  );
  root.replaceChildren(item);
  window.setTimeout(() => {
    if (item.isConnected) item.remove();
  }, 8000);
}

/**
 * Execute 1-click Undo via POST /api/edit/undo-batch.
 * @param {{
 *   store: import('../state.js').AppStore,
 *   bridge: import('../bridge.js').TransportBridge,
 *   refreshCatalog: () => Promise<void>,
 *   refreshProposals?: () => Promise<void>,
 *   rerender: () => void,
 * }} ctx
 * @param {string} batchId
 */
async function triggerUndo(ctx, batchId) {
  const work = beginWorking('Reverting proposal batch\u2026');
  try {
    await ctx.bridge.editUndoBatch({ batch_id: batchId, conflict_policy: 'abort' });
    ctx.store.acceptedProposalUndo = null;
    await Promise.all([
      ctx.refreshCatalog(),
      ctx.refreshProposals ? ctx.refreshProposals() : Promise.resolve(),
    ]);
    ctx.rerender();
    work.done('Reverted', 'ok');
  } catch (err) {
    work.fail(err);
  }
}

/**
 * Accept a proposal, falling back to the Diff & Conflict modal on 409 Conflict.
 * @param {any} ctx
 * @param {any} prop
 * @param {{ conflict_policy?: string, overrides?: Record<string, string> }} [opts]
 */
async function acceptProposalFlow(ctx, prop, opts = { conflict_policy: 'abort' }) {
  const work = beginWorking(`Applying "${prop.title}"\u2026`);
  try {
    const rep = await ctx.bridge.request('POST', `/api/proposals/${encodeURIComponent(prop.proposal_id)}/accept`, opts);
    const undoInfo = {
      proposal_id: prop.proposal_id,
      title: prop.title,
      batch_id: rep.batch_id,
      applied_ops: rep.applied_ops ?? prop.op_count ?? 0,
    };
    ctx.store.acceptedProposalUndo = undoInfo;
    closeModal();
    await Promise.all([
      ctx.refreshCatalog(),
      ctx.refreshProposals ? ctx.refreshProposals() : Promise.resolve(),
    ]);
    ctx.rerender();
    work.done('Proposal applied', 'ok');
    showUndoToast(ctx, undoInfo);
  } catch (err) {
    const anyErr = /** @type {any} */ (err);
    if (anyErr?.status === 409) {
      work.done('Conflicts require review', 'warn');
      await openProposalDiffModal(ctx, prop, anyErr.payload?.diff || null);
      return;
    }
    work.fail(err);
  }
}

/**
 * Discard a staged proposal.
 * @param {any} ctx
 * @param {any} prop
 */
async function discardProposalFlow(ctx, prop) {
  const work = beginWorking(`Discarding "${prop.title}"\u2026`);
  try {
    await ctx.bridge.request('POST', `/api/proposals/${encodeURIComponent(prop.proposal_id)}/discard`, {});
    closeModal();
    if (ctx.refreshProposals) await ctx.refreshProposals();
    ctx.rerender();
    work.done('Proposal discarded', 'ok');
  } catch (err) {
    work.fail(err);
  }
}

/**
 * Open the Diff & Conflict resolution modal for a proposal.
 * @param {any} ctx
 * @param {any} prop
 * @param {any} [prefetchedDiff]
 */
export async function openProposalDiffModal(ctx, prop, prefetchedDiff = null) {
  let diff = prefetchedDiff;
  if (!diff) {
    try {
      diff = await ctx.bridge.request('GET', `/api/proposals/${encodeURIComponent(prop.proposal_id)}/diff`);
    } catch (err) {
      toast(/** @type {Error} */ (err).message || 'Failed to load proposal diff', 'err');
      return;
    }
  }
  const entries = diff?.entries || [];
  /** @type {Record<string, string>} */
  const overrides = {};
  for (const entry of entries) {
    if (entry.conflict) {
      overrides[entry.target_key] = 'keep_mine';
    }
  }

  const rows = entries.map((/** @type {any} */ entry) => {
    const key = String(entry.target_key || '');
    const beforeTxt = JSON.stringify(entry.before);
    const afterTxt = JSON.stringify(entry.after);
    const hasConflict = Boolean(entry.conflict);
    const resolutionCell = hasConflict
      ? el(
          'select',
          {
            'data-testid': 'proposal-override-select',
            'data-register-key': key,
            onChange: (/** @type {Event} */ e) => {
              overrides[key] = /** @type {HTMLSelectElement} */ (e.target).value;
            },
          },
          el('option', { value: 'keep_mine', selected: true }, 'Keep Mine'),
          el('option', { value: 'take_proposal' }, 'Take Proposal')
        )
      : el('span', { class: 'muted' }, entry.stale_target ? 'Stale' : 'Ready');

    return el(
      'tr',
      { 'data-testid': hasConflict ? 'proposal-diff-row-conflict' : 'proposal-diff-row' },
      el('td', { style: { fontFamily: 'var(--mono)', fontSize: '11px', wordBreak: 'break-all' } }, key),
      el('td', null, String(entry.op_kind || '')),
      el('td', { style: { fontFamily: 'var(--mono)', fontSize: '11px' } }, beforeTxt),
      el('td', { style: { fontFamily: 'var(--mono)', fontSize: '11px' } }, afterTxt),
      el('td', null, resolutionCell)
    );
  });

  const conflictCount = Number(diff?.counts?.conflicts || 0);
  openModal({
    title: `Review Proposal: ${prop.title}`,
    testId: 'proposal-diff-modal',
    body: el(
      'div',
      { class: 'col', style: { gap: '12px' } },
      conflictCount > 0
        ? el('div', { class: 'inline-banner', style: { borderColor: 'var(--warn)', borderRadius: '6px' } },
            `${plural(conflictCount, 'register conflict')} detected. Choose Keep Mine or Take Proposal per register.`)
        : el('div', { class: 'muted', style: { fontSize: '12px' } },
            `${plural(entries.length, 'proposed change')} ready to apply atomically.`),
      el(
        'div',
        { class: 'table-wrap' },
        el(
          'table',
          { class: 'data-table' },
          el(
            'thead',
            null,
            el('tr', null, el('th', null, 'Register'), el('th', null, 'Op'), el('th', null, 'Before'), el('th', null, 'After'), el('th', null, 'Action'))
          ),
          el('tbody', null, ...rows)
        )
      ),
      el(
        'div',
        { class: 'row-between', style: { flexWrap: 'wrap', gap: '8px' } },
        el('button', {
          type: 'button',
          class: 'btn btn-sm btn-danger',
          'data-testid': 'proposal-modal-discard-btn',
          onClick: () => discardProposalFlow(ctx, prop),
        }, 'Discard'),
        el(
          'div',
          { class: 'row', style: { gap: '8px' } },
          el('button', { type: 'button', class: 'btn btn-sm btn-ghost', onClick: closeModal }, 'Cancel'),
          el('button', {
            type: 'button',
            class: 'btn btn-sm btn-primary',
            'data-testid': 'proposal-modal-accept-btn',
            onClick: () => acceptProposalFlow(ctx, prop, {
              conflict_policy: 'abort',
              overrides: Object.keys(overrides).length > 0 ? overrides : undefined,
            }),
          }, 'Accept Proposal')
        )
      )
    ),
  });
}

/**
 * Render the Contact View Proposal Diff Bar and/or post-Accept 1-click Undo banner.
 * @param {{
 *   store: import('../state.js').AppStore,
 *   bridge: import('../bridge.js').TransportBridge,
 *   refreshCatalog: () => Promise<void>,
 *   refreshProposals?: () => Promise<void>,
 *   rerender: () => void,
 * }} ctx
 * @returns {HTMLElement | null}
 */
export function renderProposalBanner(ctx) {
  const { store } = ctx;
  const staged = store.stagedProposals || [];
  const undoInfo = store.acceptedProposalUndo;

  if (staged.length === 0 && !undoInfo) return null;

  const children = [];
  if (staged.length > 0) {
    const top = staged[0];
    const hasConflicts = Number(top.counts?.conflicts || 0) > 0;
    children.push(
      el(
        'div',
        {
          class: 'inline-banner row-between',
          style: {
            borderColor: hasConflicts ? 'var(--warn)' : 'var(--accent)',
            flexWrap: 'wrap',
            gap: '8px',
          },
          'data-testid': 'proposal-diff-bar',
        },
        el(
          'span',
          {
            class: 'num',
            style: { minWidth: '0', flex: '1 1 200px', overflowWrap: 'anywhere' },
            'data-testid': 'proposal-diff-summary',
          },
          formatProposalSummary(top) + (staged.length > 1 ? ` (+${staged.length - 1} more)` : '')
        ),
        el(
          'div',
          { class: 'row', style: { gap: '6px', flexWrap: 'wrap' } },
          el('button', {
            type: 'button',
            class: 'btn btn-xs btn-ghost',
            'data-testid': 'proposal-review-diff-btn',
            onClick: () => openProposalDiffModal(ctx, top),
          }, 'Review Diff'),
          top.source?.workflow_id
            ? el('button', {
                type: 'button',
                class: 'btn btn-xs btn-ghost',
                'data-testid': 'proposal-view-code-btn',
                onClick: async () => {
                  if (ctx.onOpenAgent) {
                    await ctx.onOpenAgent({ proposal: top, viewCode: true });
                  } else {
                    const mod = await import('./agent.js');
                    await mod.openAgentSheet(ctx, { proposal: top, viewCode: true });
                  }
                },
              }, 'View Code')
            : null,
          el('button', {
            type: 'button',
            class: 'btn btn-xs btn-primary',
            'data-testid': 'proposal-accept-btn',
            onClick: () => acceptProposalFlow(ctx, top),
          }, 'Accept'),
          el('button', {
            type: 'button',
            class: 'btn btn-xs btn-ghost',
            'data-testid': 'proposal-discard-btn',
            onClick: () => discardProposalFlow(ctx, top),
          }, 'Discard')
        )
      )
    );
  }

  if (undoInfo) {
    children.push(
      el(
        'div',
        {
          class: 'inline-banner row-between',
          style: { borderColor: 'var(--ok)', flexWrap: 'wrap', gap: '8px' },
          'data-testid': 'proposal-undo-banner',
        },
        el(
          'span',
          { class: 'num', style: { minWidth: '0', flex: '1 1 180px' } },
          `Applied "${undoInfo.title}" (${plural(undoInfo.applied_ops, 'change')})`
        ),
        el(
          'div',
          { class: 'row', style: { gap: '6px' } },
          el('button', {
            type: 'button',
            class: 'btn btn-xs btn-primary',
            'data-testid': 'proposal-undo-btn',
            onClick: () => triggerUndo(ctx, undoInfo.batch_id),
          }, 'Undo'),
          el('button', {
            type: 'button',
            class: 'btn btn-xs btn-ghost',
            'data-testid': 'proposal-undo-dismiss-btn',
            onClick: () => {
              store.acceptedProposalUndo = null;
              ctx.rerender();
            },
          }, 'Dismiss')
        )
      )
    );
  }

  return el('div', { class: 'col', style: { gap: '0' } }, ...children);
}
