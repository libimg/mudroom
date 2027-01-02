use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use mudroom_ai::{
    AgentHostClient, ImpromptuAskBackend, MediaResolver, TofuTrustStore, WORKFLOW_DOCS_NAMESPACE,
    WorkflowBundle, builtin_workflows, save_workflow,
};
use mudroom_api::generated::CapabilityLevel;
use mudroom_catalog::LibraryStore;
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Clone, Serialize)]
pub struct WorkflowParamField {
    pub name: &'static str,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub label: &'static str,
    pub default: Value,
    pub placeholder: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkflowInfo {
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

pub fn load_trust_store(lib_path: Option<&Path>) -> Result<TofuTrustStore> {
    let path = workflow_trust_path(lib_path);
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("parse TOFU trust store {}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(TofuTrustStore::new()),
        Err(err) => Err(err).with_context(|| format!("read TOFU trust store {}", path.display())),
    }
}

pub fn save_trust_store(lib_path: Option<&Path>, trust: &TofuTrustStore) -> Result<()> {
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

pub fn bundle_to_info(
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

pub fn list_workflows_with_library(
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
pub fn resolve_workflow_by_id(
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

pub fn save_workflow_doc_and_trust(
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

pub fn impromptu_backend_from_env(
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
