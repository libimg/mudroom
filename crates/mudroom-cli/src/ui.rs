use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use clap::Args;
use mudroom_core::{CloudConfig, EndpointUri, MudroomConfig, NasConfig, validate_env_name};
use mudroom_ui_core::{
    BackendEvent, CatalogConvertRequest, CatalogOpenRequest, CatalogSearchRequest,
    CatalogSyncRequest, DoctorRequest, DoctorSummary, LocalBackend, MediaEncodedOutcome,
    MediaPreviewStatus, PROGRESS_COALESCE_INTERVAL_MS, PlanBackendRequest, PreviewOutputFormat,
    PreviewTier, RouteBuilderState, TransferBackendRequest, TransportUiBackend, encode_base64,
    encode_preview_entry_as,
};
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

use crate::config::{ConfigArgs, load_cfg};
use crate::doctor::Redactor;
use crate::style::Theme;

pub(crate) const MAX_JSON_BODY_BYTES: usize = 4 * 1024 * 1024;
const MAX_AUTH_BODY_BYTES: usize = 4 * 1024;
const MAX_SSE_CLIENTS: usize = 64;
const SSE_CHANNEL_CAPACITY: usize = 256;
const SSE_REPLAY_CAPACITY: usize = 64;
const MAX_HTTP_WORKERS: usize = 16;

const UI_EXAMPLES: &str = "\
Examples:
  mud ui
  mud ui --library /path/to/library.sqlite
  mud ui --web --open
  mud ui --web --bind 0.0.0.0 --allow-remote --auth-token-env MUDROOM_UI_TOKEN";

#[derive(Args)]
#[command(after_help = UI_EXAMPLES)]
pub(crate) struct UiArgs {
    /// Serve the installable wasm32 PWA + HTTP/SSE backend API instead of opening a native window.
    #[arg(long)]
    pub web: bool,
    /// IP address to bind `--web` to (loopback by default; non-loopback requires --allow-remote).
    #[arg(long, default_value = "127.0.0.1")]
    pub bind: IpAddr,
    /// TCP port for `--web` (pass 0 to bind an ephemeral port).
    #[arg(long, default_value_t = 7878)]
    pub port: u16,
    /// Directory containing the built PWA bundle (overrides $MUDROOM_PWA_DIR).
    #[arg(long)]
    pub pwa_dir: Option<PathBuf>,
    /// Open the `--web` URL in the default browser once bound.
    #[arg(long)]
    pub open: bool,
    /// Allow binding `--web` to non-loopback addresses or accepting remote/reverse-proxy `Host` headers.
    #[arg(long)]
    pub allow_remote: bool,
    /// Optional env var holding a bearer token required on `/api/*` requests.
    #[arg(long)]
    pub auth_token_env: Option<String>,
    /// Optional SQLite Library file or directory to pre-open.
    #[arg(
        long = "library",
        visible_alias = "lib",
        alias = "catalog",
        value_name = "PATH"
    )]
    pub catalog: Option<PathBuf>,
    #[command(flatten)]
    pub cfg: ConfigArgs,
}

pub(crate) fn cmd_ui(args: UiArgs, json: bool) -> Result<()> {
    let loaded = load_cfg(&args.cfg)?;
    let default_route = RouteBuilderState::from_mudroom_config(&loaded.config);
    let initial_catalog = args.catalog.map(|p| p.display().to_string());

    if !args.web {
        return mudroom_ui::run_native_with_route_and_catalog(default_route, initial_catalog)
            .map_err(|e| anyhow!("mudroom native UI failed: {e}"));
    }

    if !args.bind.is_loopback() && !args.allow_remote {
        bail!(
            "refusing to bind `mud ui --web` to non-loopback address {} without --allow-remote \
             (default is 127.0.0.1; for LAN/Tailscale pass --allow-remote and optionally --auth-token-env)",
            args.bind
        );
    }

    let auth_token = load_auth_token(args.auth_token_env.as_deref())?;
    let explicit_web_override = args.pwa_dir.is_some()
        || std::env::var_os("MUDROOM_WEB_DIR").is_some_and(|v| !v.is_empty())
        || std::env::var_os("MUDROOM_PWA_DIR").is_some_and(|v| !v.is_empty());
    let pwa_dir = resolve_pwa_dir(args.pwa_dir.as_deref())?;
    if !json
        && !explicit_web_override
        && pwa_dir.join("mudroom_ui_bg.wasm").is_file()
        && !pwa_dir.join("src/app.js").is_file()
    {
        let t = Theme::stderr();
        let _ = writeln!(
            std::io::stderr(),
            "{}",
            t.warn_line(
                "serving legacy wasm32 PWA bundle (`share/mudroom/web` not found); run `mud upgrade` to install the latest Web UI"
            )
        );
    }

    let server = WebUiServer::start(WebServerConfig {
        bind: args.bind,
        port: args.port,
        allow_remote: args.allow_remote,
        pwa_dir: pwa_dir.clone(),
        mudroom_config: loaded.config,
        config_path: loaded.path,
        config_source: loaded.source.as_str().to_owned(),
        default_route,
        default_catalog: initial_catalog,
        auth_token,
        auth_token_env: args.auth_token_env.clone(),
    })?;

    let bound = server.addr();
    let url = browsable_url(bound);
    let _running_marker = RunningWebUiGuard::acquire(&url, &pwa_dir);
    if json {
        let _ = writeln!(
            std::io::stdout(),
            "{}",
            serde_json::to_string(&serde_json::json!({
                "url": url,
                "bind": bound.to_string(),
                "pwa_dir": pwa_dir.display().to_string(),
            }))?
        );
    } else {
        let t = Theme::stdout();
        if t.is_human() {
            let _ = writeln!(
                std::io::stdout(),
                "{} Mudroom Web UI listening on {}",
                t.ok(t.glyphs().ok),
                t.accent(&url)
            );
            if url != format!("http://{bound}/") {
                let _ = writeln!(
                    std::io::stdout(),
                    "{}",
                    t.dim(&format!("Bound socket: {bound}"))
                );
            }
            let _ = writeln!(
                std::io::stdout(),
                "{}",
                t.dim(&format!("Serving PWA bundle from {}", pwa_dir.display()))
            );
        } else {
            let _ = writeln!(std::io::stdout(), "Mudroom Web UI listening on {url}");
            if url != format!("http://{bound}/") {
                let _ = writeln!(std::io::stdout(), "Bound socket: {bound}");
            }
            let _ = writeln!(
                std::io::stdout(),
                "Serving PWA bundle from {}",
                pwa_dir.display()
            );
        }
    }
    if (!args.bind.is_loopback() || args.allow_remote) && args.auth_token_env.is_none() {
        let t = Theme::stderr();
        let _ = writeln!(
            std::io::stderr(),
            "{}",
            t.warn_line(&format!(
                "serving with remote/proxy Host access ({}) without --auth-token-env; pass --auth-token-env to protect `/api/*`",
                args.bind
            ))
        );
    }
    let _ = std::io::stdout().flush();

    if args.open {
        open_browser(&url);
    }

    server.wait();
    Ok(())
}

struct RunningWebUiGuard {
    path: PathBuf,
    pid: u32,
}

impl RunningWebUiGuard {
    fn acquire(url: &str, pwa_dir: &Path) -> Option<Self> {
        let path = crate::upgrade::ui_web_marker_path().ok()?;
        let parent = path.parent()?;
        fs::create_dir_all(parent).ok()?;
        let pid = std::process::id();
        let marker = crate::upgrade::RunningWebUiMarker {
            pid,
            version: crate::CLI_VERSION.to_owned(),
            url: url.to_owned(),
            pwa_dir: pwa_dir.to_path_buf(),
            started_at: crate::upgrade::now_utc_iso8601(),
        };
        let payload = serde_json::to_vec_pretty(&marker).ok()?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent).ok()?;
        tmp.write_all(&payload).ok()?;
        tmp.as_file().sync_all().ok()?;
        tmp.persist(&path).ok()?;
        Some(Self { path, pid })
    }
}

impl Drop for RunningWebUiGuard {
    fn drop(&mut self) {
        let Ok(raw) = fs::read_to_string(&self.path) else {
            return;
        };
        if let Ok(marker) = serde_json::from_str::<crate::upgrade::RunningWebUiMarker>(&raw)
            && marker.pid == self.pid
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn browsable_url(addr: SocketAddr) -> String {
    let host = match addr.ip() {
        IpAddr::V4(v4) if v4.is_unspecified() => "127.0.0.1".to_owned(),
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) if v6.is_unspecified() => "[::1]".to_owned(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    };
    format!("http://{host}:{}/", addr.port())
}

fn load_auth_token(env_name: Option<&str>) -> Result<Option<Arc<str>>> {
    let Some(name) = env_name else {
        return Ok(None);
    };
    validate_env_name(name)?;
    let raw =
        std::env::var(name).with_context(|| format!("--auth-token-env '{name}' is not set"))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("--auth-token-env '{name}' is empty");
    }
    Ok(Some(Arc::<str>::from(trimmed)))
}

fn open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let _ = Command::new("open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    let _ = Command::new("cmd").args(["/C", "start", "", url]).spawn();
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let _ = Command::new("xdg-open").arg(url).spawn();
}

pub(crate) fn resolve_pwa_dir(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(dir) = explicit {
        return validate_pwa_dir(dir, "--pwa-dir");
    }
    if let Some(raw) = std::env::var_os("MUDROOM_WEB_DIR").filter(|v| !v.is_empty()) {
        return validate_pwa_dir(&PathBuf::from(raw), "$MUDROOM_WEB_DIR");
    }
    if let Some(raw) = std::env::var_os("MUDROOM_PWA_DIR").filter(|v| !v.is_empty()) {
        return validate_pwa_dir(&PathBuf::from(raw), "$MUDROOM_PWA_DIR");
    }

    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        candidates.push(exe_dir.join("../share/mudroom/web"));
        candidates.push(exe_dir.join("web"));
        candidates.push(exe_dir.join("../share/mudroom/pwa"));
        candidates.push(exe_dir.join("pwa/dist"));
    }
    candidates.push(PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../web"
    )));
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("web"));
    }
    candidates.push(PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../mudroom-ui/pwa/dist"
    )));
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("crates/mudroom-ui/pwa/dist"));
    }

    for cand in &candidates {
        if cand.is_dir() && validate_pwa_dir(cand, "default Web/PWA bundle directory").is_ok() {
            return validate_pwa_dir(cand, "default Web/PWA bundle directory");
        }
    }

    let searched: Vec<String> = candidates.iter().map(|p| p.display().to_string()).collect();
    bail!(
        "Mudroom Web/PWA bundle directory not found (searched: {}). \
         Serve `web/` (`--pwa-dir web`) or build the legacy wasm32 PWA with `bash crates/mudroom-ui/pwa/build-wasm.sh`.",
        searched.join(", ")
    );
}

fn validate_pwa_dir(dir: &Path, source_label: &str) -> Result<PathBuf> {
    if !dir.is_dir() {
        bail!(
            "Web/PWA directory from {source_label} does not exist or is not a directory: {}",
            dir.display()
        );
    }
    let canonical = fs::canonicalize(dir)
        .with_context(|| format!("canonicalize Web/PWA directory {}", dir.display()))?;
    if !canonical.join("index.html").is_file() {
        bail!(
            "Web/PWA bundle in '{}' ({source_label}) is missing `index.html`.",
            canonical.display()
        );
    }
    let has_wasm = canonical.join("mudroom_ui_bg.wasm").is_file();
    let has_web_js = canonical.join("src/app.js").is_file()
        || canonical.join("app.js").is_file()
        || canonical.join("assets").is_dir();
    if !has_wasm && !has_web_js {
        bail!(
            "Web/PWA bundle in '{}' ({source_label}) is missing `src/app.js` / `app.js` or `mudroom_ui_bg.wasm`. \
             Point `--pwa-dir` to `web/` or build the wasm32 PWA bundle with `bash crates/mudroom-ui/pwa/build-wasm.sh`.",
            canonical.display()
        );
    }
    Ok(canonical)
}

pub(crate) struct WebServerConfig {
    pub bind: IpAddr,
    pub port: u16,
    pub allow_remote: bool,
    pub pwa_dir: PathBuf,
    pub mudroom_config: MudroomConfig,
    pub config_path: Option<PathBuf>,
    pub config_source: String,
    pub default_route: RouteBuilderState,
    pub default_catalog: Option<String>,
    pub auth_token: Option<Arc<str>>,
    pub auth_token_env: Option<String>,
}

pub(crate) struct WebUiServer {
    addr: SocketAddr,
    server: Arc<Server>,
    shutdown: Arc<AtomicBool>,
    http_thread: Option<JoinHandle<()>>,
    pump_thread: Option<JoinHandle<()>>,
}

struct SseSubscription {
    id: u64,
    rx: mpsc::Receiver<Vec<u8>>,
    replay_frames: Vec<Vec<u8>>,
}

pub(crate) struct SseHub {
    next_sub_id: u64,
    next_seq: u64,
    subscribers: HashMap<u64, mpsc::SyncSender<Vec<u8>>>,
    replay: VecDeque<(u64, Vec<u8>)>,
}

impl SseHub {
    fn new() -> Self {
        Self {
            next_sub_id: 1,
            next_seq: 0,
            subscribers: HashMap::new(),
            replay: VecDeque::with_capacity(SSE_REPLAY_CAPACITY),
        }
    }

    fn broadcast(&mut self, json_payload: &str, is_terminal: bool) {
        self.next_seq = self.next_seq.saturating_add(1);
        let seq = self.next_seq;
        let frame =
            format!("id: {seq}\nevent: backend_event\ndata: {json_payload}\n\n").into_bytes();
        if is_terminal {
            if self.replay.len() >= SSE_REPLAY_CAPACITY {
                self.replay.pop_front();
            }
            self.replay.push_back((seq, frame.clone()));
        }
        self.subscribers
            .retain(|_, tx| tx.try_send(frame.clone()).is_ok());
    }

    fn subscribe(&mut self, last_event_id: Option<u64>) -> Option<SseSubscription> {
        if self.subscribers.len() >= MAX_SSE_CLIENTS {
            return None;
        }
        let id = self.next_sub_id;
        self.next_sub_id = self.next_sub_id.saturating_add(1);
        let (tx, rx) = mpsc::sync_channel(SSE_CHANNEL_CAPACITY);
        let since = last_event_id.unwrap_or(0);
        let replay_frames = self
            .replay
            .iter()
            .filter(|(seq, _)| *seq > since)
            .map(|(_, frame)| frame.clone())
            .collect();
        self.subscribers.insert(id, tx);
        Some(SseSubscription {
            id,
            rx,
            replay_frames,
        })
    }

    fn unsubscribe(&mut self, sub_id: u64) {
        self.subscribers.remove(&sub_id);
    }
}

pub(crate) struct ServerState {
    pub(crate) bound_addr: SocketAddr,
    pub(crate) allow_remote: bool,
    pub(crate) pwa_root: PathBuf,
    pub(crate) backend: Mutex<LocalBackend>,
    pub(crate) mudroom_config: Mutex<MudroomConfig>,
    pub(crate) config_path: Mutex<Option<PathBuf>>,
    pub(crate) config_source: Mutex<String>,
    pub(crate) default_route: Mutex<RouteBuilderState>,
    pub(crate) default_catalog: Option<String>,
    pub(crate) active_catalog_ctx: Mutex<Option<String>>,
    pub(crate) active_library_path: Mutex<Option<PathBuf>>,
    pub(crate) catalog_write_lock: Mutex<()>,
    pub(crate) cull_sessions: Mutex<HashMap<String, crate::ui_api::CullSessionState>>,
    pub(crate) agent_runs: Mutex<HashMap<String, Arc<crate::ui_api::AgentRunHandle>>>,
    pub(crate) auth_token: Option<Arc<str>>,
    pub(crate) auth_token_env: Option<String>,
    pub(crate) job_redactors: Mutex<HashMap<u64, Redactor>>,
    pub(crate) sse: Mutex<SseHub>,
    pub(crate) rpc_dispatcher: Arc<crate::host_rpc::MudHostDispatcher>,
    pub(crate) shutdown: Arc<AtomicBool>,
}

impl WebUiServer {
    pub(crate) fn start(cfg: WebServerConfig) -> Result<Self> {
        let pwa_root = fs::canonicalize(&cfg.pwa_dir)
            .with_context(|| format!("canonicalize PWA root {}", cfg.pwa_dir.display()))?;
        let server = Server::http((cfg.bind, cfg.port))
            .map_err(|e| anyhow!("bind {}:{} failed: {e}", cfg.bind, cfg.port))?;
        let addr = server
            .server_addr()
            .to_ip()
            .ok_or_else(|| anyhow!("failed to resolve bound socket address"))?;
        let server = Arc::new(server);
        let shutdown = Arc::new(AtomicBool::new(false));
        let backend = LocalBackend::new().with_configs(
            cfg.mudroom_config.cloud.clone(),
            cfg.mudroom_config.nas.clone(),
        );

        let default_catalog_for_ctx = cfg.default_catalog.clone();
        let initial_lib_path = default_catalog_for_ctx
            .as_deref()
            .map(PathBuf::from)
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case("sqlite"))
            });
        let rpc_cfg = cfg.mudroom_config.clone();
        let rpc_lib_init = initial_lib_path.clone();
        let state = Arc::new_cyclic(|weak_state: &std::sync::Weak<ServerState>| {
            let weak_for_rpc = weak_state.clone();
            let dispatcher = Arc::new(
                crate::host_rpc::MudHostDispatcher::new(
                    rpc_lib_init,
                    rpc_cfg,
                    mudroom_api::generated::CapabilityLevel::StageOnly,
                )
                .with_event_callback(Arc::new(move |kind, payload| {
                    if let Some(st) = weak_for_rpc.upgrade() {
                        if kind == "ProposalApplied" || kind == "CatalogMutated" {
                            let lib_path_opt = st
                                .active_library_path
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .clone();
                            if let Some(lp) = lib_path_opt
                                && let Ok(lib) = mudroom_catalog::LibraryStore::open_existing(&lp)
                            {
                                let handle = {
                                    let b = st.backend.lock().unwrap_or_else(|p| p.into_inner());
                                    b.catalog_handle()
                                };
                                let _ = handle.refresh_from_library(&lp, &lib);
                            }
                        }
                        let redactor = build_catalog_redactor(&st, None, None);
                        broadcast_raw_sse_json(&st, &payload, &redactor);
                    }
                })),
            );
            ServerState {
                bound_addr: addr,
                allow_remote: cfg.allow_remote || !addr.ip().is_loopback(),
                pwa_root,
                backend: Mutex::new(backend),
                mudroom_config: Mutex::new(cfg.mudroom_config),
                config_path: Mutex::new(cfg.config_path),
                config_source: Mutex::new(cfg.config_source),
                default_route: Mutex::new(cfg.default_route),
                default_catalog: cfg.default_catalog,
                active_catalog_ctx: Mutex::new(None),
                active_library_path: Mutex::new(initial_lib_path),
                catalog_write_lock: Mutex::new(()),
                cull_sessions: Mutex::new(HashMap::new()),
                agent_runs: Mutex::new(HashMap::new()),
                auth_token: cfg.auth_token,
                auth_token_env: cfg.auth_token_env,
                job_redactors: Mutex::new(HashMap::new()),
                sse: Mutex::new(SseHub::new()),
                rpc_dispatcher: dispatcher,
                shutdown: Arc::clone(&shutdown),
            }
        });
        if let Some(default_cat) = default_catalog_for_ctx.as_deref() {
            record_active_catalog_ctx(&state, default_cat);
        }

        let pump_state = Arc::clone(&state);
        let pump_thread = thread::spawn(move || run_sse_pump(&pump_state));

        let http_server = Arc::clone(&server);
        let http_state = Arc::clone(&state);
        let http_thread = thread::spawn(move || run_http_loop(&http_server, &http_state));

        Ok(Self {
            addr,
            server,
            shutdown,
            http_thread: Some(http_thread),
            pump_thread: Some(pump_thread),
        })
    }

    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub(crate) fn wait(mut self) {
        if let Some(h) = self.http_thread.take() {
            let _ = h.join();
        }
        self.shutdown.store(true, Ordering::Release);
        if let Some(h) = self.pump_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for WebUiServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.server.unblock();
        if let Some(h) = self.http_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.pump_thread.take() {
            let _ = h.join();
        }
    }
}

fn build_redactor(
    state: &ServerState,
    cloud: Option<&CloudConfig>,
    nas: Option<&NasConfig>,
    bearer_token_env: Option<&str>,
) -> Redactor {
    let mut extra_envs: Vec<&str> = Vec::new();
    if let Some(auth_env) = state.auth_token_env.as_deref() {
        extra_envs.push(auth_env);
    }
    let cfg = state
        .mudroom_config
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let lookup = |k: &str| std::env::var(k).ok();
    let base = Redactor::from_parts(&cfg.cloud, &cfg.nas, bearer_token_env, &extra_envs, &lookup);
    match (cloud, nas) {
        (None, None) => base,
        _ => {
            let req_r = Redactor::from_parts(
                cloud.unwrap_or(&cfg.cloud),
                nas.unwrap_or(&cfg.nas),
                bearer_token_env,
                &extra_envs,
                &lookup,
            );
            base.merge(req_r)
        }
    }
}

pub(crate) fn record_active_catalog_ctx(state: &ServerState, catalog_path: &str) {
    let clean_path = catalog_path.trim();
    if clean_path.is_empty() {
        return;
    }
    let mut guard = state
        .active_catalog_ctx
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    *guard = Some(clean_path.to_owned());
    let pb = PathBuf::from(clean_path);
    if pb.is_file()
        && pb
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("sqlite") || e.eq_ignore_ascii_case("db"))
    {
        *state
            .active_library_path
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(pb.clone());
        state.rpc_dispatcher.set_default_library_path(Some(pb));
    }
}

pub(crate) fn validate_no_inline_uri_secrets(raw: &str) -> std::result::Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let inline_pw = mudroom_core::uri_has_inline_password(trimmed)
        && !url::Url::parse(trimmed).ok().is_some_and(|u| {
            u.password() == Some("[REDACTED]") || u.password() == Some("%5BREDACTED%5D")
        });
    if inline_pw || query_part_has_non_redacted_secret(trimmed) {
        return Err(
            "URI must not contain inline passwords or secret query parameters; use *_env bindings instead"
                .to_owned(),
        );
    }
    Ok(())
}

fn query_part_has_non_redacted_secret(trimmed: &str) -> bool {
    let query_part = trimmed
        .split('#')
        .next()
        .and_then(|before_frag| before_frag.split_once('?').map(|(_, q)| q));
    let keys = [
        "password",
        "pass",
        "sig",
        "signature",
        "x-amz-signature",
        "x-amz-security-token",
        "x-goog-signature",
        "access_token",
        "token",
        "sas",
        "secret",
        "client_secret",
    ];
    if let Some(q) = query_part
        && q.split(['&', ';']).any(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let k_low = k.trim().to_ascii_lowercase();
            keys.iter().any(|s| *s == k_low)
                && !v.eq_ignore_ascii_case("[REDACTED]")
                && !v.eq_ignore_ascii_case("%5BREDACTED%5D")
        })
    {
        return true;
    }
    let scrubbed = mudroom_ui_core::local_backend::scrub_uri_query_secrets(trimmed);
    if trimmed.contains("[REDACTED]") || trimmed.contains("%5BREDACTED%5D") {
        let candidate = trimmed
            .replace(":[REDACTED]@", "@")
            .replace(":%5BREDACTED%5D@", "@")
            .replace("=[REDACTED]", "=")
            .replace("=%5BREDACTED%5D", "=");
        let candidate_norm = url::Url::parse(&candidate)
            .ok()
            .filter(|u| !candidate.chars().any(char::is_whitespace) && !u.cannot_be_a_base())
            .map(|u| u.to_string())
            .unwrap_or(candidate);
        let rescrubbed = mudroom_ui_core::local_backend::scrub_uri_query_secrets(&candidate_norm);
        return rescrubbed != candidate_norm;
    }
    if let Ok(u) = url::Url::parse(trimmed)
        && !trimmed.chars().any(char::is_whitespace)
        && !u.cannot_be_a_base()
    {
        return scrubbed != u.to_string();
    }
    scrubbed != trimmed
}

pub(crate) fn decode_url_segment(raw: &str) -> String {
    percent_decode_str(raw).decode_utf8_lossy().into_owned()
}

fn parse_and_validate_multi_sources(
    raw_val: &mut serde_json::Value,
) -> std::result::Result<Vec<EndpointUri>, String> {
    let mut out = Vec::new();
    let mut has_sources_field = false;
    if let Some(val) = raw_val.get("sources")
        && !val.is_null()
    {
        has_sources_field = true;
        let raw_list: Vec<String> = serde_json::from_value(val.clone())
            .map_err(|e| format!("invalid `sources` array: {e}"))?;
        if raw_list.is_empty() {
            return Err("`sources` array must not be empty when supplied".to_owned());
        }
        for raw_src in raw_list {
            let trimmed = raw_src.trim();
            validate_no_inline_uri_secrets(trimmed)?;
            let ep = EndpointUri::parse(trimmed)
                .map_err(|e| format!("invalid source URI in `sources`: {e}"))?;
            out.push(ep);
        }
    }
    if let Some(src_val) = raw_val.get("source")
        && !src_val.is_null()
    {
        let raw_src = src_val
            .as_str()
            .ok_or_else(|| "invalid `source`: expected URI string".to_owned())?
            .trim();
        if !raw_src.is_empty() {
            validate_no_inline_uri_secrets(raw_src)?;
            let src_ep =
                EndpointUri::parse(raw_src).map_err(|e| format!("invalid `source` URI: {e}"))?;
            if has_sources_field && out.first() != Some(&src_ep) {
                return Err(
                    "`source` must match `sources[0]` when both `source` and `sources` are supplied"
                        .to_owned(),
                );
            }
        }
    }
    if !out.is_empty()
        && raw_val
            .get("source")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .is_none_or(str::is_empty)
        && let Some(first) = out.first()
        && let Some(obj) = raw_val.as_object_mut()
    {
        obj.insert(
            "source".to_owned(),
            serde_json::Value::String(first.as_str().to_owned()),
        );
    }
    Ok(out)
}

pub(crate) fn build_catalog_redactor(
    state: &ServerState,
    extra_auth_env: Option<&str>,
    catalog_path: Option<&str>,
) -> Redactor {
    build_catalog_redactor_with_lookup(state, extra_auth_env, catalog_path, &|k| {
        std::env::var(k).ok()
    })
}

fn build_catalog_redactor_with_lookup(
    state: &ServerState,
    extra_auth_env: Option<&str>,
    catalog_path: Option<&str>,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Redactor {
    let mut extra_envs: Vec<String> = Vec::new();
    if let Some(auth_env) = state.auth_token_env.as_deref() {
        extra_envs.push(auth_env.to_owned());
    }
    if let Some(env_name) = extra_auth_env.map(str::trim).filter(|s| !s.is_empty()) {
        extra_envs.push(env_name.to_owned());
    }
    let mut candidate_paths: std::collections::BTreeSet<PathBuf> =
        std::collections::BTreeSet::new();
    if let Some(active_path) = state
        .active_catalog_ctx
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
    {
        candidate_paths.insert(PathBuf::from(active_path));
    }
    if let Some(path) = catalog_path.map(str::trim).filter(|s| !s.is_empty()) {
        candidate_paths.insert(PathBuf::from(path));
    }
    if let Some(lib_path) = state
        .active_library_path
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
    {
        candidate_paths.insert(lib_path);
    }
    for path in candidate_paths {
        if path.is_file()
            && let Ok(envs) = mudroom_catalog::LibraryStore::read_repo_remote_auth_envs(&path)
        {
            extra_envs.extend(envs);
        }
    }
    let cfg = state
        .mudroom_config
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    for r in &cfg.library.repo_remotes {
        if let Some(ref ae) = r.auth_env {
            extra_envs.push(ae.clone());
        }
    }
    let extra_refs: Vec<&str> = extra_envs.iter().map(String::as_str).collect();
    Redactor::from_parts(&cfg.cloud, &cfg.nas, None, &extra_refs, lookup)
}

pub(crate) fn scrub_catalog_str(redactor: &Redactor, input: &str) -> String {
    mudroom_ui_core::local_backend::scrub_uri_query_secrets(&redactor.scrub(input))
}

fn scrub_catalog_facets(redactor: &Redactor, facets: &mut mudroom_ui_core::CatalogFacets) {
    for loc in &mut facets.locations {
        loc.name = scrub_catalog_str(redactor, &loc.name);
    }
}

fn scrub_catalog_hits(redactor: &Redactor, hits: &mut [mudroom_ui_core::CatalogAssetRow]) {
    for row in hits {
        for loc in &mut row.locations {
            loc.endpoint = scrub_catalog_str(redactor, &loc.endpoint);
            loc.raw = scrub_catalog_str(redactor, &loc.raw);
        }
    }
}

fn scrub_catalog_conversion_summary(
    redactor: &Redactor,
    summary: &mut mudroom_ui_core::CatalogConversionSummary,
) {
    for d in &mut summary.diagnostics {
        d.message = scrub_catalog_str(redactor, &d.message);
        if let Some(p) = &mut d.path {
            *p = scrub_catalog_str(redactor, p);
        }
    }
    for c in &mut summary.conflicts {
        *c = scrub_catalog_str(redactor, c);
    }
    for w in &mut summary.warnings {
        *w = scrub_catalog_str(redactor, w);
    }
}

fn event_job_id(ev: &BackendEvent) -> Option<(u64, bool)> {
    match ev {
        BackendEvent::Planned { job_id, .. }
        | BackendEvent::PlanCancelled { job_id }
        | BackendEvent::PlanFailed { job_id, .. }
        | BackendEvent::Finished { job_id, .. }
        | BackendEvent::CatalogLoaded { job_id, .. }
        | BackendEvent::CatalogSearchResults { job_id, .. }
        | BackendEvent::CatalogConverted { job_id, .. }
        | BackendEvent::CatalogSynced { job_id, .. }
        | BackendEvent::CatalogFailed { job_id, .. }
        | BackendEvent::MediaPreviewReady { job_id, .. }
        | BackendEvent::MediaPreviewFailed { job_id, .. }
        | BackendEvent::AssetDetailLoaded { job_id, .. }
        | BackendEvent::AssetDetailFailed { job_id, .. } => Some((*job_id, true)),
        BackendEvent::Progress(snap) => Some((snap.job_id, false)),
        BackendEvent::DoctorUpdated(_)
        | BackendEvent::RouteLoaded(_)
        | BackendEvent::CatalogConfigured { .. }
        | BackendEvent::LibraryUpdated { .. }
        | BackendEvent::IoStateUpdated { .. }
        | BackendEvent::CatalogMutated { .. }
        | BackendEvent::EditApplied { .. }
        | BackendEvent::PeopleUpdated { .. }
        | BackendEvent::SettingsUpdated { .. } => None,
    }
}

pub(crate) fn broadcast_sse_event(state: &ServerState, mut ev: BackendEvent, redactor: &Redactor) {
    scrub_backend_event(&mut ev, redactor);
    if let Ok(json) = serde_json::to_string(&ev) {
        let mut sse = state.sse.lock().unwrap_or_else(|p| p.into_inner());
        sse.broadcast(&json, true);
    }
}

pub(crate) fn scrub_json_value(redactor: &Redactor, value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(s) => {
            *s = scrub_catalog_str(redactor, s);
        }
        serde_json::Value::Array(items) => {
            for item in items {
                scrub_json_value(redactor, item);
            }
        }
        serde_json::Value::Object(map) => {
            for v in map.values_mut() {
                scrub_json_value(redactor, v);
            }
        }
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {}
    }
}

pub(crate) fn broadcast_raw_sse_json(
    state: &ServerState,
    payload: &serde_json::Value,
    redactor: &Redactor,
) {
    let mut scrubbed = payload.clone();
    scrub_json_value(redactor, &mut scrubbed);
    if let Ok(clean) = serde_json::to_string(&scrubbed) {
        let mut sse = state.sse.lock().unwrap_or_else(|p| p.into_inner());
        sse.broadcast(&clean, true);
    }
}

fn run_sse_pump(state: &ServerState) {
    let poll_interval = Duration::from_millis((PROGRESS_COALESCE_INTERVAL_MS / 2).max(10));
    while !state.shutdown.load(Ordering::Acquire) {
        let events = {
            let mut backend = state.backend.lock().unwrap_or_else(|p| p.into_inner());
            backend.poll_progress()
        };
        if !events.is_empty() {
            let default_redactor = build_redactor(state, None, None, None);
            for mut ev in events {
                let (job_redactor, is_terminal) =
                    if let Some((jid, is_terminal)) = event_job_id(&ev) {
                        let mut map = state
                            .job_redactors
                            .lock()
                            .unwrap_or_else(|p| p.into_inner());
                        let r = if is_terminal {
                            map.remove(&jid)
                        } else {
                            map.get(&jid).cloned()
                        };
                        (r, is_terminal)
                    } else {
                        (None, false)
                    };
                scrub_backend_event(&mut ev, job_redactor.as_ref().unwrap_or(&default_redactor));
                if let Ok(json) = serde_json::to_string(&ev) {
                    let mut sse = state.sse.lock().unwrap_or_else(|p| p.into_inner());
                    sse.broadcast(&json, is_terminal);
                }
            }
        }
        thread::sleep(poll_interval);
    }
}

struct WorkerGuard(Arc<AtomicUsize>);

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn run_http_loop(server: &Arc<Server>, state: &Arc<ServerState>) {
    let active_workers = Arc::new(AtomicUsize::new(0));
    while !state.shutdown.load(Ordering::Acquire) {
        match server.recv_timeout(Duration::from_millis(200)) {
            Ok(Some(req)) => {
                let st = Arc::clone(state);
                let prev = active_workers.fetch_add(1, Ordering::AcqRel);
                if prev < MAX_HTTP_WORKERS {
                    let guard = WorkerGuard(Arc::clone(&active_workers));
                    thread::spawn(move || {
                        let _guard = guard;
                        handle_request(req, &st);
                    });
                } else {
                    active_workers.fetch_sub(1, Ordering::AcqRel);
                    handle_request(req, &st);
                }
            }
            Ok(None) => {}
            Err(_) => break,
        }
    }
}

#[derive(Deserialize)]
struct AuthExchangeRequest {
    token: String,
}

fn handle_request(mut req: Request, state: &Arc<ServerState>) {
    let raw_url = req.url().to_owned();
    let path = raw_url.split(['?', '#']).next().unwrap_or("/");
    let method = req.method().clone();

    if path.starts_with("/api/") {
        if let Err((status, msg)) =
            check_api_security(&req, &method, state.bound_addr, state.allow_remote)
        {
            let _ = req.respond(error_json(status, msg));
            return;
        }
        match (&method, path) {
            (Method::Get, "/api/auth/status") => {
                let authenticated = is_authorized(&req, state.auth_token.as_deref());
                let _ = req.respond(json_response(
                    200,
                    &serde_json::json!({
                        "auth_required": state.auth_token.is_some(),
                        "authenticated": authenticated,
                    }),
                ));
                return;
            }
            (Method::Post, "/api/auth") => {
                let is_secure = request_is_https(&req);
                let resp = match read_json_body::<AuthExchangeRequest>(
                    &mut req,
                    MAX_AUTH_BODY_BYTES,
                ) {
                    Ok(body) => match state.auth_token.as_deref() {
                        None => json_response(200, &serde_json::json!({ "ok": true })),
                        Some(expected)
                            if constant_time_eq(
                                body.token.trim().as_bytes(),
                                expected.as_bytes(),
                            ) =>
                        {
                            let encoded = utf8_percent_encode(expected, NON_ALPHANUMERIC);
                            let secure_attr = if is_secure { "; Secure" } else { "" };
                            let cookie = format!(
                                "mudroom_auth={encoded}; HttpOnly; SameSite=Strict; Path=/api{secure_attr}"
                            );
                            match Header::from_bytes("Set-Cookie", cookie) {
                                Ok(h) => {
                                    let mut r =
                                        json_response(200, &serde_json::json!({ "ok": true }));
                                    r.add_header(h);
                                    r
                                }
                                Err(_) => error_json(500, "failed to encode auth cookie"),
                            }
                        }
                        Some(_) => error_json(401, "unauthorized"),
                    },
                    Err((400, _)) => error_json(400, "invalid JSON"),
                    Err((code, msg)) => error_json(code, msg),
                };
                let _ = req.respond(resp);
                return;
            }
            _ => {}
        }
        if !is_authorized(&req, state.auth_token.as_deref()) {
            let _ = req.respond(error_json(401, "unauthorized"));
            return;
        }
    }

    match (&method, path) {
        (Method::Get, "/healthz") => {
            let _ = req.respond(json_response(200, &serde_json::json!({ "ok": true })));
        }
        (Method::Get, "/api/config") => {
            let redactor = build_catalog_redactor(state, None, None);
            let cfg = state
                .mudroom_config
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let mut route = crate::ui_api::route_defaults_for_state(state, &cfg, &redactor);
            let stored = state
                .default_route
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            if route.source_input.is_empty() && !stored.source_input.is_empty() {
                route.source_input = stored.source_input;
            }
            if route.dest_inputs.is_empty() && !stored.dest_inputs.is_empty() {
                route.dest_inputs = stored.dest_inputs;
            }
            let _ = req.respond(json_response(200, &route));
        }
        (Method::Get, "/api/doctor") => {
            let route = state
                .default_route
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let doc_req = doctor_request_from_query(&raw_url, &route);
            let resp = match validate_doctor_request(&doc_req) {
                Ok(()) => json_response(200, &evaluate_scrubbed_doctor(state, &doc_req)),
                Err(msg) => {
                    let redactor = build_redactor(
                        state,
                        Some(&doc_req.cloud),
                        Some(&doc_req.nas),
                        doc_req.bearer_token_env.as_deref(),
                    );
                    error_json(400, redactor.scrub(&msg))
                }
            };
            let _ = req.respond(resp);
        }
        (Method::Post, "/api/doctor") => {
            let base_redactor = build_redactor(state, None, None, None);
            let resp = match read_json_body::<DoctorRequest>(&mut req, 256 * 1024) {
                Ok(doc_req) => match validate_doctor_request(&doc_req) {
                    Ok(()) => json_response(200, &evaluate_scrubbed_doctor(state, &doc_req)),
                    Err(msg) => {
                        let redactor = build_redactor(
                            state,
                            Some(&doc_req.cloud),
                            Some(&doc_req.nas),
                            doc_req.bearer_token_env.as_deref(),
                        );
                        error_json(400, redactor.scrub(&msg))
                    }
                },
                Err((code, msg)) => error_json(code, base_redactor.scrub(&msg)),
            };
            let _ = req.respond(resp);
        }
        (Method::Post, "/api/plan") => {
            let base_redactor = build_redactor(state, None, None, None);
            let resp = match read_json_body::<serde_json::Value>(&mut req, MAX_JSON_BODY_BYTES) {
                Ok(mut raw_val) => match parse_and_validate_multi_sources(&mut raw_val) {
                    Ok(sources) => match serde_json::from_value::<PlanBackendRequest>(raw_val) {
                        Ok(plan_req) => {
                            let redactor = build_redactor(
                                state,
                                Some(&plan_req.cloud),
                                Some(&plan_req.nas),
                                plan_req.bearer_token_env.as_deref(),
                            );
                            if let Err(msg) = validate_endpoint_configs(
                                &plan_req.cloud,
                                &plan_req.nas,
                                plan_req.bearer_token_env.as_deref(),
                            ) {
                                error_json(400, redactor.scrub(&msg))
                            } else {
                                let mut backend =
                                    state.backend.lock().unwrap_or_else(|p| p.into_inner());
                                let job_res = if sources.len() > 1 {
                                    backend.plan_multi(sources, plan_req)
                                } else {
                                    backend.plan(plan_req)
                                };
                                match job_res {
                                    Ok(job_id) => {
                                        state
                                            .job_redactors
                                            .lock()
                                            .unwrap_or_else(|p| p.into_inner())
                                            .insert(job_id, redactor);
                                        json_response(202, &serde_json::json!({ "job_id": job_id }))
                                    }
                                    Err(err) => error_json(400, redactor.scrub(&err)),
                                }
                            }
                        }
                        Err(e) => {
                            error_json(400, base_redactor.scrub(&format!("invalid JSON: {e}")))
                        }
                    },
                    Err(e) => error_json(400, base_redactor.scrub(&e)),
                },
                Err((code, msg)) => error_json(code, base_redactor.scrub(&msg)),
            };
            let _ = req.respond(resp);
        }
        (Method::Post, "/api/transfers") => {
            let base_redactor = build_redactor(state, None, None, None);
            let resp = match read_json_body::<serde_json::Value>(&mut req, MAX_JSON_BODY_BYTES) {
                Ok(mut raw_val) => match parse_and_validate_multi_sources(&mut raw_val) {
                    Ok(sources) => {
                        match serde_json::from_value::<TransferBackendRequest>(raw_val) {
                            Ok(tx_req) => {
                                let redactor = build_redactor(
                                    state,
                                    Some(&tx_req.cloud),
                                    Some(&tx_req.nas),
                                    tx_req.bearer_token_env.as_deref(),
                                );
                                if let Err(msg) = validate_endpoint_configs(
                                    &tx_req.cloud,
                                    &tx_req.nas,
                                    tx_req.bearer_token_env.as_deref(),
                                ) {
                                    error_json(400, redactor.scrub(&msg))
                                } else {
                                    let mut backend =
                                        state.backend.lock().unwrap_or_else(|p| p.into_inner());
                                    let job_res = if sources.len() > 1 {
                                        backend.start_transfer_multi(sources, tx_req)
                                    } else {
                                        backend.start_transfer(tx_req)
                                    };
                                    match job_res {
                                        Ok(job_id) => {
                                            state
                                                .job_redactors
                                                .lock()
                                                .unwrap_or_else(|p| p.into_inner())
                                                .insert(job_id, redactor);
                                            json_response(
                                                202,
                                                &serde_json::json!({ "job_id": job_id }),
                                            )
                                        }
                                        Err(err) => error_json(400, redactor.scrub(&err)),
                                    }
                                }
                            }
                            Err(e) => {
                                error_json(400, base_redactor.scrub(&format!("invalid JSON: {e}")))
                            }
                        }
                    }
                    Err(e) => error_json(400, base_redactor.scrub(&e)),
                },
                Err((code, msg)) => error_json(code, base_redactor.scrub(&msg)),
            };
            let _ = req.respond(resp);
        }
        (Method::Post, p)
            if p.strip_prefix("/api/transfers/")
                .and_then(|s| s.strip_suffix("/cancel"))
                .is_some() =>
        {
            let id_str = p
                .strip_prefix("/api/transfers/")
                .and_then(|s| s.strip_suffix("/cancel"))
                .unwrap_or("");
            let resp = match id_str.parse::<u64>() {
                Ok(job_id) => {
                    let mut backend = state.backend.lock().unwrap_or_else(|p| p.into_inner());
                    backend.cancel(job_id);
                    json_response(200, &serde_json::json!({ "ok": true, "job_id": job_id }))
                }
                Err(_) => error_json(400, format!("invalid job id '{id_str}'")),
            };
            let _ = req.respond(resp);
        }
        (Method::Get, "/api/catalog/config") => {
            let redactor = build_catalog_redactor(state, None, state.default_catalog.as_deref());
            let clean_catalog = state
                .default_catalog
                .as_deref()
                .map(|p| scrub_catalog_str(&redactor, p));
            let _ = req.respond(json_response(
                200,
                &serde_json::json!({
                    "catalog_path": clean_catalog,
                }),
            ));
        }
        (Method::Post, "/api/catalog/open") => {
            let base_redactor = build_catalog_redactor(state, None, None);
            let resp = match read_json_body::<CatalogOpenRequest>(&mut req, MAX_JSON_BODY_BYTES) {
                Ok(open_req) => {
                    let redactor =
                        build_catalog_redactor(state, None, Some(&open_req.catalog_path));
                    let handle = {
                        let backend = state.backend.lock().unwrap_or_else(|p| p.into_inner());
                        backend.catalog_handle()
                    };
                    match handle.open(&open_req) {
                        Ok(mut out) => {
                            record_active_catalog_ctx(state, &open_req.catalog_path);
                            if let Some(st) = &mut out.checkout_status
                                && let Some(hub) = &mut st.hub_uri
                            {
                                *hub = scrub_catalog_str(&redactor, hub);
                            }
                            scrub_catalog_hits(&redactor, &mut out.hits);
                            scrub_catalog_facets(&redactor, &mut out.facets);
                            json_response(200, &out)
                        }
                        Err(err) => error_json(400, scrub_catalog_str(&redactor, &err)),
                    }
                }
                Err((code, msg)) => error_json(code, scrub_catalog_str(&base_redactor, &msg)),
            };
            let _ = req.respond(resp);
        }
        (Method::Post, "/api/catalog/search") => {
            let base_redactor = build_catalog_redactor(state, None, None);
            let resp = match read_json_body::<CatalogSearchRequest>(&mut req, MAX_JSON_BODY_BYTES) {
                Ok(search_req) => {
                    let redactor =
                        build_catalog_redactor(state, None, Some(&search_req.catalog_path));
                    let handle = {
                        let backend = state.backend.lock().unwrap_or_else(|p| p.into_inner());
                        backend.catalog_handle()
                    };
                    match handle.search(&search_req) {
                        Ok(mut out) => {
                            record_active_catalog_ctx(state, &search_req.catalog_path);
                            out.query = scrub_catalog_str(&redactor, &out.query);
                            scrub_catalog_hits(&redactor, &mut out.hits);
                            if let Some(facets) = &mut out.facets {
                                scrub_catalog_facets(&redactor, facets);
                            }
                            json_response(200, &out)
                        }
                        Err(err) => error_json(400, scrub_catalog_str(&redactor, &err)),
                    }
                }
                Err((code, msg)) => error_json(code, scrub_catalog_str(&base_redactor, &msg)),
            };
            let _ = req.respond(resp);
        }
        (Method::Post, "/api/catalog/facets") => {
            let base_redactor = build_catalog_redactor(state, None, None);
            let resp = match read_json_body::<CatalogOpenRequest>(&mut req, MAX_JSON_BODY_BYTES) {
                Ok(open_req) => {
                    let redactor =
                        build_catalog_redactor(state, None, Some(&open_req.catalog_path));
                    let handle = {
                        let backend = state.backend.lock().unwrap_or_else(|p| p.into_inner());
                        backend.catalog_handle()
                    };
                    match handle.facets(&open_req) {
                        Ok(mut facets) => {
                            record_active_catalog_ctx(state, &open_req.catalog_path);
                            scrub_catalog_facets(&redactor, &mut facets);
                            json_response(200, &facets)
                        }
                        Err(err) => error_json(400, scrub_catalog_str(&redactor, &err)),
                    }
                }
                Err((code, msg)) => error_json(code, scrub_catalog_str(&base_redactor, &msg)),
            };
            let _ = req.respond(resp);
        }
        (Method::Post, "/api/catalog/convert") => {
            let redactor = build_catalog_redactor(state, None, None);
            let resp = match read_json_body::<CatalogConvertRequest>(&mut req, MAX_JSON_BODY_BYTES)
            {
                Ok(conv_req) => {
                    let handle = {
                        let backend = state.backend.lock().unwrap_or_else(|p| p.into_inner());
                        backend.catalog_handle()
                    };
                    match handle.convert(&conv_req) {
                        Ok(mut summary) => {
                            scrub_catalog_conversion_summary(&redactor, &mut summary);
                            json_response(200, &summary)
                        }
                        Err(err) => error_json(400, scrub_catalog_str(&redactor, &err)),
                    }
                }
                Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
            };
            let _ = req.respond(resp);
        }
        (Method::Post, "/api/catalog/sync") => {
            let base_redactor = build_catalog_redactor(state, None, None);
            let resp = match read_json_body::<CatalogSyncRequest>(&mut req, MAX_JSON_BODY_BYTES) {
                Ok(sync_req) => {
                    let redactor =
                        build_catalog_redactor(state, None, Some(&sync_req.catalog_path));
                    let handle = {
                        let backend = state.backend.lock().unwrap_or_else(|p| p.into_inner());
                        backend.catalog_handle()
                    };
                    match handle.sync(&sync_req) {
                        Ok(mut out) => {
                            record_active_catalog_ctx(state, &sync_req.catalog_path);
                            out.sync.hub_uri = scrub_catalog_str(&redactor, &out.sync.hub_uri);
                            if let Some(st) = &mut out.checkout_status
                                && let Some(hub) = &mut st.hub_uri
                            {
                                *hub = scrub_catalog_str(&redactor, hub);
                            }
                            scrub_catalog_hits(&redactor, &mut out.hits);
                            scrub_catalog_facets(&redactor, &mut out.facets);
                            json_response(200, &out)
                        }
                        Err(err) => error_json(400, scrub_catalog_str(&redactor, &err)),
                    }
                }
                Err((code, msg)) => error_json(code, scrub_catalog_str(&base_redactor, &msg)),
            };
            let _ = req.respond(resp);
        }
        (Method::Get, "/api/events") => {
            handle_sse_stream(req, state);
        }
        (Method::Get, p) if p.starts_with("/api/media/") => {
            handle_media_request(req, state, p, &raw_url);
        }
        (_, p) if p.starts_with("/api/") => {
            if let Some(unmatched) =
                crate::ui_api::dispatch_extended_api(req, state, &method, p, &raw_url)
            {
                let _ = unmatched.respond(error_json(404, "unknown API endpoint"));
            }
        }
        (Method::Get, _) | (Method::Head, _) => {
            let _ = req.respond(serve_static_asset(&state.pwa_root, path));
        }
        _ => {
            let _ = req.respond(error_json(405, "method not allowed"));
        }
    }
}

fn validate_endpoint_configs(
    cloud: &CloudConfig,
    nas: &NasConfig,
    bearer_token_env: Option<&str>,
) -> std::result::Result<(), String> {
    cloud.validate().map_err(|e| e.to_string())?;
    nas.validate().map_err(|e| e.to_string())?;
    if let Some(env_name) = bearer_token_env {
        validate_env_name(env_name).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn validate_doctor_request(req: &DoctorRequest) -> std::result::Result<(), String> {
    validate_endpoint_configs(&req.cloud, &req.nas, req.bearer_token_env.as_deref())
}

fn header_value<'a>(req: &'a Request, name: &'static str) -> Option<&'a str> {
    req.headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.as_str().trim())
}

fn request_is_https(req: &Request) -> bool {
    if let Some(proto) = header_value(req, "X-Forwarded-Proto") {
        let first = proto.split(',').next().map(str::trim).unwrap_or("");
        return first.eq_ignore_ascii_case("https");
    }
    if let Some(origin) = header_value(req, "Origin")
        && let Some((scheme, _)) = origin.split_once("://")
    {
        return scheme.eq_ignore_ascii_case("https");
    }
    false
}

fn parse_authority_host_port(authority: &str, default_port: u16) -> Option<(&str, u16)> {
    let trimmed = authority.trim();
    if trimmed.is_empty()
        || trimmed.bytes().any(|b| {
            b.is_ascii_control() || b.is_ascii_whitespace() || matches!(b, b'/' | b'\\' | b'@')
        })
    {
        return None;
    }
    if trimmed.starts_with('[') {
        let close = trimmed.find(']')?;
        let host = &trimmed[..=close];
        let rest = &trimmed[close + 1..];
        if rest.is_empty() {
            Some((host, default_port))
        } else if let Some(port_str) = rest.strip_prefix(':') {
            let port = port_str.parse::<u16>().ok()?;
            Some((host, port))
        } else {
            None
        }
    } else if let Some((host, port_str)) = trimmed.rsplit_once(':') {
        if host.is_empty() || host.contains(':') {
            return None;
        }
        let port = port_str.parse::<u16>().ok()?;
        Some((host, port))
    } else {
        Some((trimmed, default_port))
    }
}

fn is_valid_host_for_bind(
    host_hdr: &str,
    bound_addr: SocketAddr,
    allow_remote: bool,
    is_https: bool,
) -> bool {
    let default_port = if is_https { 443 } else { 80 };
    let Some((host, port)) = parse_authority_host_port(host_hdr, default_port) else {
        return false;
    };
    if port == 0 {
        return false;
    }
    if !allow_remote && port != bound_addr.port() {
        return false;
    }
    let ip = bound_addr.ip();
    if ip.is_loopback() && !allow_remote {
        host.eq_ignore_ascii_case("127.0.0.1")
            || host.eq_ignore_ascii_case("localhost")
            || host.eq_ignore_ascii_case("[::1]")
    } else if allow_remote || ip.is_unspecified() {
        true
    } else {
        let bound_host = match ip {
            IpAddr::V4(v4) => v4.to_string(),
            IpAddr::V6(v6) => format!("[{v6}]"),
        };
        host.eq_ignore_ascii_case(&bound_host)
            || host.eq_ignore_ascii_case("127.0.0.1")
            || host.eq_ignore_ascii_case("localhost")
            || host.eq_ignore_ascii_case("[::1]")
    }
}

fn authorities_match(
    origin_authority: &str,
    origin_https: bool,
    host_hdr: &str,
    request_https: bool,
) -> bool {
    if origin_https != request_https {
        return false;
    }
    let default_port = if request_https { 443 } else { 80 };
    let Some((oh, op)) = parse_authority_host_port(origin_authority, default_port) else {
        return false;
    };
    let Some((hh, hp)) = parse_authority_host_port(host_hdr, default_port) else {
        return false;
    };
    oh.eq_ignore_ascii_case(hh) && op == hp
}

fn check_api_security(
    req: &Request,
    method: &Method,
    bound_addr: SocketAddr,
    allow_remote: bool,
) -> std::result::Result<(), (u16, String)> {
    let is_https = request_is_https(req);
    let host_hdr =
        header_value(req, "Host").ok_or_else(|| (403, "missing Host header".to_owned()))?;
    if !is_valid_host_for_bind(host_hdr, bound_addr, allow_remote, is_https) {
        return Err((403, "rejected Host header".to_owned()));
    }

    if let Some(sfs) = header_value(req, "Sec-Fetch-Site")
        && !sfs.eq_ignore_ascii_case("same-origin")
        && !sfs.eq_ignore_ascii_case("none")
    {
        return Err((
            403,
            "cross-origin request blocked by Sec-Fetch-Site".to_owned(),
        ));
    }

    if let Some(origin) = header_value(req, "Origin") {
        let (scheme, rest) = match origin.split_once("://") {
            Some((scheme, host))
                if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") =>
            {
                (scheme, host)
            }
            _ => return Err((403, "rejected Origin header".to_owned())),
        };
        let origin_https = scheme.eq_ignore_ascii_case("https");
        if !authorities_match(rest, origin_https, host_hdr, is_https)
            || !is_valid_host_for_bind(rest, bound_addr, allow_remote, origin_https)
        {
            return Err((403, "cross-origin request blocked by Origin".to_owned()));
        }
    }

    if matches!(
        method,
        Method::Post | Method::Put | Method::Patch | Method::Delete
    ) {
        let ct = header_value(req, "Content-Type")
            .and_then(|v| v.split(';').next())
            .map(str::trim)
            .unwrap_or("");
        if !ct.eq_ignore_ascii_case("application/json") {
            return Err((415, "Content-Type must be application/json".to_owned()));
        }
    }

    Ok(())
}

struct SseUnsubscribeGuard {
    sse: Arc<ServerState>,
    sub_id: u64,
}

impl Drop for SseUnsubscribeGuard {
    fn drop(&mut self) {
        let mut hub = self.sse.sse.lock().unwrap_or_else(|p| p.into_inner());
        hub.unsubscribe(self.sub_id);
    }
}

fn handle_sse_stream(req: Request, state: &Arc<ServerState>) {
    let last_event_id = header_value(&req, "Last-Event-ID").and_then(|v| v.parse::<u64>().ok());
    let Some(SseSubscription {
        id: sub_id,
        rx,
        replay_frames,
    }) = state
        .sse
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .subscribe(last_event_id)
    else {
        let _ = req.respond(error_json(503, "too many SSE subscribers"));
        return;
    };

    let state_clone = Arc::clone(state);
    thread::spawn(move || {
        let _guard = SseUnsubscribeGuard {
            sse: Arc::clone(&state_clone),
            sub_id,
        };
        let mut writer = req.into_writer();
        let headers = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\nX-Accel-Buffering: no\r\n\r\n: connected\n\n";
        if writer.write_all(headers).is_err() {
            return;
        }
        for frame in replay_frames {
            if writer.write_all(&frame).is_err() {
                return;
            }
        }
        if writer.flush().is_err() {
            return;
        }

        let keepalive_period = Duration::from_secs(10);
        let mut next_keepalive = Instant::now() + keepalive_period;
        while !state_clone.shutdown.load(Ordering::Acquire) {
            let wait_for = next_keepalive.saturating_duration_since(Instant::now());
            match rx.recv_timeout(wait_for) {
                Ok(frame) => {
                    if writer.write_all(&frame).is_err() || writer.flush().is_err() {
                        break;
                    }
                    next_keepalive = Instant::now() + keepalive_period;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if writer.write_all(b": keepalive\n\n").is_err() || writer.flush().is_err() {
                        break;
                    }
                    next_keepalive = Instant::now() + keepalive_period;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    });
}

fn is_authorized(req: &Request, expected: Option<&str>) -> bool {
    let Some(expected_tok) = expected else {
        return true;
    };
    if let Some(auth_hdr) = header_value(req, "Authorization")
        && let Some(bearer) = auth_hdr.strip_prefix("Bearer ")
        && constant_time_eq(bearer.trim().as_bytes(), expected_tok.as_bytes())
    {
        return true;
    }
    if let Some(cookie_hdr) = header_value(req, "Cookie") {
        for pair in cookie_hdr.split(';') {
            let trimmed = pair.trim();
            if let Some(raw_val) = trimmed.strip_prefix("mudroom_auth=")
                && let Ok(decoded) = percent_decode_str(raw_val.trim()).decode_utf8()
                && constant_time_eq(decoded.as_bytes(), expected_tok.as_bytes())
            {
                return true;
            }
        }
    }
    false
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn evaluate_scrubbed_doctor(state: &ServerState, req: &DoctorRequest) -> DoctorSummary {
    let mut summary = {
        let backend = state.backend.lock().unwrap_or_else(|p| p.into_inner());
        backend.doctor_summary(req)
    };
    let redactor = build_redactor(
        state,
        Some(&req.cloud),
        Some(&req.nas),
        req.bearer_token_env.as_deref(),
    );
    for ep in &mut summary.endpoints {
        ep.uri = redactor.scrub(&ep.uri);
        ep.detail = redactor.scrub(&ep.detail);
    }
    summary
}

fn scrub_backend_event(ev: &mut BackendEvent, redactor: &Redactor) {
    match ev {
        BackendEvent::PlanFailed { error, .. } => {
            *error = redactor.scrub(error);
        }
        BackendEvent::Progress(snap) | BackendEvent::Finished { snapshot: snap, .. } => {
            snap.status_message = redactor.scrub(&snap.status_message);
            for lane in &mut snap.lanes {
                lane.dest_uri = redactor.scrub(&lane.dest_uri);
                if let Some(err) = &mut lane.last_error {
                    *err = redactor.scrub(err);
                }
            }
            for err in &mut snap.recent_errors {
                err.dest_uri = redactor.scrub(&err.dest_uri);
                err.message = redactor.scrub(&err.message);
            }
        }
        BackendEvent::Planned { .. }
        | BackendEvent::PlanCancelled { .. }
        | BackendEvent::DoctorUpdated(_)
        | BackendEvent::RouteLoaded(_)
        | BackendEvent::CatalogConfigured { .. }
        | BackendEvent::CatalogMutated { .. }
        | BackendEvent::EditApplied { .. }
        | BackendEvent::PeopleUpdated { .. } => {}
        BackendEvent::LibraryUpdated { library_path } => {
            *library_path = scrub_catalog_str(redactor, library_path);
        }
        BackendEvent::IoStateUpdated { scope } => {
            *scope = scrub_catalog_str(redactor, scope);
        }
        BackendEvent::SettingsUpdated { config_path, .. } => {
            if let Some(p) = config_path {
                *p = scrub_catalog_str(redactor, p);
            }
        }
        BackendEvent::CatalogLoaded {
            hits,
            facets,
            checkout_status,
            ..
        } => {
            scrub_catalog_hits(redactor, hits);
            scrub_catalog_facets(redactor, facets);
            if let Some(st) = checkout_status
                && let Some(hub) = &mut st.hub_uri
            {
                *hub = scrub_catalog_str(redactor, hub);
            }
        }
        BackendEvent::CatalogSearchResults {
            query,
            hits,
            facets,
            ..
        } => {
            *query = scrub_catalog_str(redactor, query);
            scrub_catalog_hits(redactor, hits);
            if let Some(f) = facets {
                scrub_catalog_facets(redactor, f);
            }
        }
        BackendEvent::CatalogConverted { report, .. } => {
            scrub_catalog_conversion_summary(redactor, report);
        }
        BackendEvent::CatalogSynced {
            sync,
            checkout_status,
            hits,
            facets,
            ..
        } => {
            sync.hub_uri = scrub_catalog_str(redactor, &sync.hub_uri);
            scrub_catalog_hits(redactor, hits);
            scrub_catalog_facets(redactor, facets);
            if let Some(st) = checkout_status
                && let Some(hub) = &mut st.hub_uri
            {
                *hub = scrub_catalog_str(redactor, hub);
            }
        }
        BackendEvent::CatalogFailed { error, .. } => {
            *error = scrub_catalog_str(redactor, error);
        }
        BackendEvent::MediaPreviewReady { status, .. } => {
            if let MediaPreviewStatus::OfflinePlaceholder {
                offline_locations,
                message,
                ..
            } = status
            {
                for loc in offline_locations {
                    *loc = scrub_catalog_str(redactor, loc);
                }
                *message = scrub_catalog_str(redactor, message);
            }
        }
        BackendEvent::MediaPreviewFailed { error, .. }
        | BackendEvent::AssetDetailFailed { error, .. } => {
            *error = scrub_catalog_str(redactor, error);
        }
        BackendEvent::AssetDetailLoaded { detail, .. } => {
            for loc in &mut detail.asset.locations {
                loc.endpoint = scrub_catalog_str(redactor, &loc.endpoint);
                loc.raw = scrub_catalog_str(redactor, &loc.raw);
            }
            for loc in &mut detail.offline_locations {
                *loc = scrub_catalog_str(redactor, loc);
            }
        }
    }
}

fn doctor_request_from_query(raw_url: &str, defaults: &RouteBuilderState) -> DoctorRequest {
    let Some((_, query)) = raw_url.split_once('?') else {
        return defaults.to_doctor_request();
    };
    let mut source: Option<String> = None;
    let mut destinations: Vec<String> = Vec::new();
    let mut bearer_token_env: Option<String> = None;
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let k_plus = k.replace('+', " ");
        let v_plus = v.replace('+', " ");
        let k_dec = percent_decode_str(&k_plus).decode_utf8_lossy();
        let v_dec = percent_decode_str(&v_plus).decode_utf8_lossy();
        match k_dec.as_ref() {
            "source" if !v_dec.trim().is_empty() => source = Some(v_dec.into_owned()),
            "dest" if !v_dec.trim().is_empty() => destinations.push(v_dec.into_owned()),
            "bearer_token_env" if !v_dec.trim().is_empty() => {
                bearer_token_env = Some(v_dec.trim().to_owned());
            }
            _ => {}
        }
    }
    DoctorRequest {
        source: source.unwrap_or_else(|| defaults.source_input.clone()),
        destinations: if destinations.is_empty() {
            defaults.dest_inputs.clone()
        } else {
            destinations
        },
        cloud: defaults.cloud.clone(),
        nas: defaults.nas.clone(),
        bearer_token_env: bearer_token_env.or_else(|| defaults.bearer_token_env.clone()),
    }
}

pub(crate) fn parse_query_params(raw_url: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let without_frag = raw_url.split('#').next().unwrap_or(raw_url);
    let Some((_, query)) = without_frag.split_once('?') else {
        return map;
    };
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let k_plus = k.replace('+', " ");
        let v_plus = v.replace('+', " ");
        let k_dec = percent_decode_str(&k_plus).decode_utf8_lossy().into_owned();
        let v_dec = percent_decode_str(&v_plus).decode_utf8_lossy().into_owned();
        map.insert(k_dec, v_dec);
    }
    map
}

fn strip_weak_etag(s: &str) -> &str {
    let t = s.trim();
    t.strip_prefix("W/").unwrap_or(t).trim()
}

fn etag_matches(if_none_match: &str, etag: &str) -> bool {
    let target = strip_weak_etag(etag);
    if_none_match.split(',').any(|cand| {
        let c = cand.trim();
        c == "*" || c == etag || strip_weak_etag(c) == target
    })
}

fn cacheable_json_response(
    status: u16,
    payload: &impl Serialize,
    etag: &str,
) -> Response<std::io::Cursor<Vec<u8>>> {
    let body = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = Response::from_data(body).with_status_code(StatusCode(status));
    if let Ok(h) = Header::from_bytes("Content-Type", "application/json; charset=utf-8") {
        resp.add_header(h);
    }
    if let Ok(h) = Header::from_bytes("ETag", etag) {
        resp.add_header(h);
    }
    if let Ok(h) = Header::from_bytes("Cache-Control", "private, max-age=300") {
        resp.add_header(h);
    }
    if let Ok(h) = Header::from_bytes("X-Content-Type-Options", "nosniff") {
        resp.add_header(h);
    }
    resp
}

fn handle_media_request(req: Request, state: &Arc<ServerState>, path: &str, raw_url: &str) {
    let redactor = build_catalog_redactor(state, None, None);
    let rest = path.strip_prefix("/api/media/").unwrap_or("");
    let Some((kind, raw_id)) = rest.split_once('/') else {
        let _ = req.respond(error_json(404, "unknown media endpoint"));
        return;
    };
    let asset_id = raw_id.trim();
    if asset_id.is_empty()
        || asset_id.contains('/')
        || asset_id.contains('\\')
        || asset_id.contains("..")
        || asset_id.bytes().any(|b| b.is_ascii_control())
    {
        let _ = req.respond(error_json(400, "invalid media asset_id"));
        return;
    }

    let if_none_match = header_value(&req, "If-None-Match").map(ToOwned::to_owned);
    let handle = {
        let backend = state.backend.lock().unwrap_or_else(|p| p.into_inner());
        backend.catalog_handle()
    };

    if kind == "detail" {
        let resp = match handle.asset_detail(asset_id) {
            Ok(mut detail) => {
                for loc in &mut detail.asset.locations {
                    loc.endpoint = scrub_catalog_str(&redactor, &loc.endpoint);
                    loc.raw = scrub_catalog_str(&redactor, &loc.raw);
                }
                for loc in &mut detail.offline_locations {
                    *loc = scrub_catalog_str(&redactor, loc);
                }
                let body = serde_json::to_vec(&detail).unwrap_or_else(|_| b"{}".to_vec());
                let digest = mudroom_io::hash_bytes(&body);
                let detail_etag = format!("W/\"detail-{}-{}\"", asset_id, digest.short_hex_8());
                if let Some(inm) = if_none_match.as_deref()
                    && etag_matches(inm, &detail_etag)
                {
                    let mut r =
                        Response::from_data(Vec::<u8>::new()).with_status_code(StatusCode(304));
                    if let Ok(h) = Header::from_bytes("ETag", detail_etag.as_str()) {
                        r.add_header(h);
                    }
                    if let Ok(h) = Header::from_bytes("Cache-Control", "private, max-age=60") {
                        r.add_header(h);
                    }
                    if let Ok(h) = Header::from_bytes("X-Content-Type-Options", "nosniff") {
                        r.add_header(h);
                    }
                    r
                } else {
                    let mut r = Response::from_data(body).with_status_code(StatusCode(200));
                    if let Ok(h) =
                        Header::from_bytes("Content-Type", "application/json; charset=utf-8")
                    {
                        r.add_header(h);
                    }
                    if let Ok(h) = Header::from_bytes("ETag", detail_etag.as_str()) {
                        r.add_header(h);
                    }
                    if let Ok(h) = Header::from_bytes("Cache-Control", "private, max-age=60") {
                        r.add_header(h);
                    }
                    if let Ok(h) = Header::from_bytes("X-Content-Type-Options", "nosniff") {
                        r.add_header(h);
                    }
                    r
                }
            }
            Err(err) => {
                let status = if err.contains("not found") || err.contains("no catalog") {
                    404
                } else {
                    400
                };
                error_json(status, scrub_catalog_str(&redactor, &err))
            }
        };
        let _ = req.respond(resp);
        return;
    }

    let params = parse_query_params(raw_url);
    let default_tier = match kind {
        "thumb" => PreviewTier::EmbeddedThumb,
        "preview" => PreviewTier::ScreenPreview1280,
        "full" => PreviewTier::HighRes2560,
        _ => {
            let _ = req.respond(error_json(404, "unknown media tier endpoint"));
            return;
        }
    };
    let tier = match params.get("tier") {
        Some(raw) => match PreviewTier::from_query_param(raw) {
            Some(t) => t,
            None => {
                let _ = req.respond(error_json(400, format!("invalid media tier '{raw}'")));
                return;
            }
        },
        None => default_tier,
    };
    let frame_epoch = params
        .get("frame_epoch")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let stream_id = params.get("stream_id").map(String::as_str);
    let (want_json, target_fmt) = match params.get("format").map(|s| s.trim()) {
        None | Some("") => (false, None),
        Some(raw) if raw.eq_ignore_ascii_case("json") => (true, None),
        Some(raw) => match PreviewOutputFormat::from_query_param(raw) {
            Some(fmt) => (false, Some(fmt)),
            None => {
                let _ = req.respond(error_json(400, format!("invalid media format '{raw}'")));
                return;
            }
        },
    };

    match handle.render_encoded_preview_for_stream(asset_id, tier, frame_epoch, stream_id) {
        Ok(MediaEncodedOutcome::Superseded) => {
            let mut resp = Response::from_data(Vec::<u8>::new()).with_status_code(StatusCode(204));
            if let Ok(h) = Header::from_bytes("X-Mudroom-Superseded", "true") {
                resp.add_header(h);
            }
            if let Ok(h) = Header::from_bytes("Cache-Control", "no-store") {
                resp.add_header(h);
            }
            let _ = req.respond(resp);
        }
        Ok(MediaEncodedOutcome::OfflinePlaceholder {
            mut offline_locations,
            message,
        }) => {
            for loc in &mut offline_locations {
                *loc = scrub_catalog_str(&redactor, loc);
            }
            let msg = scrub_catalog_str(&redactor, &message);
            let _ = req.respond(json_response(
                404,
                &serde_json::json!({
                    "offline": true,
                    "asset_id": asset_id,
                    "tier": tier,
                    "offline_locations": offline_locations,
                    "message": msg,
                }),
            ));
        }
        Ok(MediaEncodedOutcome::Hit(entry)) => {
            // Compute format-specific ETag and handle 304 BEFORE transcoding.
            let out_etag = if want_json {
                format!("{}-json\"", entry.etag.trim_end_matches('"'))
            } else if let Some(fmt) = target_fmt {
                if entry.content_type == fmt.content_type() {
                    entry.etag.clone()
                } else {
                    format!(
                        "{}-{}\"",
                        entry.etag.trim_end_matches('"'),
                        fmt.query_param()
                    )
                }
            } else {
                entry.etag.clone()
            };

            if let Some(inm) = if_none_match.as_deref()
                && etag_matches(inm, &out_etag)
            {
                let mut resp =
                    Response::from_data(Vec::<u8>::new()).with_status_code(StatusCode(304));
                if let Ok(h) = Header::from_bytes("ETag", out_etag.as_str()) {
                    resp.add_header(h);
                }
                if let Ok(h) = Header::from_bytes("Cache-Control", "private, max-age=300") {
                    resp.add_header(h);
                }
                if let Ok(h) = Header::from_bytes("X-Content-Type-Options", "nosniff") {
                    resp.add_header(h);
                }
                let _ = req.respond(resp);
                return;
            }

            let (out_bytes, out_ct) = if let Some(fmt) = target_fmt {
                if entry.content_type == fmt.content_type() {
                    (entry.encoded_bytes, entry.content_type)
                } else {
                    match encode_preview_entry_as(&entry, fmt) {
                        Ok(pair) => pair,
                        Err(err) => {
                            let _ =
                                req.respond(error_json(500, scrub_catalog_str(&redactor, &err)));
                            return;
                        }
                    }
                }
            } else {
                (entry.encoded_bytes, entry.content_type)
            };

            if want_json {
                let mut resp = cacheable_json_response(
                    200,
                    &serde_json::json!({
                        "data_b64": encode_base64(&out_bytes),
                        "content_type": out_ct,
                        "width": entry.width,
                        "height": entry.height,
                        "color_space": entry.color_space,
                        "from_surrogate": entry.from_surrogate,
                        "source_label": entry.source_label,
                        "etag": out_etag,
                    }),
                    &out_etag,
                );
                if let Ok(h) = Header::from_bytes("X-Mudroom-Frame-Epoch", frame_epoch.to_string())
                {
                    resp.add_header(h);
                }
                if let Ok(h) = Header::from_bytes("X-Mudroom-Preview-Tier", tier.query_param()) {
                    resp.add_header(h);
                }
                let _ = req.respond(resp);
                return;
            }

            let mut resp = Response::from_data(out_bytes).with_status_code(StatusCode(200));
            if let Ok(h) = Header::from_bytes("Content-Type", out_ct) {
                resp.add_header(h);
            }
            if let Ok(h) = Header::from_bytes("ETag", out_etag.as_str()) {
                resp.add_header(h);
            }
            if let Ok(h) = Header::from_bytes("Cache-Control", "private, max-age=300") {
                resp.add_header(h);
            }
            if let Ok(h) = Header::from_bytes("X-Content-Type-Options", "nosniff") {
                resp.add_header(h);
            }
            if let Ok(h) = Header::from_bytes("X-Mudroom-Frame-Epoch", frame_epoch.to_string()) {
                resp.add_header(h);
            }
            if let Ok(h) = Header::from_bytes("X-Mudroom-Preview-Tier", tier.query_param()) {
                resp.add_header(h);
            }
            if let Ok(h) = Header::from_bytes("X-Mudroom-Color-Space", entry.color_space.as_str()) {
                resp.add_header(h);
            }
            if let Ok(h) = Header::from_bytes("X-Mudroom-Width", entry.width.to_string()) {
                resp.add_header(h);
            }
            if let Ok(h) = Header::from_bytes("X-Mudroom-Height", entry.height.to_string()) {
                resp.add_header(h);
            }
            if let Ok(h) = Header::from_bytes(
                "X-Mudroom-Surrogate",
                if entry.from_surrogate {
                    "true"
                } else {
                    "false"
                },
            ) {
                resp.add_header(h);
            }
            if let Some(src) = entry.source_label.as_deref()
                && let Ok(h) = Header::from_bytes("X-Mudroom-Source", src)
            {
                resp.add_header(h);
            }
            let _ = req.respond(resp);
        }
        Err(err) => {
            let status = if err.contains("not found") || err.contains("no catalog") {
                404
            } else {
                400
            };
            let _ = req.respond(error_json(status, scrub_catalog_str(&redactor, &err)));
        }
    }
}

pub(crate) fn read_json_body<T: serde::de::DeserializeOwned>(
    req: &mut Request,
    max_bytes: usize,
) -> std::result::Result<T, (u16, String)> {
    if let Some(len) = req.body_length()
        && len > max_bytes
    {
        return Err((413, format!("request body exceeds {max_bytes} bytes")));
    }
    let mut buf = Vec::new();
    let mut limited = req.as_reader().take((max_bytes + 1) as u64);
    limited
        .read_to_end(&mut buf)
        .map_err(|e| (400, format!("failed reading request body: {e}")))?;
    if buf.len() > max_bytes {
        return Err((413, format!("request body exceeds {max_bytes} bytes")));
    }
    serde_json::from_slice(&buf).map_err(|e| (400, format!("invalid JSON: {e}")))
}

pub(crate) fn json_response(
    status: u16,
    payload: &impl Serialize,
) -> Response<std::io::Cursor<Vec<u8>>> {
    let body = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = Response::from_data(body).with_status_code(StatusCode(status));
    if let Ok(h) = Header::from_bytes("Content-Type", "application/json; charset=utf-8") {
        resp.add_header(h);
    }
    if let Ok(h) = Header::from_bytes("Cache-Control", "no-store") {
        resp.add_header(h);
    }
    if let Ok(h) = Header::from_bytes("X-Content-Type-Options", "nosniff") {
        resp.add_header(h);
    }
    resp
}

pub(crate) fn error_json(
    status: u16,
    msg: impl Into<String>,
) -> Response<std::io::Cursor<Vec<u8>>> {
    json_response(status, &serde_json::json!({ "error": msg.into() }))
}

fn serve_static_asset(pwa_root: &Path, raw_path: &str) -> Response<Box<dyn Read + Send>> {
    let decoded = match percent_decode_str(raw_path).decode_utf8() {
        Ok(s) => s,
        Err(_) => return error_json(400, "invalid UTF-8 path").boxed(),
    };
    if decoded.contains('\0') || decoded.contains('\\') {
        return error_json(403, "forbidden path").boxed();
    }
    let rel = decoded.trim_start_matches('/');
    let rel = if rel.is_empty() { "index.html" } else { rel };

    let rel_path = Path::new(rel);
    for comp in rel_path.components() {
        if !matches!(comp, Component::Normal(_)) {
            return error_json(403, "forbidden path traversal").boxed();
        }
    }

    let candidate = pwa_root.join(rel_path);
    let canon = match fs::canonicalize(&candidate) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let has_extension = rel_path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains('.'));
            if !has_extension {
                let spa_index = pwa_root.join("index.html");
                if let Ok(idx_canon) = fs::canonicalize(&spa_index)
                    && idx_canon.starts_with(pwa_root)
                    && idx_canon.is_file()
                {
                    idx_canon
                } else {
                    return error_json(404, "not found").boxed();
                }
            } else {
                return error_json(404, "not found").boxed();
            }
        }
        Err(_) => return error_json(403, "forbidden path").boxed(),
    };
    if !canon.starts_with(pwa_root) {
        return error_json(403, "path escapes PWA root").boxed();
    }
    if !canon.is_file() {
        return error_json(404, "not found").boxed();
    }

    let file = match fs::File::open(&canon) {
        Ok(f) => f,
        Err(_) => return error_json(404, "not found").boxed(),
    };

    let mut resp = Response::from_file(file);
    let mime = content_type_for_path(&canon);
    if let Ok(h) = Header::from_bytes("Content-Type", mime) {
        resp.add_header(h);
    }
    if let Ok(h) = Header::from_bytes("X-Content-Type-Options", "nosniff") {
        resp.add_header(h);
    }
    let is_sw = canon.file_name().and_then(|n| n.to_str()) == Some("sw.js");
    let cache_control = if is_sw {
        "no-cache"
    } else {
        "no-cache, no-store, must-revalidate"
    };
    if let Ok(h) = Header::from_bytes("Cache-Control", cache_control) {
        resp.add_header(h);
    }
    if is_sw && let Ok(h) = Header::from_bytes("Service-Worker-Allowed", "/") {
        resp.add_header(h);
    }
    resp.boxed()
}

fn content_type_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("wasm") => "application/wasm",
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("webmanifest") => "application/manifest+json; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("css") => "text/css; charset=utf-8",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_types_match_pwa_requirements() {
        assert_eq!(
            content_type_for_path(Path::new("mudroom_ui_bg.wasm")),
            "application/wasm"
        );
        assert_eq!(
            content_type_for_path(Path::new("mudroom_ui.js")),
            "application/javascript; charset=utf-8"
        );
        assert_eq!(
            content_type_for_path(Path::new("manifest.webmanifest")),
            "application/manifest+json; charset=utf-8"
        );
        assert_eq!(
            content_type_for_path(Path::new("index.html")),
            "text/html; charset=utf-8"
        );
        assert_eq!(
            content_type_for_path(Path::new("icon.svg")),
            "image/svg+xml"
        );
    }

    #[test]
    fn validate_pwa_dir_accepts_web_bundle_without_wasm_and_rejects_incomplete() {
        let dir = tempfile::TempDir::new().unwrap();
        let web_dir = dir.path().join("web");
        fs::create_dir_all(web_dir.join("src")).unwrap();
        fs::write(web_dir.join("index.html"), "<html></html>").unwrap();
        fs::write(web_dir.join("src/app.js"), "export {}").unwrap();
        assert!(validate_pwa_dir(&web_dir, "test-web").is_ok());

        let bare_dir = dir.path().join("bare");
        fs::create_dir_all(&bare_dir).unwrap();
        fs::write(bare_dir.join("index.html"), "<html></html>").unwrap();
        assert!(validate_pwa_dir(&bare_dir, "test-bare").is_err());
    }

    #[test]
    fn static_asset_jail_rejects_traversal_and_symlink_escapes() {
        let dir = tempfile::TempDir::new().unwrap();
        let pwa = dir.path().join("pwa");
        let outside = dir.path().join("secret.txt");
        fs::create_dir_all(&pwa).unwrap();
        fs::write(&outside, "TOP_SECRET_VALUE").unwrap();
        fs::write(pwa.join("index.html"), "<html>ok</html>").unwrap();
        fs::write(pwa.join("mudroom_ui_bg.wasm"), b"\0asm\x01\0\0\0").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, pwa.join("leak.txt")).unwrap();

        let pwa_canon = fs::canonicalize(&pwa).unwrap();
        assert_eq!(
            serve_static_asset(&pwa_canon, "/").status_code(),
            StatusCode(200)
        );
        assert_eq!(
            serve_static_asset(&pwa_canon, "/../secret.txt").status_code(),
            StatusCode(403)
        );
        assert_eq!(
            serve_static_asset(&pwa_canon, "/%2e%2e/secret.txt").status_code(),
            StatusCode(403)
        );
        assert_eq!(
            serve_static_asset(&pwa_canon, "/sub\\..\\secret.txt").status_code(),
            StatusCode(403)
        );
        #[cfg(unix)]
        assert_eq!(
            serve_static_asset(&pwa_canon, "/leak.txt").status_code(),
            StatusCode(403)
        );
    }

    #[test]
    fn is_valid_host_for_bind_enforces_loopback_and_allows_remote_reverse_proxy() {
        let loopback: SocketAddr = "127.0.0.1:7878".parse().unwrap();

        // Loopback without --allow-remote must reject external hosts and mismatched ports.
        assert!(is_valid_host_for_bind(
            "127.0.0.1:7878",
            loopback,
            false,
            false
        ));
        assert!(is_valid_host_for_bind(
            "localhost:7878",
            loopback,
            false,
            false
        ));
        assert!(is_valid_host_for_bind("[::1]:7878", loopback, false, false));
        assert!(!is_valid_host_for_bind(
            "mud.example.com",
            loopback,
            false,
            true
        ));
        assert!(!is_valid_host_for_bind(
            "mud.example.com:443",
            loopback,
            false,
            true
        ));
        assert!(!is_valid_host_for_bind(
            "mud.example.com:7878",
            loopback,
            false,
            false
        ));
        assert!(!is_valid_host_for_bind(
            "evil.attacker:7878",
            loopback,
            false,
            false
        ));
        assert!(!is_valid_host_for_bind(
            "localhost:80",
            loopback,
            false,
            false
        ));

        // Loopback with --allow-remote accepts reverse-proxy Host headers on 443/80/custom ports.
        assert!(is_valid_host_for_bind(
            "mud.example.com",
            loopback,
            true,
            true
        ));
        assert!(is_valid_host_for_bind(
            "mud.example.com:443",
            loopback,
            true,
            true
        ));
        assert!(is_valid_host_for_bind(
            "mud.example.com:8443",
            loopback,
            true,
            true
        ));
        assert!(is_valid_host_for_bind(
            "mud.example.com",
            loopback,
            true,
            false
        ));
        assert!(is_valid_host_for_bind(
            "127.0.0.1:7878",
            loopback,
            true,
            false
        ));

        // Malformed authorities and port 0 remain rejected even with --allow-remote.
        assert!(!is_valid_host_for_bind("", loopback, true, true));
        assert!(!is_valid_host_for_bind(
            "mud.example.com:0",
            loopback,
            true,
            true
        ));
        assert!(!is_valid_host_for_bind(
            "user@mud.example.com",
            loopback,
            true,
            true
        ));
        assert!(!is_valid_host_for_bind(
            "mud.example.com/path",
            loopback,
            true,
            true
        ));

        // Origin vs Host authority matching handles implicit default ports.
        assert!(authorities_match(
            "mud.example.com",
            true,
            "mud.example.com:443",
            true
        ));
        assert!(authorities_match(
            "mud.example.com:443",
            true,
            "mud.example.com",
            true
        ));
        assert!(!authorities_match(
            "evil.attacker",
            true,
            "mud.example.com",
            true
        ));
        assert!(!authorities_match(
            "mud.example.com",
            true,
            "mud.example.com:80",
            true
        ));
        assert!(!authorities_match(
            "mud.example.com",
            false,
            "mud.example.com",
            true
        ));
        assert!(!authorities_match(
            "mud.example.com:8443",
            false,
            "mud.example.com:8443",
            true
        ));
        assert!(!authorities_match(
            "mud.example.com:443",
            false,
            "mud.example.com",
            true
        ));
    }

    #[test]
    fn ui_http_auth_csrf_host_origin_and_static_routes() {
        use std::net::Ipv4Addr;

        let tmp = tempfile::TempDir::new().unwrap();
        let pwa = tmp.path().join("pwa");
        fs::create_dir_all(&pwa).unwrap();
        fs::write(
            pwa.join("index.html"),
            "<!doctype html><html><body>Mudroom</body></html>",
        )
        .unwrap();
        fs::write(
            pwa.join("mudroom_ui.js"),
            "export default async function() {}",
        )
        .unwrap();
        fs::write(pwa.join("mudroom_ui_bg.wasm"), b"\0asm\x01\0\0\0").unwrap();

        let srv = WebUiServer::start(WebServerConfig {
            bind: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            allow_remote: false,
            pwa_dir: pwa,
            mudroom_config: MudroomConfig::default(),
            config_path: None,
            config_source: "none".to_owned(),
            default_route: RouteBuilderState::default(),
            default_catalog: None,
            auth_token: Some(Arc::<str>::from("secret-ui-tok")),
            auth_token_env: Some("MUD_TEST_UI_TOK".to_owned()),
        })
        .unwrap();
        let base = format!("http://{}", srv.addr());
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();

        // /healthz always unauthenticated 200
        assert_eq!(
            agent
                .get(&format!("{base}/healthz"))
                .call()
                .unwrap()
                .status()
                .as_u16(),
            200
        );

        // /api/auth/status unauthenticated
        let mut st_resp = agent
            .get(&format!("{base}/api/auth/status"))
            .call()
            .unwrap();
        assert_eq!(st_resp.status().as_u16(), 200);
        let st_v: serde_json::Value =
            serde_json::from_str(&st_resp.body_mut().read_to_string().unwrap()).unwrap();
        assert_eq!(st_v["auth_required"], true);
        assert_eq!(st_v["authenticated"], false);

        // Unauth /api/config -> 401
        assert_eq!(
            agent
                .get(&format!("{base}/api/config"))
                .call()
                .unwrap()
                .status()
                .as_u16(),
            401
        );

        // Wrong token / invalid JSON on /api/auth -> 401 / 400
        assert_eq!(
            agent
                .post(&format!("{base}/api/auth"))
                .header("Content-Type", "application/json")
                .send("{bad")
                .unwrap()
                .status()
                .as_u16(),
            400
        );
        assert_eq!(
            agent
                .post(&format!("{base}/api/auth"))
                .header("Content-Type", "application/json")
                .send(r#"{"token":"wrong"}"#)
                .unwrap()
                .status()
                .as_u16(),
            401
        );

        // Valid token -> 200 + Set-Cookie; cookie + bearer work on /api/config
        let ok_auth = agent
            .post(&format!("{base}/api/auth"))
            .header("Content-Type", "application/json")
            .send(r#"{"token":"secret-ui-tok"}"#)
            .unwrap();
        assert_eq!(ok_auth.status().as_u16(), 200);
        let cookie_hdr = ok_auth
            .headers()
            .get("Set-Cookie")
            .and_then(|v| v.to_str().ok())
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();

        assert_eq!(
            agent
                .get(&format!("{base}/api/config"))
                .header("Cookie", &cookie_hdr)
                .call()
                .unwrap()
                .status()
                .as_u16(),
            200
        );
        assert_eq!(
            agent
                .get(&format!("{base}/api/config"))
                .header("Authorization", "Bearer secret-ui-tok")
                .call()
                .unwrap()
                .status()
                .as_u16(),
            200
        );

        // CSRF / Sec-Fetch-Site / Origin / Host / Content-Type / 404 / 405 / SPA fallback
        assert_eq!(
            agent
                .post(&format!("{base}/api/doctor"))
                .header("Authorization", "Bearer secret-ui-tok")
                .header("Content-Type", "application/json")
                .header("Sec-Fetch-Site", "cross-site")
                .send("{}")
                .unwrap()
                .status()
                .as_u16(),
            403
        );
        assert_eq!(
            agent
                .post(&format!("{base}/api/doctor"))
                .header("Authorization", "Bearer secret-ui-tok")
                .header("Content-Type", "application/json")
                .header("Origin", "http://evil.attacker")
                .send("{}")
                .unwrap()
                .status()
                .as_u16(),
            403
        );
        assert_eq!(
            agent
                .post(&format!("{base}/api/doctor"))
                .header("Authorization", "Bearer secret-ui-tok")
                .header("Content-Type", "text/plain")
                .send("{}")
                .unwrap()
                .status()
                .as_u16(),
            415
        );
        assert_eq!(
            agent
                .get(&format!("{base}/api/does-not-exist"))
                .header("Authorization", "Bearer secret-ui-tok")
                .call()
                .unwrap()
                .status()
                .as_u16(),
            404
        );
        assert_eq!(
            agent
                .get(&format!("{base}/catalog"))
                .call()
                .unwrap()
                .status()
                .as_u16(),
            200
        );
        assert_eq!(
            agent
                .get(&format!("{base}/missing.js"))
                .call()
                .unwrap()
                .status()
                .as_u16(),
            404
        );
        assert_eq!(
            agent
                .delete(&format!("{base}/"))
                .call()
                .unwrap()
                .status()
                .as_u16(),
            405
        );
    }

    #[test]
    fn ui_http_doctor_plan_transfer_catalog_media_and_sse() {
        use std::io::Read as _;
        use std::net::Ipv4Addr;

        let tmp = tempfile::TempDir::new().unwrap();
        let pwa = tmp.path().join("pwa");
        fs::create_dir_all(&pwa).unwrap();
        fs::write(
            pwa.join("index.html"),
            "<!doctype html><html><body>Mudroom</body></html>",
        )
        .unwrap();
        fs::write(
            pwa.join("mudroom_ui.js"),
            "export default async function() {}",
        )
        .unwrap();
        fs::write(pwa.join("mudroom_ui_bg.wasm"), b"\0asm\x01\0\0\0").unwrap();

        let src_a = tmp.path().join("src_a");
        let src_b = tmp.path().join("src_b");
        let dst = tmp.path().join("dst");
        let conv_dst = tmp.path().join("conv_out.xmp");
        let lib_path = tmp.path().join("lib.sqlite");
        fs::create_dir_all(&src_a).unwrap();
        fs::create_dir_all(&src_b).unwrap();
        fs::create_dir_all(&dst).unwrap();

        let mut rgba = vec![0u8; 32 * 24 * 4];
        for px in rgba.as_chunks_mut::<4>().0 {
            px[0] = 120;
            px[1] = 140;
            px[2] = 180;
            px[3] = 255;
        }
        let png =
            mudroom_ui_core::encode_rgba8_to_png_with_icc(32, 24, &rgba, false, None).unwrap();
        fs::write(src_a.join("photo_a.png"), &png).unwrap();
        fs::write(src_b.join("photo_b.png"), &png).unwrap();

        let store = mudroom_catalog::LibraryStore::init(
            &lib_path,
            mudroom_catalog::LibraryInitOptions::default(),
        )
        .unwrap();
        let mut cat_st = store.load_state().unwrap();
        let actor = store.actor_id().unwrap();
        let (evs, _) = mudroom_catalog::ingest_paths_into_state(
            &mut cat_st,
            &actor,
            &[src_a.join("photo_a.png")],
            &mudroom_catalog::IngestOptions::default(),
        )
        .unwrap();
        store.append_events(&evs).unwrap();

        let srv = WebUiServer::start(WebServerConfig {
            bind: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            allow_remote: false,
            pwa_dir: pwa,
            mudroom_config: MudroomConfig::default(),
            config_path: None,
            config_source: "none".to_owned(),
            default_route: RouteBuilderState::default(),
            default_catalog: Some(lib_path.display().to_string()),
            auth_token: None,
            auth_token_env: None,
        })
        .unwrap();
        let base = format!("http://{}", srv.addr());
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();

        // /api/catalog/config, open, search, facets, convert, sync error
        assert_eq!(
            agent
                .get(&format!("{base}/api/catalog/config"))
                .call()
                .unwrap()
                .status()
                .as_u16(),
            200
        );
        let mut open_r = agent
            .post(&format!("{base}/api/catalog/open"))
            .header("Content-Type", "application/json")
            .send(serde_json::json!({ "catalog_path": lib_path.display().to_string() }).to_string())
            .unwrap();
        assert_eq!(open_r.status().as_u16(), 200);
        let open_v: serde_json::Value =
            serde_json::from_str(&open_r.body_mut().read_to_string().unwrap()).unwrap();
        let aid = open_v["hits"][0]["asset_id"].as_str().unwrap().to_owned();

        assert_eq!(
            agent
                .post(&format!("{base}/api/catalog/search"))
                .header("Content-Type", "application/json")
                .send(serde_json::json!({ "catalog_path": lib_path.display().to_string(), "query": "" }).to_string())
                .unwrap()
                .status()
                .as_u16(),
            200
        );
        assert_eq!(
            agent
                .post(&format!("{base}/api/catalog/facets"))
                .header("Content-Type", "application/json")
                .send(
                    serde_json::json!({ "catalog_path": lib_path.display().to_string() })
                        .to_string()
                )
                .unwrap()
                .status()
                .as_u16(),
            200
        );
        assert_eq!(
            agent
                .post(&format!("{base}/api/catalog/open"))
                .header("Content-Type", "application/json")
                .send(serde_json::json!({ "catalog_path": "" }).to_string())
                .unwrap()
                .status()
                .as_u16(),
            400
        );
        assert_eq!(
            agent
                .post(&format!("{base}/api/catalog/convert"))
                .header("Content-Type", "application/json")
                .send(
                    serde_json::json!({
                        "from": "canonical",
                        "to": "xmp",
                        "source": lib_path.display().to_string(),
                        "dest": conv_dst.display().to_string(),
                    })
                    .to_string()
                )
                .unwrap()
                .status()
                .as_u16(),
            400
        );
        assert_eq!(
            agent
                .post(&format!("{base}/api/catalog/sync"))
                .header("Content-Type", "application/json")
                .send(
                    serde_json::json!({ "catalog_path": lib_path.display().to_string() })
                        .to_string()
                )
                .unwrap()
                .status()
                .as_u16(),
            400
        );

        // /api/doctor GET + POST + invalid env
        assert_eq!(
            agent
                .get(&format!(
                    "{base}/api/doctor?source=file://{}&dest=file://{}",
                    src_a.display(),
                    dst.display()
                ))
                .call()
                .unwrap()
                .status()
                .as_u16(),
            200
        );
        let valid_doc =
            serde_json::to_string(&RouteBuilderState::default().to_doctor_request()).unwrap();
        assert_eq!(
            agent
                .post(&format!("{base}/api/doctor"))
                .header("Content-Type", "application/json")
                .send(&valid_doc)
                .unwrap()
                .status()
                .as_u16(),
            200
        );
        assert_eq!(
            agent
                .post(&format!("{base}/api/doctor"))
                .header("Content-Type", "application/json")
                .send(r#"{"bearer_token_env":"bad env!"}"#)
                .unwrap()
                .status()
                .as_u16(),
            400
        );

        // /api/plan + /api/transfers + cancel + errors
        let plan_req_struct = PlanBackendRequest {
            source: EndpointUri::parse(&format!("file://{}", src_a.display())).unwrap(),
            destinations: vec![EndpointUri::parse(&format!("file://{}", dst.display())).unwrap()],
            mode: mudroom_core::TransferMode::Copy,
            transform: mudroom_core::PathTransformConfig::default(),
            transport: mudroom_core::ResourcePreset::Balanced.config(),
            cloud: CloudConfig::default(),
            nas: NasConfig::default(),
            bearer_token_env: None,
            db_path: None,
            resume: false,
            probe_headers: false,
        };
        let mut plan_body = serde_json::to_value(&plan_req_struct).unwrap();
        plan_body["sources"] = serde_json::json!([
            format!("file://{}", src_a.display()),
            format!("file://{}", src_b.display())
        ]);
        let mut plan_r = agent
            .post(&format!("{base}/api/plan"))
            .header("Content-Type", "application/json")
            .send(plan_body.to_string())
            .unwrap();
        assert_eq!(plan_r.status().as_u16(), 202);
        let plan_v: serde_json::Value =
            serde_json::from_str(&plan_r.body_mut().read_to_string().unwrap()).unwrap();
        let jid = plan_v["job_id"].as_u64().unwrap();

        assert_eq!(
            agent
                .post(&format!("{base}/api/transfers/{jid}/cancel"))
                .header("Content-Type", "application/json")
                .send("{}")
                .unwrap()
                .status()
                .as_u16(),
            200
        );
        assert_eq!(
            agent
                .post(&format!("{base}/api/transfers/notanumber/cancel"))
                .header("Content-Type", "application/json")
                .send("{}")
                .unwrap()
                .status()
                .as_u16(),
            400
        );
        let mut bad_plan = plan_body.clone();
        bad_plan["source"] = serde_json::json!(format!("file://{}", src_b.display()));
        assert_eq!(
            agent
                .post(&format!("{base}/api/plan"))
                .header("Content-Type", "application/json")
                .send(bad_plan.to_string())
                .unwrap()
                .status()
                .as_u16(),
            400
        );

        let tx_req_struct = TransferBackendRequest {
            source: EndpointUri::parse(&format!("file://{}", src_a.display())).unwrap(),
            destinations: vec![EndpointUri::parse(&format!("file://{}", dst.display())).unwrap()],
            mode: mudroom_core::TransferMode::Copy,
            transform: mudroom_core::PathTransformConfig::default(),
            transport: mudroom_core::ResourcePreset::Balanced.config(),
            cloud: CloudConfig::default(),
            nas: NasConfig::default(),
            bearer_token_env: None,
            db_path: None,
            resume: false,
            entries: None,
        };
        let mut tx_r = agent
            .post(&format!("{base}/api/transfers"))
            .header("Content-Type", "application/json")
            .send(serde_json::to_string(&tx_req_struct).unwrap())
            .unwrap();
        assert_eq!(tx_r.status().as_u16(), 202);
        let _ = tx_r.body_mut().read_to_string();

        // /api/media/detail, thumb, preview?format=json, full?format=jpeg + ETag 304 + errors
        let det_r = agent
            .get(&format!("{base}/api/media/detail/{aid}"))
            .call()
            .unwrap();
        assert_eq!(det_r.status().as_u16(), 200);
        let det_etag = det_r
            .headers()
            .get("ETag")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            agent
                .get(&format!("{base}/api/media/detail/{aid}"))
                .header("If-None-Match", &det_etag)
                .call()
                .unwrap()
                .status()
                .as_u16(),
            304
        );

        let prev_r = agent
            .get(&format!("{base}/api/media/preview/{aid}?format=json"))
            .call()
            .unwrap();
        assert_eq!(prev_r.status().as_u16(), 200);
        let prev_etag = prev_r
            .headers()
            .get("ETag")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            agent
                .get(&format!("{base}/api/media/preview/{aid}?format=json"))
                .header("If-None-Match", &prev_etag)
                .call()
                .unwrap()
                .status()
                .as_u16(),
            304
        );
        assert_eq!(
            agent
                .get(&format!("{base}/api/media/full/{aid}?format=jpeg"))
                .call()
                .unwrap()
                .status()
                .as_u16(),
            200
        );
        assert_eq!(
            agent
                .get(&format!("{base}/api/media/thumb/{aid}?tier=bogus"))
                .call()
                .unwrap()
                .status()
                .as_u16(),
            400
        );
        assert_eq!(
            agent
                .get(&format!("{base}/api/media/thumb/{aid}?format=bmp"))
                .call()
                .unwrap()
                .status()
                .as_u16(),
            400
        );
        assert_eq!(
            agent
                .get(&format!("{base}/api/media/unknown/{aid}"))
                .call()
                .unwrap()
                .status()
                .as_u16(),
            404
        );
        assert_eq!(
            agent
                .get(&format!("{base}/api/media/thumb/..%2Fsecret"))
                .call()
                .unwrap()
                .status()
                .as_u16(),
            400
        );

        // /api/events SSE stream with Last-Event-ID replay
        thread::sleep(Duration::from_millis(250));
        let mut sse_r = agent
            .get(&format!("{base}/api/events"))
            .header("Last-Event-ID", "0")
            .call()
            .unwrap();
        assert_eq!(sse_r.status().as_u16(), 200);
        let mut buf = [0u8; 256];
        let n = sse_r.body_mut().as_reader().read(&mut buf).unwrap_or(0);
        assert!(n > 0);
    }

    #[test]
    fn ui_unit_helpers_and_validation() {
        assert!(validate_no_inline_uri_secrets("").is_ok());
        assert!(validate_no_inline_uri_secrets("s3://bucket/path").is_ok());
        assert!(validate_no_inline_uri_secrets("sftp://user:[REDACTED]@host/dir").is_ok());
        assert!(validate_no_inline_uri_secrets("sftp://user:pw@host/dir").is_err());
        assert!(validate_no_inline_uri_secrets("https://host/obj?token=abc123").is_err());

        assert_eq!(
            browsable_url("0.0.0.0:7878".parse().unwrap()),
            "http://127.0.0.1:7878/"
        );
        assert_eq!(
            browsable_url("[::]:7878".parse().unwrap()),
            "http://[::1]:7878/"
        );

        let err = cmd_ui(
            UiArgs {
                web: true,
                bind: "0.0.0.0".parse().unwrap(),
                port: 0,
                pwa_dir: None,
                open: false,
                allow_remote: false,
                auth_token_env: None,
                catalog: None,
                cfg: ConfigArgs::default(),
            },
            false,
        )
        .unwrap_err();
        assert!(err.to_string().contains("--allow-remote"));
        assert!(load_auth_token(Some("invalid env name!")).is_err());
    }

    #[test]
    fn build_catalog_redactor_preserves_foreign_files_and_scrubs_library_auth_envs() {
        let dir = tempfile::TempDir::new().unwrap();
        let foreign_lrcat = dir.path().join("shoot.lrcat");
        let stub_bytes = b"foreign-lrcat-placeholder";
        fs::write(&foreign_lrcat, stub_bytes).unwrap();

        let lib_path = dir.path().join("library.sqlite");
        let lib = mudroom_catalog::LibraryStore::init(
            &lib_path,
            mudroom_catalog::LibraryInitOptions::default(),
        )
        .unwrap();
        let env_name = "MUDROOM_UI_UNIT_REDACTOR_ENV_P1";
        let secret_val = "UnitTestRedactorSecretValue42";
        let lookup = |k: &str| (k == env_name).then(|| secret_val.to_owned());
        lib.upsert_repo_remote(&mudroom_core::RepoRemote {
            name: "origin".to_owned(),
            catalog_id: "default".to_owned(),
            kind: mudroom_core::RepoBackendKind::TransportBundle,
            redacted_uri: "s3://bucket/mudroom".to_owned(),
            auth_env: Some(env_name.to_owned()),
            role: mudroom_core::RepoRole::ReadWriteMirror,
            auto_sync: false,
            priority: 10,
        })
        .unwrap();
        drop(lib);

        let state = ServerState {
            bound_addr: "127.0.0.1:0".parse().unwrap(),
            allow_remote: false,
            pwa_root: dir.path().to_path_buf(),
            backend: Mutex::new(LocalBackend::new()),
            mudroom_config: Mutex::new(MudroomConfig::default()),
            config_path: Mutex::new(None),
            config_source: Mutex::new("default".to_owned()),
            default_route: Mutex::new(RouteBuilderState::default()),
            default_catalog: None,
            active_catalog_ctx: Mutex::new(Some(foreign_lrcat.display().to_string())),
            active_library_path: Mutex::new(None),
            catalog_write_lock: Mutex::new(()),
            cull_sessions: Mutex::new(HashMap::new()),
            agent_runs: Mutex::new(HashMap::new()),
            auth_token: None,
            auth_token_env: None,
            job_redactors: Mutex::new(HashMap::new()),
            sse: Mutex::new(SseHub::new()),
            rpc_dispatcher: Arc::new(crate::host_rpc::MudHostDispatcher::new(
                None,
                MudroomConfig::default(),
                mudroom_api::generated::CapabilityLevel::StageOnly,
            )),
            shutdown: Arc::new(AtomicBool::new(false)),
        };

        // 1. Foreign file via active_catalog_ctx + catalog_path stays byte-identical with no sidecars.
        let _r0 = build_catalog_redactor_with_lookup(
            &state,
            None,
            Some(&foreign_lrcat.display().to_string()),
            &lookup,
        );
        assert_eq!(fs::read(&foreign_lrcat).unwrap(), stub_bytes);
        assert!(!dir.path().join("shoot.lrcat-wal").exists());
        assert!(!dir.path().join("shoot.lrcat-shm").exists());

        // 2. Real LibraryStore recorded in active_catalog_ctx scrubs repo_remotes.auth_env even when catalog_path=None.
        record_active_catalog_ctx(&state, &lib_path.display().to_string());
        let r1 = build_catalog_redactor_with_lookup(&state, None, None, &lookup);
        let scrubbed = scrub_catalog_str(&r1, &format!("leaked {secret_val}"));
        assert!(!scrubbed.contains(secret_val));
        assert!(scrubbed.contains("[REDACTED]"));
    }
}
