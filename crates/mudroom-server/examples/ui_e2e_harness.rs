#![forbid(unsafe_code)]

//! Test-only HTTP + SSE harness for headless Chrome CDP UI E2E and V8 coverage tests.
//!
//! Built solely as a Cargo example (`dev-dependencies` only) so `mud` and `mudroom-desktop`
//! ship zero Web UI HTTP servers.

use std::fs;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use mudroom_core::MudroomConfig;
use mudroom_server::{
    ApiMethod, ApiRequest, ApiResponse, MAX_IMPORT_UPLOAD_BYTES, MudroomRuntime, RuntimeConfig,
    load_default_config,
};
use mudroom_ui_core::RouteBuilderState;
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

struct CliOpts {
    web_dir: PathBuf,
    bind: IpAddr,
    port: u16,
    catalog: Option<String>,
    no_config: bool,
    json: bool,
}

fn parse_args() -> CliOpts {
    let mut web_dir = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../web"));
    let mut bind = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let mut port = 0u16;
    let mut catalog = None;
    let mut no_config = false;
    let mut json = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--web-dir" => {
                let val = args.next().expect("--web-dir requires a path");
                web_dir = PathBuf::from(val);
            }
            "--bind" => {
                let val = args.next().expect("--bind requires an IP");
                bind = val.parse().expect("invalid --bind IP");
            }
            "--port" => {
                let val = args.next().expect("--port requires a u16");
                port = val.parse().expect("invalid --port");
            }
            "--catalog" => {
                catalog = Some(args.next().expect("--catalog requires a path"));
            }
            "--no-config" => {
                no_config = true;
            }
            "--json" => {
                json = true;
            }
            other => {
                panic!("unknown ui_e2e_harness argument: {other}");
            }
        }
    }
    CliOpts {
        web_dir,
        bind,
        port,
        catalog,
        no_config,
        json,
    }
}

fn content_type_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("json") => "application/json; charset=utf-8",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    }
}

fn resolve_static_asset(web_canon: &Path, req_path: &str) -> Option<PathBuf> {
    let trimmed = req_path.split('?').next().unwrap_or(req_path);
    let rel = trimmed.trim_start_matches('/');
    let rel = if rel.is_empty() { "index.html" } else { rel };
    let mut candidate = web_canon.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(seg) => candidate.push(seg),
            Component::CurDir => {}
            _ => return None,
        }
    }
    let meta = fs::symlink_metadata(&candidate).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let canon = fs::canonicalize(&candidate).ok()?;
    if !canon.starts_with(web_canon) {
        return None;
    }
    Some(canon)
}

fn respond_api(req: Request, runtime: &MudroomRuntime) {
    let raw_url = req.url().to_owned();
    let is_head = matches!(req.method(), Method::Head);
    let method = match req.method() {
        Method::Get | Method::Head => ApiMethod::Get,
        Method::Post => ApiMethod::Post,
        Method::Put => ApiMethod::Put,
        Method::Patch => ApiMethod::Patch,
        Method::Delete => ApiMethod::Delete,
        _ => {
            let _ = req.respond(
                Response::from_string(r#"{"error":"method not allowed"}"#)
                    .with_status_code(StatusCode(405)),
            );
            return;
        }
    };
    let if_none_match = req
        .headers()
        .iter()
        .find(|h| h.field.equiv("if-none-match"))
        .map(|h| h.value.as_str().to_owned());

    let mut body = Vec::new();
    let mut req = req;
    let cap = MAX_IMPORT_UPLOAD_BYTES as usize + 1;
    let mut limited = req.as_reader().take(cap as u64);
    if limited.read_to_end(&mut body).is_err() {
        let _ = req.respond(
            Response::from_string(r#"{"error":"failed to read body"}"#)
                .with_status_code(StatusCode(400)),
        );
        return;
    }
    if body.len() > MAX_IMPORT_UPLOAD_BYTES as usize {
        let _ = req.respond(
            Response::from_string(r#"{"error":"payload too large"}"#)
                .with_status_code(StatusCode(413)),
        );
        return;
    }

    let api_resp: ApiResponse = runtime.dispatch(ApiRequest {
        method,
        raw_url,
        if_none_match,
        body,
    });

    let body_bytes = if is_head { Vec::new() } else { api_resp.body };
    let mut resp = Response::from_data(body_bytes).with_status_code(StatusCode(api_resp.status));
    if !api_resp.content_type.is_empty()
        && let Ok(h) = Header::from_bytes("Content-Type", api_resp.content_type.as_bytes())
    {
        resp = resp.with_header(h);
    }
    let mut has_cache_control = false;
    for (name, val) in api_resp.headers {
        if name.eq_ignore_ascii_case("cache-control") {
            has_cache_control = true;
        }
        if let Ok(h) = Header::from_bytes(name.as_bytes(), val.as_bytes()) {
            resp = resp.with_header(h);
        }
    }
    if !has_cache_control
        && let Ok(h) = Header::from_bytes("Cache-Control", b"no-cache, no-store, must-revalidate")
    {
        resp = resp.with_header(h);
    }
    let _ = req.respond(resp);
}

fn main() {
    let opts = parse_args();
    assert!(
        opts.bind.is_loopback(),
        "ui_e2e_harness only binds loopback addresses (got {})",
        opts.bind
    );
    let web_canon = fs::canonicalize(&opts.web_dir).unwrap_or_else(|e| {
        panic!(
            "cannot canonicalize web dir {}: {e}",
            opts.web_dir.display()
        )
    });
    assert!(
        web_canon.join("index.html").is_file(),
        "missing index.html in {}",
        web_canon.display()
    );

    let (mudroom_config, config_path, config_source) = if opts.no_config {
        (MudroomConfig::default(), None, "none".to_owned())
    } else {
        let loaded = load_default_config().expect("load default config");
        (
            loaded.config,
            loaded.path,
            loaded.source.as_str().to_owned(),
        )
    };
    let default_route = RouteBuilderState::from_mudroom_config(&mudroom_config);

    let sse_clients: Arc<Mutex<Vec<Sender<Vec<u8>>>>> = Arc::new(Mutex::new(Vec::new()));
    let sse_clients_sink = Arc::clone(&sse_clients);
    let event_sink = Arc::new(move |json: &str| {
        let frame = format!("event: backend_event\ndata: {json}\n\n").into_bytes();
        let mut guard = sse_clients_sink.lock().unwrap_or_else(|p| p.into_inner());
        guard.retain(|tx| tx.send(frame.clone()).is_ok());
    });

    let runtime = Arc::new(
        MudroomRuntime::start(RuntimeConfig {
            mudroom_config,
            config_path,
            config_source,
            default_route,
            default_catalog: opts.catalog,
            is_desktop: false,
            event_sink: Some(event_sink),
        })
        .expect("start MudroomRuntime"),
    );

    let bind_addr = SocketAddr::new(opts.bind, opts.port);
    let server = Arc::new(Server::http(bind_addr).expect("bind ui_e2e_harness HTTP server"));
    let actual_addr = server.server_addr().to_ip().expect("local socket addr");
    let url = format!("http://{actual_addr}/");
    if opts.json {
        println!(
            "{}",
            serde_json::json!({
                "url": url,
                "web_dir": web_canon,
            })
        );
    } else {
        println!("Mudroom E2E harness listening on {url}");
    }
    let _ = io::stdout().flush();

    for req in server.incoming_requests() {
        let url_path = req.url().split('?').next().unwrap_or("").to_owned();
        if url_path == "/api/events" && matches!(req.method(), Method::Get) {
            let (tx, rx) = mpsc::channel();
            sse_clients
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(tx);
            thread::spawn(move || {
                let mut writer = req.into_writer();
                let headers = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\nX-Accel-Buffering: no\r\n\r\n: connected\n\n";
                if writer.write_all(headers).is_err() || writer.flush().is_err() {
                    return;
                }
                let keepalive = Duration::from_secs(10);
                let mut next_keepalive = Instant::now() + keepalive;
                loop {
                    let wait_for = next_keepalive.saturating_duration_since(Instant::now());
                    match rx.recv_timeout(wait_for) {
                        Ok(frame) => {
                            if writer.write_all(&frame).is_err() || writer.flush().is_err() {
                                break;
                            }
                            next_keepalive = Instant::now() + keepalive;
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            if writer.write_all(b": keepalive\n\n").is_err()
                                || writer.flush().is_err()
                            {
                                break;
                            }
                            next_keepalive = Instant::now() + keepalive;
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            });
            continue;
        }
        if url_path == "/api" || url_path.starts_with("/api/") {
            let rt = Arc::clone(&runtime);
            thread::spawn(move || {
                respond_api(req, &rt);
            });
            continue;
        }
        if matches!(req.method(), Method::Get | Method::Head)
            && let Some(asset) = resolve_static_asset(&web_canon, req.url())
            && let Ok(bytes) = fs::read(&asset)
        {
            let is_head = matches!(req.method(), Method::Head);
            let ct = content_type_for(&asset);
            let mut resp = Response::from_data(if is_head { Vec::new() } else { bytes })
                .with_status_code(StatusCode(200));
            if let Ok(h) = Header::from_bytes("Content-Type", ct.as_bytes()) {
                resp = resp.with_header(h);
            }
            if let Ok(h) =
                Header::from_bytes("Cache-Control", b"no-cache, no-store, must-revalidate")
            {
                resp = resp.with_header(h);
            }
            let _ = req.respond(resp);
            continue;
        }
        let _ = req.respond(Response::from_string("Not Found").with_status_code(StatusCode(404)));
    }
}
