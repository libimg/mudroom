//! Isolated AI workflow runtime CLI (`mud ai {run, workflow ...}`) and shared workflow/TOFU helpers.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Subcommand, ValueEnum};
use mudroom_ai::{
    AgentHostClient, AskBackend, AskBackendContext, AskBackendReply, AskConfig, AskError,
    AskRequest, AskRuntime, HumanEscalationRequest, HumanEscalationResponse, HumanPromptHandler,
    HumanUiBackend, JsRunConfig, JsRunner, MediaResolver, ReplayMockBackend, WorkflowBundle,
    WorkflowRunConfig, blake3_hex, run_workflow,
};
use mudroom_api::generated::CapabilityLevel;
use mudroom_catalog::{LibraryStore, resolve_library_path};
use mudroom_server::ai_workflows::{
    bundle_to_info, impromptu_backend_from_env, list_workflows_with_library, load_trust_store,
    resolve_workflow_by_id, save_trust_store, save_workflow_doc_and_trust,
};
use mudroom_server::{ArcHostTransport, MudHostDispatcher};
use serde_json::Value;

use crate::config::load_cfg;
use crate::emit;

const AI_EXAMPLES: &str = "\
Examples:
  mud ai workflow list
  mud ai workflow inspect burst-cull
  mud ai run burst-cull --lib ./library.sqlite --query \"all\"
  mud ai run burst-cull --lib ./library.sqlite --model gemini/gemini-2.5-flash --oracle auto
  mud ai workflow save ./my_cull.js --id my-cull --title \"My Cull\"
  mud ai workflow trust my-cull --cap commit
  mud ai workflow test burst-cull --lib ./library.sqlite --replay fixtures.json";

#[derive(Args)]
#[command(after_help = AI_EXAMPLES)]
pub(crate) struct AiArgs {
    /// Target SQLite Library (.sqlite/.db) (defaults to local SQLite Library).
    #[arg(
        long = "library",
        visible_alias = "lib",
        alias = "catalog",
        global = true,
        value_name = "PATH"
    )]
    pub library: Option<PathBuf>,
    #[command(subcommand)]
    pub cmd: AiCmd,
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum AiCapArg {
    ReadOnly,
    #[default]
    StageOnly,
    #[value(alias = "commit-with-undo", alias = "commit_with_undo")]
    Commit,
}

impl From<AiCapArg> for CapabilityLevel {
    fn from(value: AiCapArg) -> Self {
        match value {
            AiCapArg::ReadOnly => Self::ReadOnly,
            AiCapArg::StageOnly => Self::StageOnly,
            AiCapArg::Commit => Self::CommitWithUndo,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum OracleModeArg {
    #[default]
    Auto,
    Vlm,
    Human,
}

#[derive(Subcommand)]
pub(crate) enum AiCmd {
    /// Execute a built-in workflow, saved `workflow.saved` doc, or local `.js`/`.toml` script.
    Run {
        /// Built-in workflow ID (`burst-cull`, `target-look`), saved ID, or `.js`/`.toml` file path.
        workflow_or_script: String,
        /// Optional catalog search query parameter passed via `__mudWorkflowInput.query`.
        #[arg(long)]
        query: Option<String>,
        /// Extra workflow input parameter (`key=value`; repeatable).
        #[arg(long = "param", value_name = "K=V")]
        params: Vec<String>,
        /// Execution capability tier (default: stage-only).
        #[arg(long, value_enum, default_value = "stage-only")]
        cap: AiCapArg,
        /// Optional replay fixture JSON file for deterministic `ask(...)` responses.
        #[arg(long, value_name = "PATH")]
        replay: Option<PathBuf>,
        /// Model spec override (e.g. `gemini/gemini-2.5-flash`, `grok/grok-4`, `openai/gpt-4o-mini`).
        #[arg(long, value_name = "SPEC")]
        model: Option<String>,
        /// Oracle backend mode (`auto`, `vlm`, or `human`).
        #[arg(long, value_enum, default_value = "auto")]
        oracle: OracleModeArg,
        /// Escalate `ask(...)` calls interactively on stdin/stderr.
        #[arg(long)]
        interactive: bool,
        /// Fail instead of abstaining when `ask(...)` has no answer.
        #[arg(long)]
        strict_oracle: bool,
        /// Maximum `ask(...)` oracle calls permitted for this run.
        #[arg(long, default_value_t = 32)]
        max_oracle_calls: usize,
    },
    /// Inspect, save, trust, and replay-test Mudroom workflows.
    Workflow {
        #[command(subcommand)]
        cmd: WorkflowSubcmd,
    },
}

#[derive(Subcommand)]
pub(crate) enum WorkflowSubcmd {
    /// List built-in workflows (`burst-cull`, `target-look`) and saved `workflow.saved` docs.
    List,
    /// Inspect a workflow's metadata, parameter schema, TOFU trust status, and JS source.
    Inspect {
        /// Workflow ID (`burst-cull`, `target-look`, or saved ID).
        id: String,
    },
    /// Save a local `.js` script (or `.toml` bundle) as a `workflow.saved` WorkspaceDoc.
    Save {
        /// Path to `.js` script or `.toml` `mudroom.workflow@v1` bundle.
        script: PathBuf,
        /// Target workflow document ID.
        #[arg(long)]
        id: String,
        /// Optional human-readable workflow title.
        #[arg(long)]
        title: Option<String>,
        /// Optional description.
        #[arg(long)]
        description: Option<String>,
        /// Bundle capability annotation (default: stage-only).
        #[arg(long, value_enum, default_value = "stage-only")]
        cap: AiCapArg,
        /// Immediately pin TOFU trust for this saved workflow hash.
        #[arg(long)]
        trust: bool,
    },
    /// Pin (or revoke) local BLAKE3 TOFU trust for a workflow ID.
    Trust {
        /// Workflow ID.
        id: String,
        /// Maximum capability tier to trust (default: commit).
        #[arg(long, value_enum, default_value = "commit")]
        cap: AiCapArg,
        /// Revoke local TOFU trust instead of trusting.
        #[arg(long)]
        revoke: bool,
    },
    /// Replay-test a workflow against deterministic `ask(...)` fixtures.
    Test {
        /// Workflow ID (`burst-cull`, `target-look`, saved ID, or `.js`/`.toml` file).
        id: String,
        /// Replay fixture JSON file (`entries` / `sequence`).
        #[arg(long, value_name = "PATH")]
        replay: Option<PathBuf>,
        /// Fail if any `ask(...)` call abstains.
        #[arg(long)]
        strict_oracle: bool,
    },
}

/// Resolves a workflow by ID (`workflow.saved` / built-in) or local `.js`/`.toml` file (CLI only).
fn resolve_workflow_bundle_or_path(
    id_or_path: &str,
    lib_opt: Option<&LibraryStore>,
) -> Result<(WorkflowBundle, bool, bool)> {
    let trimmed = id_or_path.trim();
    if trimmed.is_empty() {
        bail!("workflow ID or script path must not be empty");
    }
    let path = Path::new(trimmed);
    if !path.is_file() {
        return resolve_workflow_by_id(trimmed, lib_opt);
    }
    if let Ok(found) = resolve_workflow_by_id(trimmed, lib_opt) {
        return Ok(found);
    }

    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("read workflow file {}", path.display()))?;
    if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("toml"))
    {
        let bundle = WorkflowBundle::from_toml(&raw)
            .map_err(|e| anyhow!("parse workflow TOML {}: {e}", path.display()))?;
        return Ok((bundle, false, false));
    }
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("local-script");
    let bundle = WorkflowBundle::new(stem, stem, format!("Local script {}", path.display()), raw);
    Ok((bundle, false, false))
}

struct StrictOracleBackend {
    inner: Arc<dyn AskBackend>,
}

impl AskBackend for StrictOracleBackend {
    fn provider_name(&self) -> &str {
        self.inner.provider_name()
    }

    fn model_name(&self) -> &str {
        self.inner.model_name()
    }

    fn invoke(
        &self,
        req: &AskRequest,
        ctx: &AskBackendContext,
    ) -> std::result::Result<AskBackendReply, AskError> {
        match self.inner.invoke(req, ctx)? {
            AskBackendReply::Abstain { reason } => Err(AskError::BackendError(format!(
                "STRICT_ORACLE: oracle abstained ({reason})"
            ))),
            other => Ok(other),
        }
    }
}

struct CliInteractivePrompt;

impl HumanPromptHandler for CliInteractivePrompt {
    fn prompt_human(
        &self,
        request: HumanEscalationRequest,
    ) -> std::result::Result<HumanEscalationResponse, AskError> {
        let mut err = std::io::stderr();
        let _ = writeln!(err, "\n[ai ask] {}", request.prompt);
        let _ = writeln!(err, "[schema] {}", request.output_schema);
        let _ = write!(err, "Enter JSON answer (or empty line to abstain): ");
        let _ = err.flush();

        let mut line = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut line)
            .map_err(|e| AskError::BackendError(format!("read stdin: {e}")))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Ok(HumanEscalationResponse::Abstain(
                "user skipped interactive prompt".to_string(),
            ));
        }
        let val: Value = serde_json::from_str(trimmed)
            .map_err(|e| AskError::SchemaValidation(format!("invalid JSON answer: {e}")))?;
        Ok(HumanEscalationResponse::Answer(val))
    }
}

fn resolve_cli_lib_path(explicit: Option<&PathBuf>) -> Result<PathBuf> {
    let cfg = load_cfg(&crate::config::ConfigArgs::default())?.config;
    let mut path = match explicit {
        Some(p) => p.clone(),
        None => resolve_library_path(None, Some(&cfg)),
    };
    if path.is_dir() {
        path = path.join("library.sqlite");
    }
    Ok(path)
}

fn try_open_cli_lib(explicit: Option<&PathBuf>) -> Result<(PathBuf, Option<LibraryStore>)> {
    let path = resolve_cli_lib_path(explicit)?;
    if explicit.is_some() {
        let lib = LibraryStore::open_existing(&path)
            .with_context(|| format!("open SQLite library {}", path.display()))?;
        return Ok((path, Some(lib)));
    }
    if path.is_file() {
        let lib = LibraryStore::open_existing(&path)
            .with_context(|| format!("open SQLite library {}", path.display()))?;
        return Ok((path, Some(lib)));
    }
    Ok((path, None))
}

fn parse_param_pairs(pairs: &[String], query_opt: Option<&str>) -> Result<Value> {
    let mut map = serde_json::Map::new();
    if let Some(q) = query_opt {
        map.insert("query".to_string(), Value::String(q.to_string()));
    }
    for pair in pairs {
        let Some((k, v)) = pair.split_once('=') else {
            bail!("invalid --param '{pair}' (expected key=value)");
        };
        let key = k.trim();
        if key.is_empty() {
            bail!("empty parameter key in --param '{pair}'");
        }
        let val = serde_json::from_str::<Value>(v.trim())
            .unwrap_or_else(|_| Value::String(v.trim().to_string()));
        map.insert(key.to_string(), val);
    }
    Ok(Value::Object(map))
}

struct CliAskRuntimeOptions<'a> {
    replay_path: Option<&'a PathBuf>,
    embedded_fixture: Option<&'a Value>,
    model_override: Option<&'a str>,
    oracle: OracleModeArg,
    interactive: bool,
    strict_oracle: bool,
    replay_only: bool,
    max_oracle_calls: usize,
    media_resolver: Option<Arc<dyn MediaResolver>>,
}

fn build_cli_ask_runtime(opts: CliAskRuntimeOptions<'_>) -> Result<Arc<AskRuntime>> {
    let mut backend: Arc<dyn AskBackend> = if let Some(rp) = opts.replay_path {
        let raw = std::fs::read_to_string(rp)
            .with_context(|| format!("read replay fixture {}", rp.display()))?;
        let val: Value = serde_json::from_str(&raw)
            .with_context(|| format!("parse replay fixture JSON {}", rp.display()))?;
        Arc::new(
            ReplayMockBackend::from_replay_json(&val)
                .map_err(|e| anyhow!("invalid replay fixture {}: {e}", rp.display()))?,
        )
    } else if let Some(fix) = opts.embedded_fixture {
        Arc::new(
            ReplayMockBackend::from_replay_json(fix)
                .map_err(|e| anyhow!("invalid embedded replay fixture: {e}"))?,
        )
    } else if opts.replay_only {
        Arc::new(ReplayMockBackend::new())
    } else {
        match (opts.oracle, opts.interactive) {
            (OracleModeArg::Vlm, true) => {
                bail!("--oracle vlm cannot be combined with --interactive");
            }
            (OracleModeArg::Human, _) | (OracleModeArg::Auto, true) => {
                Arc::new(HumanUiBackend::new(Arc::new(CliInteractivePrompt)))
            }
            (OracleModeArg::Vlm, false) | (OracleModeArg::Auto, false) => Arc::new(
                impromptu_backend_from_env(opts.model_override, opts.media_resolver)?,
            ),
        }
    };

    if opts.strict_oracle {
        backend = Arc::new(StrictOracleBackend { inner: backend });
    }

    Ok(Arc::new(AskRuntime::new(
        backend,
        AskConfig {
            max_oracle_calls: opts.max_oracle_calls,
            ..AskConfig::default()
        },
    )))
}

pub(crate) fn cmd_ai(args: AiArgs, json: bool) -> Result<()> {
    match args.cmd {
        AiCmd::Run {
            workflow_or_script,
            query,
            params,
            cap,
            replay,
            model,
            oracle,
            interactive,
            strict_oracle,
            max_oracle_calls,
        } => {
            let cfg = load_cfg(&crate::config::ConfigArgs::default())?.config;
            let (lib_path, lib_opt) = try_open_cli_lib(args.library.as_ref())?;
            let (bundle, saved, is_builtin) =
                resolve_workflow_bundle_or_path(&workflow_or_script, lib_opt.as_ref())?;
            let requested_cap: CapabilityLevel = cap.into();
            let trust = load_trust_store(Some(&lib_path))?;
            let is_local_file = !saved && !is_builtin;

            let dispatcher = Arc::new(MudHostDispatcher::new(
                Some(lib_path.clone()),
                cfg,
                requested_cap,
            ));
            let media_resolver: Arc<dyn MediaResolver> =
                Arc::clone(&dispatcher) as Arc<dyn MediaResolver>;
            let host = AgentHostClient::new(Arc::new(ArcHostTransport(dispatcher)), requested_cap);
            let input_val = parse_param_pairs(&params, query.as_deref())?;
            let ask_rt = build_cli_ask_runtime(CliAskRuntimeOptions {
                replay_path: replay.as_ref(),
                embedded_fixture: None,
                model_override: model.as_deref(),
                oracle,
                interactive,
                strict_oracle,
                replay_only: false,
                max_oracle_calls,
                media_resolver: Some(media_resolver),
            })?;

            let mut js_cfg = JsRunConfig::default();
            if !input_val.as_object().is_none_or(serde_json::Map::is_empty) {
                js_cfg.input = Some(input_val);
            }

            let (effective_cap, output) = if is_local_file
                && requested_cap == CapabilityLevel::CommitWithUndo
            {
                bail!(
                    "local script '{}' must be saved and TOFU-trusted before running with --cap commit",
                    workflow_or_script
                );
            } else if is_local_file {
                let scoped = host.with_capped_capability(requested_cap);
                let out = JsRunner::new(scoped, Some(ask_rt))
                    .run(&bundle.source, js_cfg)
                    .map_err(|e| anyhow!("{e}"))?;
                (requested_cap, out)
            } else {
                let res = run_workflow(
                    &host,
                    Some(ask_rt),
                    &trust,
                    &bundle,
                    WorkflowRunConfig {
                        requested_capability: Some(requested_cap),
                        require_commit_trust: requested_cap == CapabilityLevel::CommitWithUndo,
                        js_config: js_cfg,
                    },
                )
                .map_err(|e| anyhow!("{e}"))?;
                (res.effective_capability, res.output)
            };

            let payload = serde_json::json!({
                "workflow_id": bundle.id,
                "source_blake3": bundle.source_blake3,
                "capability": effective_cap,
                "oracle_calls_used": output.oracle_calls_used,
                "oracle_cost_usd": output.oracle_cost_usd,
                "active_ms": output.active_elapsed.as_millis(),
                "logs": output.logs,
                "result": output.value,
            });
            emit(json, &payload, || {
                println!(
                    "workflow={} cap={:?} oracle_calls={} active_ms={}",
                    bundle.id,
                    effective_cap,
                    output.oracle_calls_used,
                    output.active_elapsed.as_millis()
                );
                if let Some(pid) = output
                    .value
                    .get("proposal")
                    .and_then(|p| p.get("proposal_id"))
                    .and_then(Value::as_str)
                {
                    println!("staged_proposal={pid}");
                }
                println!(
                    "{}",
                    serde_json::to_string_pretty(&output.value).unwrap_or_default()
                );
            })
        }
        AiCmd::Workflow { cmd } => cmd_workflow(args.library.as_ref(), cmd, json),
    }
}

fn cmd_workflow(lib_arg: Option<&PathBuf>, cmd: WorkflowSubcmd, json: bool) -> Result<()> {
    match cmd {
        WorkflowSubcmd::List => {
            let (lib_path, lib_opt) = try_open_cli_lib(lib_arg)?;
            let trust = load_trust_store(Some(&lib_path))?;
            let items = list_workflows_with_library(lib_opt.as_ref(), &trust)?;
            emit(json, &serde_json::json!({ "workflows": items }), || {
                for w in &items {
                    let origin = if w.saved { "saved" } else { "builtin" };
                    let trusted = if w.trusted { "trusted" } else { "untrusted" };
                    println!(
                        "{}\t{}\t{}\t{}\t{}",
                        w.id,
                        origin,
                        trusted,
                        &w.source_blake3[..12.min(w.source_blake3.len())],
                        w.title
                    );
                }
            })
        }
        WorkflowSubcmd::Inspect { id } => {
            let (lib_path, lib_opt) = try_open_cli_lib(lib_arg)?;
            let trust = load_trust_store(Some(&lib_path))?;
            let (bundle, saved, is_builtin) = resolve_workflow_by_id(&id, lib_opt.as_ref())?;
            let info = bundle_to_info(&bundle, &trust, saved, is_builtin);
            emit(json, &info, || {
                println!(
                    "id={}\ntitle={}\nsaved={}\nbuiltin={}\ntrusted={}\nblake3={}\n\n{}",
                    info.id,
                    info.title,
                    info.saved,
                    info.is_builtin,
                    info.trusted,
                    info.source_blake3,
                    info.source
                );
            })
        }
        WorkflowSubcmd::Save {
            script,
            id,
            title,
            description,
            cap,
            trust: pin_trust,
        } => {
            let cfg = load_cfg(&crate::config::ConfigArgs::default())?.config;
            let lib_path = resolve_cli_lib_path(lib_arg)?;
            let _ = LibraryStore::open_existing(&lib_path)
                .with_context(|| format!("open SQLite library {}", lib_path.display()))?;
            let raw = std::fs::read_to_string(&script)
                .with_context(|| format!("read script {}", script.display()))?;
            let requested_cap: CapabilityLevel = cap.into();
            let (source, resolved_title, resolved_desc) = if script
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("toml"))
            {
                let parsed = WorkflowBundle::from_toml(&raw)
                    .map_err(|e| anyhow!("parse workflow TOML {}: {e}", script.display()))?;
                (
                    parsed.source,
                    title.unwrap_or(parsed.title),
                    description.unwrap_or(parsed.description),
                )
            } else {
                (
                    raw,
                    title.unwrap_or_else(|| id.clone()),
                    description.unwrap_or_default(),
                )
            };

            let dispatcher = Arc::new(MudHostDispatcher::new(
                Some(lib_path.clone()),
                cfg,
                CapabilityLevel::StageOnly,
            ));
            let host = AgentHostClient::new(
                Arc::new(ArcHostTransport(dispatcher)),
                CapabilityLevel::StageOnly,
            );
            let bundle_in =
                WorkflowBundle::new(&id, resolved_title.trim(), resolved_desc.trim(), source)
                    .with_capability(requested_cap);
            let (bundle, trust) =
                save_workflow_doc_and_trust(Some(&lib_path), &host, bundle_in, pin_trust)?;
            let info = bundle_to_info(&bundle, &trust, true, false);
            emit(json, &info, || {
                println!(
                    "saved workflow={} blake3={} trusted={}",
                    info.id, info.source_blake3, info.trusted
                );
            })
        }
        WorkflowSubcmd::Trust { id, cap, revoke } => {
            let (lib_path, lib_opt) = try_open_cli_lib(lib_arg)?;
            let mut trust = load_trust_store(Some(&lib_path))?;
            let (bundle, saved, is_builtin) = resolve_workflow_by_id(&id, lib_opt.as_ref())?;
            if revoke {
                trust.revoke(&bundle.id);
            } else {
                trust.trust_hash_with_capability(&bundle.id, &bundle.source_blake3, cap.into());
            }
            save_trust_store(Some(&lib_path), &trust)?;
            let info = bundle_to_info(&bundle, &trust, saved, is_builtin);
            emit(json, &info, || {
                println!(
                    "{} workflow={} blake3={} trusted={}",
                    if revoke { "revoked" } else { "trusted" },
                    info.id,
                    info.source_blake3,
                    info.trusted
                );
            })
        }
        WorkflowSubcmd::Test {
            id,
            replay,
            strict_oracle,
        } => {
            let cfg = load_cfg(&crate::config::ConfigArgs::default())?.config;
            let (lib_path, lib_opt) = try_open_cli_lib(lib_arg)?;
            let (bundle, _, _) = resolve_workflow_bundle_or_path(&id, lib_opt.as_ref())?;
            let trust = load_trust_store(Some(&lib_path))?;
            let dispatcher = Arc::new(MudHostDispatcher::new(
                Some(lib_path),
                cfg,
                CapabilityLevel::StageOnly,
            ));
            let host = AgentHostClient::new(
                Arc::new(ArcHostTransport(dispatcher)),
                CapabilityLevel::StageOnly,
            );
            let ask_rt = build_cli_ask_runtime(CliAskRuntimeOptions {
                replay_path: replay.as_ref(),
                embedded_fixture: bundle.replay_fixture.as_ref(),
                model_override: None,
                oracle: OracleModeArg::Auto,
                interactive: false,
                strict_oracle,
                replay_only: true,
                max_oracle_calls: 32,
                media_resolver: None,
            })?;
            let res = run_workflow(
                &host,
                Some(ask_rt),
                &trust,
                &bundle,
                WorkflowRunConfig {
                    requested_capability: Some(CapabilityLevel::StageOnly),
                    require_commit_trust: false,
                    js_config: JsRunConfig::default(),
                },
            )
            .map_err(|e| anyhow!("{e}"))?;
            let payload = serde_json::json!({
                "workflow_id": bundle.id,
                "source_blake3": blake3_hex(&bundle.source),
                "effective_capability": res.effective_capability,
                "oracle_calls_used": res.output.oracle_calls_used,
                "oracle_cost_usd": res.output.oracle_cost_usd,
                "result": res.output.value,
            });
            emit(json, &payload, || {
                println!(
                    "test passed workflow={} oracle_calls={} result={}",
                    bundle.id,
                    res.output.oracle_calls_used,
                    serde_json::to_string(&res.output.value).unwrap_or_default()
                );
            })
        }
    }
}
