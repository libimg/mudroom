//! Isolated AI workflow runtime CLI (`mud ai {run, workflow ...}`) and shared workflow/TOFU helpers.

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Subcommand, ValueEnum};
use mudroom_ai::{
    AgentHostClient, AskBackend, AskBackendContext, AskBackendReply, AskConfig, AskError,
    AskRequest, AskRuntime, HumanEscalationRequest, HumanEscalationResponse, HumanPromptHandler,
    HumanUiBackend, ImpromptuAskBackend, JsRunConfig, JsRunner, MediaResolver, ReplayMockBackend,
    TofuTrustStore, WORKFLOW_DOCS_NAMESPACE, WorkflowBundle, WorkflowRunConfig, blake3_hex,
    builtin_workflows, run_workflow, save_workflow,
};
use mudroom_api::generated::CapabilityLevel;
use mudroom_catalog::{LibraryStore, resolve_library_path};
use serde::Serialize;
use serde_json::Value;

use crate::config::load_cfg;
use crate::emit;
use crate::host_rpc::{ArcHostTransport, MudHostDispatcher};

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

#[derive(Debug, Clone, Serialize)]
pub(crate) struct WorkflowParamField {
    pub name: &'static str,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub label: &'static str,
    pub default: Value,
    pub placeholder: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct WorkflowInfo {
    pub id: String,
    pub title: String,
    pub description: String,
    pub capability: CapabilityLevel,
    pub source: String,
    pub source_blake3: String,
    pub trusted: bool,
    pub saved: bool,
    pub is_builtin: bool,
    pub params_schema: Vec<WorkflowParamField>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replay_fixture: Option<Value>,
}

pub(crate) fn params_schema_for_workflow(id: &str) -> Vec<WorkflowParamField> {
    match id {
        "burst-cull" => vec![
            WorkflowParamField {
                name: "query",
                kind: "string",
                label: "Query",
                default: Value::String("all".to_string()),
                placeholder: "all or rating:>=3",
            },
            WorkflowParamField {
                name: "burst_window_ms",
                kind: "number",
                label: "Burst Window (ms)",
                default: serde_json::json!(2000),
                placeholder: "2000",
            },
            WorkflowParamField {
                name: "sharpness_min",
                kind: "number",
                label: "Min Sharpness",
                default: serde_json::json!(0.35),
                placeholder: "0.35",
            },
            WorkflowParamField {
                name: "tie_delta",
                kind: "number",
                label: "Tie Delta",
                default: serde_json::json!(0.15),
                placeholder: "0.15",
            },
            WorkflowParamField {
                name: "limit",
                kind: "number",
                label: "Max Assets",
                default: serde_json::json!(100),
                placeholder: "100",
            },
        ],
        "target-look" => vec![
            WorkflowParamField {
                name: "query",
                kind: "string",
                label: "Query",
                default: Value::String("all".to_string()),
                placeholder: "all or tag:Wedding",
            },
            WorkflowParamField {
                name: "ref_asset_id",
                kind: "string",
                label: "Reference Asset ID",
                default: Value::String(String::new()),
                placeholder: "First matching asset if empty",
            },
            WorkflowParamField {
                name: "strength",
                kind: "number",
                label: "Strength",
                default: serde_json::json!(1.0),
                placeholder: "1.0",
            },
            WorkflowParamField {
                name: "variant_id",
                kind: "string",
                label: "Variant ID",
                default: Value::String("target_look".to_string()),
                placeholder: "target_look",
            },
            WorkflowParamField {
                name: "limit",
                kind: "number",
                label: "Max Assets",
                default: serde_json::json!(100),
                placeholder: "100",
            },
        ],
        _ => vec![
            WorkflowParamField {
                name: "query",
                kind: "string",
                label: "Query",
                default: Value::String("all".to_string()),
                placeholder: "all or rating:>=3",
            },
            WorkflowParamField {
                name: "limit",
                kind: "number",
                label: "Max Assets",
                default: serde_json::json!(100),
                placeholder: "100",
            },
        ],
    }
}

pub(crate) fn workflow_trust_path(lib_path: Option<&Path>) -> PathBuf {
    if let Some(lp) = lib_path {
        let dir = if lp.is_dir() {
            lp
        } else {
            lp.parent().unwrap_or_else(|| Path::new("."))
        };
        return dir.join("workflow_trust.json");
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg)
            .join("mudroom")
            .join("workflow_trust.json");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home)
            .join(".config")
            .join("mudroom")
            .join("workflow_trust.json");
    }
    PathBuf::from("workflow_trust.json")
}

pub(crate) fn load_trust_store(lib_path: Option<&Path>) -> Result<TofuTrustStore> {
    let path = workflow_trust_path(lib_path);
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("parse TOFU trust store {}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(TofuTrustStore::new()),
        Err(err) => Err(err).with_context(|| format!("read TOFU trust store {}", path.display())),
    }
}

pub(crate) fn save_trust_store(lib_path: Option<&Path>, trust: &TofuTrustStore) -> Result<()> {
    let path = workflow_trust_path(lib_path);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("create trust store directory {}", parent.display()))?;
    let json = serde_json::to_vec_pretty(trust)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("create temp trust file in {}", parent.display()))?;
    tmp.write_all(&json)?;
    tmp.flush()?;
    tmp.persist(&path)
        .map_err(|e| anyhow!("persist trust store {}: {}", path.display(), e.error))?;
    Ok(())
}

pub(crate) fn bundle_to_info(
    bundle: &WorkflowBundle,
    trust: &TofuTrustStore,
    saved: bool,
    is_builtin: bool,
) -> WorkflowInfo {
    WorkflowInfo {
        id: bundle.id.clone(),
        title: bundle.title.clone(),
        description: bundle.description.clone(),
        capability: bundle.capability,
        source: bundle.source.clone(),
        source_blake3: bundle.source_blake3.clone(),
        trusted: trust.is_trusted(bundle),
        saved,
        is_builtin,
        params_schema: params_schema_for_workflow(&bundle.id),
        replay_fixture: bundle.replay_fixture.clone(),
    }
}

pub(crate) fn list_workflows_with_library(
    lib_opt: Option<&LibraryStore>,
    trust: &TofuTrustStore,
) -> Result<Vec<WorkflowInfo>> {
    let builtins = builtin_workflows();
    let builtin_ids: std::collections::HashSet<String> =
        builtins.iter().map(|b| b.id.clone()).collect();
    let mut by_id: BTreeMap<String, WorkflowInfo> = BTreeMap::new();
    for b in &builtins {
        by_id.insert(b.id.clone(), bundle_to_info(b, trust, false, true));
    }

    if let Some(lib) = lib_opt
        && let Ok(docs) = lib.list_workspace_docs(Some(WORKFLOW_DOCS_NAMESPACE))
    {
        for (doc, _) in docs {
            if let Ok(bundle) = serde_json::from_str::<WorkflowBundle>(&doc.payload_json)
                && bundle.verify_integrity().is_ok()
                && bundle.id == doc.doc_id
            {
                let is_builtin = builtin_ids.contains(&bundle.id);
                by_id.insert(
                    bundle.id.clone(),
                    bundle_to_info(&bundle, trust, true, is_builtin),
                );
            }
        }
    }

    let mut out = Vec::new();
    for b in builtins {
        if let Some(info) = by_id.remove(&b.id) {
            out.push(info);
        }
    }
    for (_, info) in by_id {
        out.push(info);
    }
    Ok(out)
}

/// Resolves a workflow strictly by registered ID (`workflow.saved` WorkspaceDoc or built-in).
/// Never accesses the local filesystem so HTTP callers cannot read or execute arbitrary paths.
pub(crate) fn resolve_workflow_by_id(
    id: &str,
    lib_opt: Option<&LibraryStore>,
) -> Result<(WorkflowBundle, bool, bool)> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        bail!("workflow ID must not be empty");
    }

    let is_builtin = builtin_workflows().iter().any(|b| b.id == trimmed);

    if let Some(lib) = lib_opt
        && let Some((doc, _)) = lib
            .get_workspace_doc(WORKFLOW_DOCS_NAMESPACE, trimmed)
            .with_context(|| format!("read saved workflow '{trimmed}'"))?
    {
        let bundle: WorkflowBundle = serde_json::from_str(&doc.payload_json)
            .with_context(|| format!("parse saved workflow '{trimmed}'"))?;
        bundle
            .verify_integrity()
            .map_err(|e| anyhow!("saved workflow '{trimmed}' failed integrity check: {e}"))?;
        if bundle.id != trimmed {
            bail!(
                "saved workflow doc '{trimmed}' has mismatched bundle id '{}'",
                bundle.id
            );
        }
        return Ok((bundle, true, is_builtin));
    }

    if let Some(b) = builtin_workflows().into_iter().find(|b| b.id == trimmed) {
        return Ok((b, false, true));
    }

    bail!("workflow '{trimmed}' not found")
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

pub(crate) fn save_workflow_doc_and_trust(
    lib_path: Option<&Path>,
    host: &AgentHostClient,
    bundle: WorkflowBundle,
    pin_trust: bool,
) -> Result<(WorkflowBundle, TofuTrustStore)> {
    let mut trust = load_trust_store(lib_path)?;
    save_workflow(host, &bundle).map_err(|e| anyhow!("save workflow '{}': {e}", bundle.id))?;

    if pin_trust {
        trust.trust_hash_with_capability(&bundle.id, &bundle.source_blake3, bundle.capability);
        save_trust_store(lib_path, &trust)?;
    }
    Ok((bundle, trust))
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

pub(crate) fn impromptu_backend_from_env(
    model_override: Option<&str>,
    media_resolver: Option<Arc<dyn MediaResolver>>,
) -> Result<ImpromptuAskBackend> {
    let mut backend =
        ImpromptuAskBackend::from_env_and_impromptu(model_override).map_err(|e| anyhow!("{e}"))?;
    if let Some(resolver) = media_resolver {
        backend = backend.with_media_resolver(resolver);
    }
    Ok(backend)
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
