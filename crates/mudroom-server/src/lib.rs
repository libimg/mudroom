#![forbid(unsafe_code)]

//! Shared HTTP/SSE/media server, Host JSON-RPC 2.0 dispatcher, config discovery,
//! and credential redaction for Mudroom CLI and Desktop hosts.

pub mod ai_workflows;
pub mod catalog_target;
pub mod config;
pub mod host_rpc;
pub mod redact;
pub mod ui;
mod ui_api;

pub use catalog_target::{CatalogTarget, MudroomIoPublishDest, now_utc_ms};
pub use config::{ConfigSource, LoadedConfig, load_config, load_default_config};
pub use host_rpc::{
    ArcHostTransport, MudHostDispatcher, RpcEventCallback, handle_json_rpc_bytes,
    handle_json_rpc_value,
};
pub use redact::Redactor;
pub use ui::{
    ApiMethod, ApiRequest, ApiResponse, EventSink, MAX_IMPORT_UPLOAD_BYTES, MudroomRuntime,
    RuntimeConfig, WebServerConfig, WebUiServer, browsable_url, resolve_pwa_dir,
};
