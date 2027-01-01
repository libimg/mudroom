//! Host API client, capability enforcement, and HTTP JSON-RPC transport.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mudroom_api::generated::{
    CapabilityLevel, ConnectOptions, HostApiMethod, HostRpcError, HostRpcErrorCode, HostTransport,
    MudHostClient,
};
use serde_json::Value;

/// Execution capability tier for a Mudroom agent session.
pub type CapabilityTier = CapabilityLevel;

/// Returns the privilege rank of a capability tier (`read_only` < `stage_only` < `commit_with_undo`).
#[must_use]
pub const fn capability_rank(tier: CapabilityLevel) -> u8 {
    match tier {
        CapabilityLevel::ReadOnly => 0,
        CapabilityLevel::StageOnly => 1,
        CapabilityLevel::CommitWithUndo => 2,
    }
}

/// Returns `true` if `tier` permits invoking `method`.
#[must_use]
pub const fn capability_allows(tier: CapabilityLevel, method: HostApiMethod) -> bool {
    match method {
        HostApiMethod::MudConnect
        | HostApiMethod::MudQuery
        | HostApiMethod::MudGroupBursts
        | HostApiMethod::MudClusterByTimeAndLocation
        | HostApiMethod::MudResolveEditPatch
        | HostApiMethod::MudWorkspaceDocsGet
        | HostApiMethod::ImgRenderProxy
        | HostApiMethod::ImgCullTelemetry
        | HostApiMethod::ImgCullTelemetryBatch
        | HostApiMethod::ImgComposeContactSheet
        | HostApiMethod::ImgExtractLookProfile
        | HostApiMethod::ImgSolveLookBatch
        | HostApiMethod::ImgSmoothEditDeltas
        | HostApiMethod::ImgLookDistance
        | HostApiMethod::ImgClampSafeHeadroom
        | HostApiMethod::ImgRunDag
        | HostApiMethod::ImgReleaseHandle
        | HostApiMethod::ProposalsList
        | HostApiMethod::ProposalsDiff => true,
        HostApiMethod::MudWorkspaceDocsUpsert
        | HostApiMethod::ProposalsStage
        | HostApiMethod::ProposalsDiscard => capability_rank(tier) >= 1,
        HostApiMethod::ProposalsAccept | HostApiMethod::EditUndoBatch => capability_rank(tier) >= 2,
    }
}

/// Enforces `tier` against `method` (and prevents `mud.connect` capability escalation).
pub fn enforce_capability(
    tier: CapabilityLevel,
    method: HostApiMethod,
    params: &Value,
) -> Result<(), HostRpcError> {
    if !capability_allows(tier, method) {
        return Err(HostRpcError::new(
            HostRpcErrorCode::CapabilityDenied,
            format!(
                "capability tier '{}' denies '{}'",
                capability_name(tier),
                method.method_name()
            ),
        ));
    }
    if method == HostApiMethod::MudConnect
        && let Some(opts_val) = params.get("options")
        && !opts_val.is_null()
    {
        let opts: ConnectOptions = serde_json::from_value(opts_val.clone()).map_err(|err| {
            HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                format!("invalid mud.connect options: {err}"),
            )
        })?;
        if let Some(requested) = opts.capability
            && capability_rank(requested) > capability_rank(tier)
        {
            return Err(HostRpcError::new(
                HostRpcErrorCode::CapabilityDenied,
                format!(
                    "cannot escalate session capability from '{}' to '{}'",
                    capability_name(tier),
                    capability_name(requested)
                ),
            ));
        }
    }
    Ok(())
}

/// Canonical wire name for a [`CapabilityLevel`].
#[must_use]
pub const fn capability_name(tier: CapabilityLevel) -> &'static str {
    match tier {
        CapabilityLevel::ReadOnly => "read_only",
        CapabilityLevel::StageOnly => "stage_only",
        CapabilityLevel::CommitWithUndo => "commit_with_undo",
    }
}

/// Audit record of a Host API RPC call made through [`AgentHostClient`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostCallRecord {
    pub method: String,
    pub ok: bool,
    pub error_code: Option<HostRpcErrorCode>,
}

/// Configuration for [`HttpRpcTransport`].
#[derive(Clone)]
pub struct HttpRpcConfig {
    pub endpoint_url: String,
    pub timeout: Duration,
    pub auth_token: Option<String>,
}

impl std::fmt::Debug for HttpRpcConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpRpcConfig")
            .field("endpoint_url", &self.endpoint_url)
            .field("timeout", &self.timeout)
            .field(
                "auth_token",
                &self.auth_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl HttpRpcConfig {
    /// Creates a config targeting `endpoint_url` (e.g. `http://127.0.0.1:4123/api/rpc`).
    pub fn new(endpoint_url: impl Into<String>) -> Self {
        Self {
            endpoint_url: endpoint_url.into(),
            timeout: Duration::from_secs(30),
            auth_token: None,
        }
    }
}

/// Synchronous HTTP JSON-RPC 2.0 [`HostTransport`] for live Mudroom hosts (`/api/rpc`).
pub struct HttpRpcTransport {
    endpoint_url: String,
    agent: ureq::Agent,
    auth_token: Option<String>,
    next_id: AtomicU64,
}

impl std::fmt::Debug for HttpRpcTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpRpcTransport")
            .field("endpoint_url", &self.endpoint_url)
            .field(
                "auth_token",
                &self.auth_token.as_ref().map(|_| "<redacted>"),
            )
            .field("next_id", &self.next_id.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl HttpRpcTransport {
    /// Constructs a new [`HttpRpcTransport`] targeting `endpoint_url`.
    pub fn new(endpoint_url: impl Into<String>) -> Result<Self, HostRpcError> {
        Self::from_config(HttpRpcConfig::new(endpoint_url))
    }

    /// Constructs a new [`HttpRpcTransport`] from [`HttpRpcConfig`].
    pub fn from_config(config: HttpRpcConfig) -> Result<Self, HostRpcError> {
        let trimmed = config.endpoint_url.trim();
        if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                format!("HTTP RPC endpoint must use http:// or https://, got '{trimmed}'"),
            ));
        }
        let ureq_cfg = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(config.timeout))
            .build();
        Ok(Self {
            endpoint_url: trimmed.to_string(),
            agent: ureq::Agent::new_with_config(ureq_cfg),
            auth_token: config.auth_token,
            next_id: AtomicU64::new(1),
        })
    }

    /// Returns the configured endpoint URL.
    #[must_use]
    pub fn endpoint_url(&self) -> &str {
        &self.endpoint_url
    }
}

impl HostTransport for HttpRpcTransport {
    fn call(&self, method: &str, params: Value) -> Result<Value, HostRpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let body = serde_json::to_string(&payload).map_err(|err| {
            HostRpcError::new(
                HostRpcErrorCode::InternalError,
                format!("failed to serialize JSON-RPC request: {err}"),
            )
        })?;

        let mut req = self
            .agent
            .post(&self.endpoint_url)
            .header("content-type", "application/json");
        if let Some(token) = &self.auth_token {
            req = req.header("authorization", &format!("Bearer {token}"));
        }

        let mut resp = req.send(body.as_str()).map_err(|err| {
            HostRpcError::new(
                HostRpcErrorCode::InternalError,
                format!("HTTP transport error calling '{method}': {err}"),
            )
        })?;
        let status = resp.status().as_u16();
        let text = resp.body_mut().read_to_string().map_err(|err| {
            HostRpcError::new(
                HostRpcErrorCode::InternalError,
                format!("failed reading HTTP {status} body for '{method}': {err}"),
            )
        })?;
        parse_rpc_response_body(status, &text)
    }
}

fn parse_rpc_response_body(status: u16, text: &str) -> Result<Value, HostRpcError> {
    let parsed: Value = serde_json::from_str(text).map_err(|err| {
        let preview: String = text.chars().take(160).collect();
        HostRpcError::new(
            HostRpcErrorCode::InternalError,
            format!("HTTP {status} non-JSON response ({err}): {preview}"),
        )
    })?;

    if parsed.get("__mud_rpc_envelope").is_some() {
        let ok = parsed.get("ok").and_then(Value::as_bool).unwrap_or(false);
        if ok {
            return Ok(parsed.get("result").cloned().unwrap_or(Value::Null));
        }
        let err_obj = parsed.get("error").cloned().unwrap_or(Value::Null);
        return Err(decode_rpc_error_object(&err_obj));
    }

    if let Some(err_obj) = parsed.get("error").filter(|v| !v.is_null()) {
        return Err(decode_rpc_error_object(err_obj));
    }

    if !(200..300).contains(&status) {
        return Err(HostRpcError::new(
            HostRpcErrorCode::InternalError,
            format!("HTTP {status} host error without JSON-RPC error payload"),
        ));
    }

    if parsed.get("jsonrpc").and_then(Value::as_str) == Some("2.0") {
        return Ok(parsed.get("result").cloned().unwrap_or(Value::Null));
    }

    Ok(parsed)
}

fn decode_rpc_error_object(err_obj: &Value) -> HostRpcError {
    let code_str = err_obj
        .get("data")
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
        .or_else(|| err_obj.get("code").and_then(Value::as_str))
        .unwrap_or("INTERNAL_ERROR");
    let code = HostRpcErrorCode::from_code_str(code_str).unwrap_or(HostRpcErrorCode::InternalError);
    let message = err_obj
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("Host RPC error")
        .to_string();
    let details = err_obj
        .get("details")
        .or_else(|| err_obj.get("data"))
        .cloned();
    HostRpcError {
        code,
        message,
        details,
    }
}

/// Agent-side Mudroom Host API client wrapping any [`HostTransport`] with capability gating.
#[derive(Clone)]
pub struct AgentHostClient {
    transport: Arc<dyn HostTransport + Send + Sync>,
    capability: CapabilityLevel,
    call_log: Arc<Mutex<Vec<HostCallRecord>>>,
}

impl std::fmt::Debug for AgentHostClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentHostClient")
            .field("capability", &self.capability)
            .finish_non_exhaustive()
    }
}

impl AgentHostClient {
    /// Creates an [`AgentHostClient`] over an `Arc<dyn HostTransport + Send + Sync>`.
    pub fn new(
        transport: Arc<dyn HostTransport + Send + Sync>,
        capability: CapabilityLevel,
    ) -> Self {
        Self {
            transport,
            capability,
            call_log: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Creates an [`AgentHostClient`] from any owned [`HostTransport`] implementation.
    pub fn from_transport<T: HostTransport + Send + Sync + 'static>(
        transport: T,
        capability: CapabilityLevel,
    ) -> Self {
        Self::new(Arc::new(transport), capability)
    }

    /// Creates an [`AgentHostClient`] targeting a live HTTP JSON-RPC `/api/rpc` endpoint.
    pub fn http(
        endpoint_url: impl Into<String>,
        capability: CapabilityLevel,
    ) -> Result<Self, HostRpcError> {
        let transport = HttpRpcTransport::new(endpoint_url)?;
        Ok(Self::from_transport(transport, capability))
    }

    /// Creates an [`AgentHostClient`] from a preconfigured [`HttpRpcTransport`].
    #[must_use]
    pub fn from_http_transport(transport: HttpRpcTransport, capability: CapabilityLevel) -> Self {
        Self::from_transport(transport, capability)
    }

    /// Returns the active [`CapabilityLevel`] enforced by this client.
    #[must_use]
    pub const fn capability(&self) -> CapabilityLevel {
        self.capability
    }

    /// Returns a cloned handle sharing the underlying transport with a capped capability tier.
    ///
    /// Never escalates above `self.capability` (always takes `min(self.capability, requested)`).
    #[must_use]
    pub fn with_capped_capability(&self, requested: CapabilityLevel) -> Self {
        let effective = if capability_rank(requested) < capability_rank(self.capability) {
            requested
        } else {
            self.capability
        };
        Self {
            transport: Arc::clone(&self.transport),
            capability: effective,
            call_log: Arc::clone(&self.call_log),
        }
    }

    /// Returns a typed [`MudHostClient`] backed by this capability-enforcing client.
    #[must_use]
    pub fn rpc(&self) -> MudHostClient<Self> {
        MudHostClient::new(self.clone())
    }

    /// Returns a snapshot of all Host API calls made through this client.
    #[must_use]
    pub fn call_log(&self) -> Vec<HostCallRecord> {
        self.call_log
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// Dispatches a raw Host API call after validating method name and capability tier.
    pub fn call_raw(&self, method: &str, params: Value) -> Result<Value, HostRpcError> {
        let Some(spec_method) = HostApiMethod::from_method_name(method) else {
            let err = HostRpcError::new(
                HostRpcErrorCode::NotFound,
                format!("unknown host RPC method '{method}'"),
            );
            self.record_call(method, Err(&err));
            return Err(err);
        };

        if let Err(err) = enforce_capability(self.capability, spec_method, &params) {
            self.record_call(method, Err(&err));
            return Err(err);
        }

        let res = self.transport.call(method, params);
        self.record_call(method, res.as_ref().map(|_| ()));
        res
    }

    fn record_call(&self, method: &str, res: Result<(), &HostRpcError>) {
        if let Ok(mut log) = self.call_log.lock() {
            log.push(HostCallRecord {
                method: method.to_string(),
                ok: res.is_ok(),
                error_code: res.err().map(|e| e.code),
            });
        }
    }
}

impl HostTransport for AgentHostClient {
    fn call(&self, method: &str, params: Value) -> Result<Value, HostRpcError> {
        self.call_raw(method, params)
    }
}
