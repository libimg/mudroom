// @ts-check
import { beginWorking, closeModal, el, openModal, toast } from '../dom.js';
import { icon } from '../icons.js';

const KW = new Set([
  'async', 'await', 'const', 'let', 'var', 'function', 'return', 'if', 'else',
  'for', 'of', 'in', 'try', 'finally', 'catch', 'continue', 'break', 'typeof',
  'true', 'false', 'null', 'undefined', 'new', 'throw',
]);
const SDK = new Set(['mud', 'img', 'proposals', 'ask', 'globalThis', 'Math', 'Number', 'Array', 'Object', 'Boolean', 'JSON']);
const TOK_RE = /(\/\/[^\n]*|\/\*[\s\S]*?\*\/|"(?:\\[\s\S]|[^"\\])*"|'(?:\\[\s\S]|[^'\\])*'|`(?:\\[\s\S]|[^`\\])*`|\b\d+(?:\.\d+)?\b|\b[A-Za-z_$][\w$]*\b|[=<>!+\-*/%&|^~?:;,.()[\]{}]+|\s+|[\s\S])/g;

/**
 * Zero-dependency JS syntax highlighter using textContent-only DOM spans (zero innerHTML).
 * @param {string} src
 * @param {HTMLElement} target
 */
export function highlightCode(src, target) {
  const frag = document.createDocumentFragment();
  const re = new RegExp(TOK_RE.source, 'g');
  let m;
  while ((m = re.exec(src)) !== null) {
    const t = m[0];
    let cls = '';
    if (t.startsWith('//') || t.startsWith('/*')) cls = 'tok-com';
    else if (t[0] === '"' || t[0] === "'" || t[0] === '`') cls = 'tok-str';
    else if (t[0] >= '0' && t[0] <= '9') cls = 'tok-num';
    else if (KW.has(t)) cls = 'tok-kw';
    else if (SDK.has(t)) cls = 'tok-sdk';
    else if (/^[=<>!+\-*/%&|^~?:;,.()[\]{}]+$/.test(t)) cls = 'tok-op';
    if (cls) {
      const s = document.createElement('span');
      s.className = cls;
      s.textContent = t;
      frag.appendChild(s);
    } else {
      frag.appendChild(document.createTextNode(t));
    }
  }
  target.replaceChildren(frag);
}

/** @type {(() => void) | null} */
let activeUnsub = null;

/**
 * Open the lazy-loaded ⌘K AI Command Sheet + View Code drawer.
 * @param {{
 *   store: import('../state.js').AppStore,
 *   bridge: import('../bridge.js').TransportBridge,
 *   refreshCatalog: () => Promise<void>,
 *   refreshProposals?: () => Promise<void>,
 *   rerender: () => void,
 * }} ctx
 * @param {{ workflowId?: string, proposal?: any, viewCode?: boolean }} [opts]
 */
export async function openAiSheet(ctx, opts = {}) {
  if (activeUnsub) {
    activeUnsub();
    activeUnsub = null;
  }

  let workflows = [];
  try {
    const res = await ctx.bridge.request('GET', '/api/ai/workflows');
    workflows = res.workflows || [];
  } catch (err) {
    toast(/** @type {Error} */ (err).message || 'Failed to load workflows', 'err');
    return;
  }

  let initialWfId = opts.workflowId || opts.proposal?.source?.workflow_id || workflows[0]?.id || 'burst-cull';
  let propWorkflowMeta = null;
  if (opts.proposal?.proposal_id) {
    try {
      const diff = await ctx.bridge.request('GET', `/api/proposals/${encodeURIComponent(opts.proposal.proposal_id)}/diff`);
      if (diff?.workflow?.id) {
        propWorkflowMeta = diff.workflow;
        initialWfId = diff.workflow.id;
      }
    } catch {
      // Fallback to list lookup.
    }
  }

  let selectedId = workflows.some((w) => w.id === initialWfId) ? initialWfId : (workflows[0]?.id || '');
  let codeOpen = Boolean(opts.viewCode || opts.proposal);
  let editingCode = false;
  let modalClosed = false;
  let editedSource = propWorkflowMeta?.source || '';
  /** @type {Record<string, any>} */
  const paramValues = {};

  /** @type {{ runId: string, workflowId: string, status: string, maxCalls: number, callsUsed: number, error?: string, escalation?: any } | null} */
  let runState = null;

  const currentWf = () => workflows.find((w) => w.id === selectedId) || workflows[0] || null;

  const syncFormDefaults = (wf) => {
    for (const k of Object.keys(paramValues)) delete paramValues[k];
    for (const f of wf?.params_schema || []) {
      if (f.name === 'query' && ctx.store.searchQuery?.trim()) {
        paramValues[f.name] = ctx.store.searchQuery.trim();
      } else {
        paramValues[f.name] = f.default ?? '';
      }
    }
    editedSource = (propWorkflowMeta && propWorkflowMeta.id === wf?.id && propWorkflowMeta.source)
      ? propWorkflowMeta.source
      : (wf?.source || '');
  };
  syncFormDefaults(currentWf());

  const bodyEl = el('div', { class: 'col', style: { gap: '12px' }, 'data-testid': 'agent-sheet' });
  const preEl = el('pre', { class: 'agent-code-pre', 'data-testid': 'agent-code-highlight' });

  const renderBody = () => {
    const wf = currentWf();
    const picker = el(
      'div',
      { class: 'agent-wf-strip', role: 'tablist', 'aria-label': 'AI workflows' },
      ...workflows.map((w) =>
        el(
          'button',
          {
            type: 'button',
            class: `btn btn-sm ${w.id === selectedId ? 'btn-active' : 'btn-ghost'}`,
            'data-testid': `agent-wf-${w.id}`,
            onClick: () => {
              selectedId = w.id;
              propWorkflowMeta = null;
              syncFormDefaults(w);
              renderBody();
            },
          },
          icon('sparkles', 13),
          el('span', null, w.title || w.id)
        )
      )
    );

    const trustBadge = wf
      ? el(
          'div',
          { class: 'row-between', style: { gap: '8px', flexWrap: 'wrap' } },
          el('span', { class: 'muted', style: { fontSize: '12px', flex: '1 1 200px' } }, wf.description || ''),
          el(
            'span',
            { class: 'status-chip mono', 'data-testid': 'agent-trust-badge' },
            `${wf.trusted ? 'Trusted' : 'Stage-Only'} · ${String(wf.source_blake3 || '').slice(0, 8)}`
          )
        )
      : null;

    const paramsGrid = wf?.params_schema?.length
      ? el(
          'div',
          { class: 'agent-params' },
          ...wf.params_schema.map((f) => {
            const val = paramValues[f.name] ?? f.default ?? '';
            const inp = /** @type {HTMLInputElement} */ (
              el('input', {
                type: f.type === 'number' ? 'number' : 'text',
                step: f.type === 'number' ? 'any' : undefined,
                value: String(val),
                placeholder: f.placeholder || '',
                'data-testid': `agent-param-${f.name}`,
                onInput: (/** @type {Event} */ e) => {
                  const raw = /** @type {HTMLInputElement} */ (e.target).value;
                  if (f.type === 'number') {
                    const n = Number(raw);
                    paramValues[f.name] = raw.trim() === '' || Number.isNaN(n) ? undefined : n;
                  } else {
                    paramValues[f.name] = raw;
                  }
                },
              })
            );
            return el('label', { class: 'inspector-field' }, el('span', null, f.label || f.name), inp);
          })
        )
      : null;

    const startRun = async (wfId, overrideSource = undefined) => {
      const work = beginWorking(`Running ${wf?.title || wfId}\u2026`);
      const params = {};
      for (const [k, v] of Object.entries(paramValues)) {
        if (v !== undefined && v !== '') params[k] = v;
      }
      runState = {
        runId: '',
        workflowId: wfId,
        status: 'starting',
        maxCalls: 16,
        callsUsed: 0,
      };
      renderBody();
      try {
        const res = await ctx.bridge.request('POST', '/api/ai/run', {
          workflow_id: wfId,
          source: overrideSource,
          params,
          capability: 'stage_only',
          oracle: 'auto',
        });
        runState.runId = res.run_id;
        runState.maxCalls = res.max_oracle_calls || 16;
        if (modalClosed && res.run_id) {
          if (runState.status !== 'finished' && runState.status !== 'error') {
            ctx.bridge.request('POST', `/api/runs/${encodeURIComponent(res.run_id)}/cancel`, {}).catch(() => {});
          }
          work.done('Run closed', 'ok');
          return;
        }
        if (runState.status === 'starting') {
          runState.status = 'running';
        }
        renderBody();
        work.done('Run started', 'ok');
      } catch (err) {
        runState.status = 'error';
        runState.error = /** @type {Error} */ (err).message || 'Failed to start run';
        renderBody();
        work.fail(err);
      }
    };

    const saveAndRerun = async () => {
      if (!wf) return;
      const work = beginWorking(`Saving & running ${wf.title || wf.id}\u2026`);
      try {
        const res = await ctx.bridge.request('POST', '/api/ai/workflows/save', {
          id: wf.id,
          title: wf.title,
          description: wf.description,
          source: editedSource,
          trust: true,
        });
        if (res?.workflow) {
          const idx = workflows.findIndex((w) => w.id === res.workflow.id);
          if (idx >= 0) workflows[idx] = res.workflow;
          else workflows.push(res.workflow);
          editedSource = res.workflow.source;
        }
        work.done('Saved workflow', 'ok');
        await startRun(wf.id);
      } catch (err) {
        work.fail(err);
      }
    };

    const actionsRow = el(
      'div',
      { class: 'row-between', style: { gap: '8px', flexWrap: 'wrap' } },
      el(
        'div',
        { class: 'row', style: { gap: '8px' } },
        el('button', {
          type: 'button',
          class: 'btn btn-sm btn-primary',
          'data-testid': 'agent-run-btn',
          disabled: Boolean(runState && (runState.status === 'starting' || runState.status === 'running' || runState.status === 'escalated')),
          onClick: () => wf && startRun(wf.id, editedSource !== wf.source ? editedSource : undefined),
        }, icon('play', 13), el('span', null, 'Run')),
        el('button', {
          type: 'button',
          class: `btn btn-sm ${codeOpen ? 'btn-active' : 'btn-ghost'}`,
          'data-testid': 'agent-view-code-btn',
          onClick: () => {
            codeOpen = !codeOpen;
            renderBody();
          },
        }, codeOpen ? 'Hide Code' : 'View Code')
      ),
      el('span', { class: 'muted', style: { fontSize: '11px' } }, 'Runs Stage-Only until you Accept')
    );

    let codeDrawer = null;
    if (codeOpen && wf) {
      highlightCode(editedSource, preEl);
      const editorEl = /** @type {HTMLTextAreaElement} */ (
        el('textarea', {
          class: 'agent-code-edit',
          spellcheck: 'false',
          'data-testid': 'agent-code-editor',
          onInput: (/** @type {Event} */ e) => {
            editedSource = /** @type {HTMLTextAreaElement} */ (e.target).value;
          },
        })
      );
      editorEl.value = editedSource;
      codeDrawer = el(
        'div',
        { class: 'agent-code-box', 'data-testid': 'agent-code-drawer' },
        editingCode ? editorEl : preEl,
        el(
          'div',
          { class: 'row-between', style: { gap: '8px', flexWrap: 'wrap' } },
          el('span', { class: 'muted', style: { fontSize: '11px' } }, 'Syntax-highlighted · edits save to this workspace'),
          el(
            'div',
            { class: 'row', style: { gap: '6px' } },
            el('button', {
              type: 'button',
              class: 'btn btn-xs btn-ghost',
              'data-testid': 'agent-edit-code-btn',
              onClick: () => {
                editingCode = !editingCode;
                renderBody();
              },
            }, editingCode ? 'Preview' : 'Edit'),
            el('button', {
              type: 'button',
              class: 'btn btn-xs btn-primary',
              'data-testid': 'agent-save-rerun-btn',
              onClick: saveAndRerun,
            }, 'Save & Re-Run')
          )
        )
      );
    }

    let runCard = null;
    if (runState) {
      const esc = runState.escalation;
      let oracleEl = null;
      if (esc) {
        const enumChoices = esc.output_schema?.properties?.winner_asset_id?.enum || null;
        const jsonInp = /** @type {HTMLInputElement} */ (
          el('input', {
            type: 'text',
            placeholder: 'JSON answer matching schema',
            'data-testid': 'agent-oracle-json-input',
          })
        );
        const submitAnswer = async (ans, abstain = false) => {
          try {
            await ctx.bridge.request(
              'POST',
              `/api/runs/${encodeURIComponent(runState.runId)}/oracle/${encodeURIComponent(esc.call_id)}`,
              abstain ? { abstain: true } : { answer: ans }
            );
            if (runState) {
              runState.escalation = null;
              runState.callsUsed += 1;
              if (runState.status === 'escalated') runState.status = 'running';
            }
            renderBody();
          } catch (err) {
            toast(/** @type {Error} */ (err).message || 'Oracle answer failed', 'err');
          }
        };

        oracleEl = el(
          'div',
          { class: 'col', style: { gap: '8px', paddingTop: '6px', borderTop: '1px solid var(--hairline)' }, 'data-testid': 'agent-oracle-card' },
          el('div', { style: { fontWeight: '600', fontSize: '12px' } }, esc.prompt || 'Oracle input needed'),
          enumChoices
            ? el(
                'div',
                { class: 'row', style: { gap: '6px', flexWrap: 'wrap' } },
                ...enumChoices.map((aid) => {
                  const asset = (ctx.store.assets || []).find((a) => a.asset_id === aid);
                  const label = asset?.primary_filename || String(aid).slice(0, 12);
                  return el('button', {
                    type: 'button',
                    class: 'btn btn-xs btn-primary',
                    'data-testid': `agent-oracle-choice-${aid}`,
                    onClick: () => submitAnswer({ winner_asset_id: aid, confidence: 1.0 }),
                  }, `Pick ${label}`);
                })
              )
            : el(
                'div',
                { class: 'row', style: { gap: '6px' } },
                jsonInp,
                el('button', {
                  type: 'button',
                  class: 'btn btn-xs btn-primary',
                  'data-testid': 'agent-oracle-submit-btn',
                  onClick: () => {
                    try {
                      submitAnswer(JSON.parse(jsonInp.value));
                    } catch {
                      toast('Invalid JSON answer', 'err');
                    }
                  },
                }, 'Submit')
              ),
          el('button', {
            type: 'button',
            class: 'btn btn-xs btn-ghost',
            'data-testid': 'agent-oracle-abstain-btn',
            onClick: () => submitAnswer(null, true),
          }, 'Abstain (Let Script Decide)')
        );
      }

      runCard = el(
        'div',
        { class: 'agent-run-card', 'data-testid': 'agent-run-card' },
        el(
          'div',
          { class: 'row-between' },
          el('span', { class: 'num', style: { fontWeight: '600', fontSize: '12px' } }, `Run ${runState.runId || '...'} · ${runState.status}`),
          el(
            'div',
            { class: 'row', style: { gap: '8px' } },
            el('span', { class: 'muted num', style: { fontSize: '11px' } }, `ask: ${runState.callsUsed}/${runState.maxCalls}`),
            (runState.status === 'running' || runState.status === 'escalated') && runState.runId
              ? el('button', {
                  type: 'button',
                  class: 'btn btn-xs btn-danger',
                  'data-testid': 'agent-cancel-btn',
                  onClick: async () => {
                    try {
                      await ctx.bridge.request('POST', `/api/runs/${encodeURIComponent(runState.runId)}/cancel`, {});
                    } catch (err) {
                      toast(/** @type {Error} */ (err).message || 'Cancel failed', 'err');
                    }
                  },
                }, 'Cancel')
              : null
          )
        ),
        runState.error ? el('div', { style: { color: 'var(--err)', fontSize: '12px' } }, runState.error) : null,
        oracleEl
      );
    }

    bodyEl.replaceChildren(...[picker, trustBadge, paramsGrid, actionsRow, codeDrawer, runCard].filter(Boolean));
  };

  activeUnsub = ctx.bridge.onEvent(({ data }) => {
    if (!data || typeof data !== 'object' || !runState) return;
    const ev = data.AgentRunStarted || data.AgentProgress || data.OracleEscalation || data.AgentRunFinished;
    if (!ev || (runState.runId && ev.run_id !== runState.runId)) return;
    if (data.AgentProgress) {
      runState.status = data.AgentProgress.stage || 'running';
      renderBody();
    } else if (data.OracleEscalation) {
      runState.status = 'escalated';
      runState.escalation = data.OracleEscalation;
      renderBody();
    } else if (data.AgentRunFinished) {
      const fin = data.AgentRunFinished;
      runState.escalation = null;
      if (typeof fin.oracle_calls_used === 'number') runState.callsUsed = fin.oracle_calls_used;
      if (fin.ok) {
        runState.status = 'finished';
        ctx.store._proposalsDirty = true;
        Promise.all([
          ctx.refreshCatalog(),
          ctx.refreshProposals ? ctx.refreshProposals() : Promise.resolve(),
        ]).then(() => {
          if (fin.proposal_id) {
            closeModal();
            ctx.rerender();
            toast('Staged proposal ready for review', 'ok');
          } else {
            renderBody();
            ctx.rerender();
          }
        });
      } else {
        runState.status = 'error';
        runState.error = fin.error || 'Workflow failed';
        renderBody();
      }
    }
  });

  renderBody();
  openModal({
    title: 'AI Workflows (⌘K)',
    testId: 'agent-command-sheet',
    body: bodyEl,
    onClose: () => {
      modalClosed = true;
      if (activeUnsub) {
        activeUnsub();
        activeUnsub = null;
      }
      if (
        runState?.runId &&
        (runState.status === 'starting' || runState.status === 'running' || runState.status === 'escalated')
      ) {
        ctx.bridge.request('POST', `/api/runs/${encodeURIComponent(runState.runId)}/cancel`, {}).catch(() => {});
      }
    },
  });
}
