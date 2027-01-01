#![forbid(unsafe_code)]
//! Isolated embedded JS AI workflow runtime, typed `ask()` oracle over Impromptu providers,
//! and saved workflows for Mudroom.

pub mod ask;
pub mod host;
pub mod js_runner;
pub mod workflow;

pub use ask::{
    ActiveClock, AskBackend, AskBackendContext, AskBackendReply, AskConfig, AskError, AskLruCache,
    AskOutcome, AskRequest, AskRuntime, ClockPauseGuard, ConcurrencyLimiter,
    HumanEscalationRequest, HumanEscalationResponse, HumanPromptHandler, HumanUiBackend,
    ImpromptuAskBackend, ImpromptuAskConfig, ImpromptuProvider, IsolatedPrompt,
    MAX_MEDIA_IMAGE_BYTES, MAX_MEDIA_SHEET_BYTES, MediaResolver, ReplayMockBackend,
    build_isolated_prompt, canonical_json, compute_ask_cache_key, validate_json_schema,
};
pub use host::{
    AgentHostClient, CapabilityTier, HostCallRecord, HttpRpcConfig, HttpRpcTransport,
    capability_allows, capability_name, capability_rank, enforce_capability,
};
pub use impromptu_gemini::GeminiConfig;
pub use impromptu_grok::GrokConfig;
pub use js_runner::{JsRunConfig, JsRunError, JsRunOutput, JsRunner};
pub use workflow::{
    BUILTIN_BURST_CULL_JS, BUILTIN_TARGET_LOOK_JS, TofuTrustStore, WORKFLOW_BUNDLE_SCHEMA,
    WORKFLOW_DOCS_NAMESPACE, WorkflowBundle, WorkflowError, WorkflowRunConfig, WorkflowRunResult,
    blake3_hex, builtin_burst_cull, builtin_target_look, builtin_workflows, load_workflow,
    run_workflow, save_workflow,
};
