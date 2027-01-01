//! Saved workflows (`mudroom.workflow@v1`), `workflow.saved` host persistence,
//! BLAKE3 TOFU trust store, and built-in reference workflows.

use std::collections::BTreeMap;
use std::sync::Arc;

use mudroom_api::generated::{CapabilityLevel, HostRpcError, WorkspaceDocRecord};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::ask::AskRuntime;
use crate::host::{AgentHostClient, capability_rank};
use crate::js_runner::{JsRunConfig, JsRunError, JsRunOutput, JsRunner};

/// Canonical schema tag for persisted Mudroom workflow bundles.
pub const WORKFLOW_BUNDLE_SCHEMA: &str = "mudroom.workflow@v1";

/// Workspace document namespace used for saved workflows (`mud.workspace_docs_*`).
pub const WORKFLOW_DOCS_NAMESPACE: &str = "workflow.saved";

/// Embedded built-in burst culling workflow JS source.
pub const BUILTIN_BURST_CULL_JS: &str = include_str!("../workflows/burst-cull.js");

/// Embedded built-in target look matching workflow JS source.
pub const BUILTIN_TARGET_LOOK_JS: &str = include_str!("../workflows/target-look.js");

/// Errors returned by workflow bundle parsing, TOFU verification, persistence, or execution.
#[derive(Debug, Error)]
pub enum WorkflowError {
    #[error("INVALID_WORKFLOW_BUNDLE: {0}")]
    InvalidBundle(String),
    #[error("WORKFLOW_HASH_MISMATCH: expected '{expected}', got '{actual}'")]
    IntegrityMismatch { expected: String, actual: String },
    #[error(
        "UNTRUSTED_WORKFLOW: workflow '{workflow_id}' (blake3={source_blake3}) is not TOFU-trusted for commit_with_undo"
    )]
    UntrustedWorkflow {
        workflow_id: String,
        source_blake3: String,
    },
    #[error("HOST_RPC_ERROR: {0}")]
    HostRpc(#[from] HostRpcError),
    #[error("JS_EXECUTION_ERROR: {0}")]
    JsRun(#[from] JsRunError),
    #[error("WORKFLOW_TOML_ERROR: {0}")]
    Toml(String),
    #[error("WORKFLOW_JSON_ERROR: {0}")]
    Json(#[from] serde_json::Error),
}

const fn default_version() -> u32 {
    1
}

const fn default_capability() -> CapabilityLevel {
    CapabilityLevel::StageOnly
}

/// Serializable `mudroom.workflow@v1` bundle (TOML manifest + JS source + optional replay fixture).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowBundle {
    pub schema: String,
    pub id: String,
    pub title: String,
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_capability")]
    pub capability: CapabilityLevel,
    pub source: String,
    pub source_blake3: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_fixture: Option<Value>,
}

impl WorkflowBundle {
    /// Constructs a new [`WorkflowBundle`] and computes its `source_blake3` digest.
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        description: impl Into<String>,
        source: impl Into<String>,
    ) -> Self {
        let source_str = source.into();
        let digest = blake3_hex(&source_str);
        Self {
            schema: WORKFLOW_BUNDLE_SCHEMA.to_string(),
            id: id.into(),
            title: title.into(),
            version: 1,
            description: description.into(),
            capability: CapabilityLevel::StageOnly,
            source: source_str,
            source_blake3: digest,
            replay_fixture: None,
        }
    }

    /// Sets the requested capability tier on the bundle.
    #[must_use]
    pub const fn with_capability(mut self, capability: CapabilityLevel) -> Self {
        self.capability = capability;
        self
    }

    /// Attaches an optional `fixtures/replay.json` payload.
    #[must_use]
    pub fn with_replay_fixture(mut self, fixture: Value) -> Self {
        self.replay_fixture = Some(fixture);
        self
    }

    /// Parses a [`WorkflowBundle`] from TOML manifest text and validates its integrity.
    pub fn from_toml(toml_str: &str) -> Result<Self, WorkflowError> {
        let bundle: Self =
            toml::from_str(toml_str).map_err(|err| WorkflowError::Toml(err.to_string()))?;
        bundle.verify_integrity()?;
        Ok(bundle)
    }

    /// Serializes this [`WorkflowBundle`] to TOML text.
    pub fn to_toml(&self) -> Result<String, WorkflowError> {
        self.verify_integrity()?;
        toml::to_string_pretty(self).map_err(|err| WorkflowError::Toml(err.to_string()))
    }

    /// Verifies schema, required fields, and `blake3(source) == source_blake3`.
    pub fn verify_integrity(&self) -> Result<(), WorkflowError> {
        if self.schema != WORKFLOW_BUNDLE_SCHEMA {
            return Err(WorkflowError::InvalidBundle(format!(
                "unsupported schema '{}', expected '{WORKFLOW_BUNDLE_SCHEMA}'",
                self.schema
            )));
        }
        if self.id.trim().is_empty() || self.id.chars().any(char::is_control) {
            return Err(WorkflowError::InvalidBundle(
                "workflow id must be non-empty without control characters".to_string(),
            ));
        }
        if self.title.trim().is_empty() {
            return Err(WorkflowError::InvalidBundle(
                "workflow title must not be empty".to_string(),
            ));
        }
        if self.source.trim().is_empty() {
            return Err(WorkflowError::InvalidBundle(
                "workflow source must not be empty".to_string(),
            ));
        }
        let actual = blake3_hex(&self.source);
        if actual != self.source_blake3 {
            return Err(WorkflowError::IntegrityMismatch {
                expected: self.source_blake3.clone(),
                actual,
            });
        }
        Ok(())
    }
}

/// Computes lowercase hex BLAKE3 digest of `source`.
#[must_use]
pub fn blake3_hex(source: &str) -> String {
    blake3::hash(source.as_bytes()).to_hex().to_string()
}

/// Pinned TOFU trust entry binding a workflow hash to its maximum approved capability tier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TofuPin {
    source_blake3: String,
    max_capability: CapabilityLevel,
}

/// Local Trust-On-First-Use (TOFU) pin store mapping `workflow_id -> (blake3(source), max_capability)`.
///
/// Synced or previously unseen workflows are never trusted for `commit_with_undo`
/// until explicitly pinned here, and any source modification or capability elevation invalidates trust.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TofuTrustStore {
    pinned: BTreeMap<String, TofuPin>,
}

impl TofuTrustStore {
    /// Creates an empty [`TofuTrustStore`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Pins `bundle.id` to `bundle.source_blake3` and `bundle.capability` after verifying integrity.
    pub fn trust_bundle(&mut self, bundle: &WorkflowBundle) -> Result<(), WorkflowError> {
        bundle.verify_integrity()?;
        self.pinned.insert(
            bundle.id.clone(),
            TofuPin {
                source_blake3: bundle.source_blake3.clone(),
                max_capability: bundle.capability,
            },
        );
        Ok(())
    }

    /// Pins `workflow_id` to an explicit lowercase hex BLAKE3 digest (allowing up to `CommitWithUndo`).
    pub fn trust_hash(&mut self, workflow_id: impl Into<String>, source_blake3: impl Into<String>) {
        self.trust_hash_with_capability(
            workflow_id,
            source_blake3,
            CapabilityLevel::CommitWithUndo,
        );
    }

    /// Pins `workflow_id` to `source_blake3` with an explicit `max_capability` bound.
    pub fn trust_hash_with_capability(
        &mut self,
        workflow_id: impl Into<String>,
        source_blake3: impl Into<String>,
        max_capability: CapabilityLevel,
    ) {
        self.pinned.insert(
            workflow_id.into(),
            TofuPin {
                source_blake3: source_blake3.into(),
                max_capability,
            },
        );
    }

    /// Removes any local trust pin for `workflow_id`.
    pub fn revoke(&mut self, workflow_id: &str) -> bool {
        self.pinned.remove(workflow_id).is_some()
    }

    /// Returns `true` iff `bundle` passes integrity verification, matches the pinned BLAKE3 hash,
    /// and does not exceed the pinned `max_capability`.
    #[must_use]
    pub fn is_trusted(&self, bundle: &WorkflowBundle) -> bool {
        bundle.verify_integrity().is_ok()
            && self.pinned.get(&bundle.id).is_some_and(|pin| {
                pin.source_blake3 == bundle.source_blake3
                    && capability_rank(bundle.capability) <= capability_rank(pin.max_capability)
            })
    }

    /// Resolves the effective capability tier for executing `bundle`.
    ///
    /// - Always verifies `bundle.verify_integrity()`.
    /// - Never auto-escalates untrusted/synced workflows to `commit_with_undo`:
    ///   - If `require_commit_trust` is `true` and `CommitWithUndo` is requested for an
    ///     untrusted bundle, returns [`WorkflowError::UntrustedWorkflow`].
    ///   - Otherwise untrusted `CommitWithUndo` defaults down to `StageOnly`.
    pub fn resolve_effective_capability(
        &self,
        bundle: &WorkflowBundle,
        requested: Option<CapabilityLevel>,
        require_commit_trust: bool,
    ) -> Result<CapabilityLevel, WorkflowError> {
        bundle.verify_integrity()?;
        let desired = requested.unwrap_or(bundle.capability);
        let commit_trusted = self.pinned.get(&bundle.id).is_some_and(|pin| {
            pin.source_blake3 == bundle.source_blake3
                && pin.max_capability == CapabilityLevel::CommitWithUndo
                && capability_rank(bundle.capability) <= capability_rank(pin.max_capability)
        });
        if desired == CapabilityLevel::CommitWithUndo && !commit_trusted {
            if require_commit_trust {
                return Err(WorkflowError::UntrustedWorkflow {
                    workflow_id: bundle.id.clone(),
                    source_blake3: bundle.source_blake3.clone(),
                });
            }
            return Ok(CapabilityLevel::StageOnly);
        }
        Ok(desired)
    }
}

/// Persists a verified [`WorkflowBundle`] via `mud.workspace_docs_upsert` (`namespace = "workflow.saved"`).
pub fn save_workflow(
    host: &AgentHostClient,
    bundle: &WorkflowBundle,
) -> Result<WorkspaceDocRecord, WorkflowError> {
    bundle.verify_integrity()?;
    let payload = serde_json::to_value(bundle)?;
    let record = host.rpc().mud_workspace_docs_upsert(
        WORKFLOW_DOCS_NAMESPACE.to_string(),
        bundle.id.clone(),
        payload,
    )?;
    Ok(record)
}

/// Loads a [`WorkflowBundle`] via `mud.workspace_docs_get` (`namespace = "workflow.saved"`)
/// and verifies its BLAKE3 integrity and document ID binding.
pub fn load_workflow(
    host: &AgentHostClient,
    workflow_id: &str,
) -> Result<WorkflowBundle, WorkflowError> {
    let record = host
        .rpc()
        .mud_workspace_docs_get(WORKFLOW_DOCS_NAMESPACE.to_string(), workflow_id.to_string())?;
    let bundle: WorkflowBundle = serde_json::from_value(record.payload)?;
    bundle.verify_integrity()?;
    if bundle.id != workflow_id {
        return Err(WorkflowError::InvalidBundle(format!(
            "workflow doc '{workflow_id}' contains mismatched bundle id '{}'",
            bundle.id
        )));
    }
    Ok(bundle)
}

/// Execution options for [`run_workflow`].
#[derive(Debug, Clone, Default)]
pub struct WorkflowRunConfig {
    pub requested_capability: Option<CapabilityLevel>,
    pub require_commit_trust: bool,
    pub js_config: JsRunConfig,
}

/// Result of executing a [`WorkflowBundle`].
#[derive(Debug, Clone)]
pub struct WorkflowRunResult {
    pub effective_capability: CapabilityLevel,
    pub output: JsRunOutput,
}

/// Executes `bundle` under TOFU-verified capability bounds inside a hermetic [`JsRunner`].
pub fn run_workflow(
    host: &AgentHostClient,
    ask: Option<Arc<AskRuntime>>,
    trust: &TofuTrustStore,
    bundle: &WorkflowBundle,
    config: WorkflowRunConfig,
) -> Result<WorkflowRunResult, WorkflowError> {
    let effective = trust.resolve_effective_capability(
        bundle,
        config.requested_capability,
        config.require_commit_trust,
    )?;
    if capability_rank(effective) > capability_rank(host.capability())
        && config.require_commit_trust
        && effective == CapabilityLevel::CommitWithUndo
    {
        return Err(WorkflowError::HostRpc(HostRpcError::new(
            mudroom_api::generated::HostRpcErrorCode::CapabilityDenied,
            "host client capability is below requested workflow capability",
        )));
    }
    let scoped_host = host.with_capped_capability(effective);
    let actual_cap = scoped_host.capability();
    let runner = JsRunner::new(scoped_host, ask);
    let output = runner.run(&bundle.source, config.js_config)?;
    Ok(WorkflowRunResult {
        effective_capability: actual_cap,
        output,
    })
}

/// Returns the built-in `burst-cull` workflow bundle.
#[must_use]
pub fn builtin_burst_cull() -> WorkflowBundle {
    WorkflowBundle::new(
        "burst-cull",
        "Burst Cull & Tie-Breaker",
        "Groups bursts via telemetry, rejects blurry/clipped frames, resolves close ties with ask(), and stages picks/rejects.",
        BUILTIN_BURST_CULL_JS,
    )
}

/// Returns the built-in `target-look` workflow bundle.
#[must_use]
pub fn builtin_target_look() -> WorkflowBundle {
    WorkflowBundle::new(
        "target-look",
        "Target Look Match",
        "Extracts a reference look profile, solves and smooths batch deltas, refines outliers via ask(), clamps headroom, and stages edits.",
        BUILTIN_TARGET_LOOK_JS,
    )
}

/// Returns all built-in Mudroom reference workflows.
#[must_use]
pub fn builtin_workflows() -> Vec<WorkflowBundle> {
    vec![builtin_burst_cull(), builtin_target_look()]
}
