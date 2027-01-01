use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

use crate::generated::dispatch_host_rpc;
use crate::mock::MockHostDispatcher;
use crate::spec::ApiSpec;

const MAX_RPC_BODY_BYTES: u64 = 8 * 1024 * 1024;

/// Errors returned while running Chrome V8 JS SDK verification.
#[derive(Debug, Error)]
pub enum JsRuntimeError {
    /// Failed to locate or launch headless Chrome.
    #[error("chrome execution failed: {0}")]
    Chrome(String),
    /// Local HTTP conformance harness I/O error.
    #[error("harness I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// JSON encoding/decoding error.
    #[error("harness JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

/// One Stage B conformance case sent to Chrome V8.
#[derive(Debug, Clone, Serialize)]
pub struct JsCaseInput {
    pub case_key: String,
    pub op_id: String,
    pub js_path: String,
    pub args: Vec<serde_json::Value>,
}

/// Result returned from Chrome V8 for one Stage B case.
#[derive(Debug, Clone, Deserialize)]
pub struct JsCaseResult {
    pub case_key: String,
    pub ok: bool,
    #[serde(default)]
    pub result: Option<serde_json::Value>,
    #[serde(default)]
    pub error_code: Option<String>,
    #[serde(default)]
    pub error_message: Option<String>,
}

/// Full Stage A + Stage B report posted back by Chrome V8.
#[derive(Debug, Clone, Deserialize)]
pub struct ChromeJsReport {
    pub mud_exports: Vec<String>,
    pub img_exports: Vec<String>,
    pub mud_top_keys: Vec<String>,
    pub img_top_keys: Vec<String>,
    pub namespace_ok: BTreeMap<String, bool>,
    pub shared_error_class_ok: bool,
    pub mud_host_call_smoke_ok: bool,
    #[serde(default)]
    pub import_error: Option<String>,
    pub case_results: Vec<JsCaseResult>,
}

struct ServerGuard {
    server: Arc<Server>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.server.unblock();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn as_mut(&mut self) -> Option<&mut Child> {
        self.0.as_mut()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Discovers a headless Chrome / Chromium binary via `CHROME_BIN` or `PATH`.
pub fn find_chrome_binary() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("CHROME_BIN") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let path_var = std::env::var_os("PATH")?;
    for cand in ["google-chrome", "chromium", "chromium-browser"] {
        for dir in std::env::split_paths(&path_var) {
            let full = dir.join(cand);
            if full.is_file() {
                return Some(full);
            }
        }
    }
    None
}

fn resolve_tmp_root() -> PathBuf {
    for key in ["SWARM_TMP_ROOT", "MUDROOM_TMP_ROOT"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                let p = PathBuf::from(trimmed);
                if p.is_dir() || std::fs::create_dir_all(&p).is_ok() {
                    return p;
                }
            }
        }
    }
    std::env::temp_dir()
}

/// Executes Stage A JS export verification and all Stage B JS cases inside real Chrome V8.
pub fn run_chrome_js_suite(
    chrome_bin: &Path,
    root: &Path,
    spec: &ApiSpec,
    cases: &[JsCaseInput],
) -> Result<ChromeJsReport, JsRuntimeError> {
    let mud_js = Arc::new(std::fs::read_to_string(root.join("sdk/js/mud.js"))?);
    let img_js = Arc::new(std::fs::read_to_string(root.join("sdk/js/img.js"))?);
    let expected_js_paths: Vec<(String, String)> = spec
        .op
        .iter()
        .map(|op| (op.id.clone(), op.js.clone()))
        .collect();
    let spec_json = Arc::new(serde_json::to_string(&expected_js_paths)?);
    let cases_json = Arc::new(serde_json::to_string(cases)?);
    let runner_html = Arc::new(RUNNER_HTML.to_string());

    let server = Arc::new(
        Server::http("127.0.0.1:0")
            .map_err(|e| JsRuntimeError::Chrome(format!("failed to bind tiny_http: {e}")))?,
    );
    let port = server
        .server_addr()
        .to_ip()
        .map(|a| a.port())
        .ok_or_else(|| JsRuntimeError::Chrome("missing local server port".to_string()))?;

    let report_slot: Arc<(Mutex<Option<ChromeJsReport>>, Condvar)> =
        Arc::new((Mutex::new(None), Condvar::new()));
    let stop_flag = Arc::new(AtomicBool::new(false));

    let srv_ref = Arc::clone(&server);
    let srv_stop = Arc::clone(&stop_flag);
    let srv_report = Arc::clone(&report_slot);
    let srv_mud = Arc::clone(&mud_js);
    let srv_img = Arc::clone(&img_js);
    let srv_html = Arc::clone(&runner_html);
    let srv_spec = Arc::clone(&spec_json);
    let srv_cases = Arc::clone(&cases_json);

    let handle = std::thread::spawn(move || {
        while !srv_stop.load(Ordering::Acquire) {
            match srv_ref.recv_timeout(Duration::from_millis(50)) {
                Ok(Some(req)) => {
                    let _ = handle_tiny_http_req(
                        req,
                        &srv_mud,
                        &srv_img,
                        &srv_html,
                        &srv_spec,
                        &srv_cases,
                        &srv_report,
                    );
                }
                Ok(None) => {}
                Err(_) => break,
            }
        }
    });
    let _server_guard = ServerGuard {
        server: Arc::clone(&server),
        stop: Arc::clone(&stop_flag),
        handle: Some(handle),
    };

    let tmp_root = resolve_tmp_root();
    let profile_dir = tempfile::Builder::new()
        .prefix("mudroom_api_chrome_")
        .tempdir_in(&tmp_root)?;
    let stderr_path = profile_dir.path().join("chrome_stderr.log");
    let stderr_file = File::create(&stderr_path)?;

    let url = format!("http://127.0.0.1:{port}/runner.html");
    let child = Command::new(chrome_bin)
        .args([
            "--headless=new",
            "--no-sandbox",
            "--disable-gpu",
            "--disable-dev-shm-usage",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-background-networking",
            "--disable-extensions",
        ])
        .arg(format!("--user-data-dir={}", profile_dir.path().display()))
        .arg(&url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .map_err(|e| {
            JsRuntimeError::Chrome(format!("failed to spawn {}: {e}", chrome_bin.display()))
        })?;
    let mut child_guard = ChildGuard(Some(child));

    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let now = Instant::now();
        if now >= deadline {
            let err_log = std::fs::read_to_string(&stderr_path).unwrap_or_default();
            return Err(JsRuntimeError::Chrome(format!(
                "timed out waiting 20s for Chrome V8 conformance report (stderr: {})",
                err_log.trim()
            )));
        }
        let slice = (deadline - now).min(Duration::from_millis(50));
        {
            let guard = report_slot.0.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(rep) = guard.as_ref() {
                return Ok(rep.clone());
            }
            let (after_wait, _) = report_slot
                .1
                .wait_timeout(guard, slice)
                .unwrap_or_else(|p| p.into_inner());
            if let Some(rep) = after_wait.as_ref() {
                return Ok(rep.clone());
            }
        }
        if let Some(child) = child_guard.as_mut()
            && let Some(status) = child
                .try_wait()
                .map_err(|e| JsRuntimeError::Chrome(format!("wait failed: {e}")))?
        {
            let err_log = std::fs::read_to_string(&stderr_path).unwrap_or_default();
            return Err(JsRuntimeError::Chrome(format!(
                "chrome exited early ({status}) before posting report (stderr: {})",
                err_log.trim()
            )));
        }
    }
}

const RUNNER_HTML: &str = r#"<!doctype html>
<html>
<head><meta charset="utf-8"><title>mudroom-api parity runner</title></head>
<body>
<script type="module">
globalThis.__mudHttpTransportUrl = window.location.origin + "/rpc";

function resolvePath(root, dotted) {
  const parts = dotted.split(".");
  let cur = root;
  for (const p of parts) {
    if (cur == null || !(p in cur)) return undefined;
    cur = cur[p];
  }
  return cur;
}

const report = {
  mud_exports: [],
  img_exports: [],
  mud_top_keys: [],
  img_top_keys: [],
  namespace_ok: {},
  shared_error_class_ok: false,
  mud_host_call_smoke_ok: false,
  import_error: null,
  case_results: [],
};

try {
  const mud = await import("/sdk/js/mud.js");
  const img = await import("/sdk/js/img.js");
  report.mud_exports = Object.keys(mud.__mud_exports__ || {}).sort();
  report.img_exports = Object.keys(img.__mud_exports__ || {}).sort();
  report.mud_top_keys = Object.keys(mud).sort();
  report.img_top_keys = Object.keys(img).sort();

  const expected = await (await fetch("/spec.json")).json();
  const roots = { mud, img };
  for (const [opId, jsPath] of expected) {
    const fn = resolvePath(roots, jsPath);
    report.namespace_ok[opId] = typeof fn === "function";
  }

  try {
    await img.renderProxy("missing_01");
  } catch (err) {
    report.shared_error_class_ok = (err instanceof mud.HostRpcError) && (err instanceof img.HostRpcError);
  }

  let interceptedMethod = null;
  globalThis.__mudHostCall = async (method, params) => {
    interceptedMethod = method;
    const resp = await fetch(globalThis.__mudHttpTransportUrl, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
    });
    return await resp.json();
  };
  const smokeRes = await mud.connect({ capability: "stage_only" });
  report.mud_host_call_smoke_ok = interceptedMethod === "mud.connect" && smokeRes && smokeRes.protocol_version === 1;
  delete globalThis.__mudHostCall;

  const cases = await (await fetch("/cases.json")).json();
  for (const c of cases) {
    const fn = resolvePath(roots, c.js_path);
    if (typeof fn !== "function") {
      report.case_results.push({
        case_key: c.case_key,
        ok: false,
        error_code: "INTERNAL_ERROR",
        error_message: `missing JS export at ${c.js_path}`,
      });
      continue;
    }
    try {
      const result = await fn(...(c.args || []));
      report.case_results.push({
        case_key: c.case_key,
        ok: true,
        result,
      });
    } catch (err) {
      report.case_results.push({
        case_key: c.case_key,
        ok: false,
        error_code: (err && err.code) ? String(err.code) : "INTERNAL_ERROR",
        error_message: (err && err.message) ? String(err.message) : String(err),
      });
    }
  }
} catch (err) {
  report.import_error = String(err && err.stack ? err.stack : err);
}

await fetch("/report", {
  method: "POST",
  headers: { "content-type": "application/json" },
  body: JSON.stringify(report),
});
document.title = "MUDROOM_PARITY_DONE";
</script>
</body>
</html>
"#;

#[derive(Debug, Deserialize)]
struct RpcRequestBody {
    method: String,
    #[serde(default)]
    params: serde_json::Value,
}

fn respond_bytes(
    req: Request,
    status: u16,
    content_type: &str,
    body: Vec<u8>,
) -> std::io::Result<()> {
    let mut resp = Response::from_data(body).with_status_code(StatusCode(status));
    if let Ok(hdr) = Header::from_bytes("Content-Type", content_type) {
        resp = resp.with_header(hdr);
    }
    req.respond(resp)
}

fn read_bounded_body(req: &mut Request) -> Result<Vec<u8>, JsRuntimeError> {
    let mut buf = Vec::new();
    let mut limited = req.as_reader().take(MAX_RPC_BODY_BYTES + 1);
    limited.read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_RPC_BODY_BYTES {
        return Err(JsRuntimeError::Chrome(format!(
            "request body exceeded {MAX_RPC_BODY_BYTES} bytes"
        )));
    }
    Ok(buf)
}

fn handle_tiny_http_req(
    mut req: Request,
    mud_js: &str,
    img_js: &str,
    runner_html: &str,
    spec_json: &str,
    cases_json: &str,
    report_slot: &Arc<(Mutex<Option<ChromeJsReport>>, Condvar)>,
) -> Result<(), JsRuntimeError> {
    let url = req.url().to_string();
    let method = req.method().clone();
    match (method, url.as_str()) {
        (Method::Get, "/" | "/runner.html") => {
            respond_bytes(
                req,
                200,
                "text/html; charset=utf-8",
                runner_html.as_bytes().to_vec(),
            )?;
        }
        (Method::Get, "/sdk/js/mud.js") => {
            respond_bytes(
                req,
                200,
                "application/javascript; charset=utf-8",
                mud_js.as_bytes().to_vec(),
            )?;
        }
        (Method::Get, "/sdk/js/img.js") => {
            respond_bytes(
                req,
                200,
                "application/javascript; charset=utf-8",
                img_js.as_bytes().to_vec(),
            )?;
        }
        (Method::Get, "/spec.json") => {
            respond_bytes(
                req,
                200,
                "application/json; charset=utf-8",
                spec_json.as_bytes().to_vec(),
            )?;
        }
        (Method::Get, "/cases.json") => {
            respond_bytes(
                req,
                200,
                "application/json; charset=utf-8",
                cases_json.as_bytes().to_vec(),
            )?;
        }
        (Method::Post, "/rpc") => {
            let body = match read_bounded_body(&mut req) {
                Ok(b) => b,
                Err(err) => {
                    let payload = serde_json::to_vec(&serde_json::json!({
                        "__mud_rpc_envelope": true,
                        "ok": false,
                        "error": { "code": "INVALID_ARGUMENT", "message": err.to_string() }
                    }))?;
                    respond_bytes(req, 413, "application/json; charset=utf-8", payload)?;
                    return Ok(());
                }
            };
            let dispatcher = MockHostDispatcher;
            let resp_json = match serde_json::from_slice::<RpcRequestBody>(&body) {
                Ok(rpc_req) => {
                    match dispatch_host_rpc(&dispatcher, &rpc_req.method, rpc_req.params) {
                        Ok(result) => serde_json::json!({
                            "__mud_rpc_envelope": true,
                            "ok": true,
                            "result": result,
                        }),
                        Err(err) => serde_json::json!({
                            "__mud_rpc_envelope": true,
                            "ok": false,
                            "error": {
                                "code": err.code.as_str(),
                                "message": err.message,
                                "details": err.details,
                            }
                        }),
                    }
                }
                Err(err) => serde_json::json!({
                    "__mud_rpc_envelope": true,
                    "ok": false,
                    "error": {
                        "code": "INVALID_ARGUMENT",
                        "message": err.to_string(),
                    }
                }),
            };
            let bytes = serde_json::to_vec(&resp_json)?;
            respond_bytes(req, 200, "application/json; charset=utf-8", bytes)?;
        }
        (Method::Post, "/report") => {
            let body = read_bounded_body(&mut req)?;
            let rep: ChromeJsReport = serde_json::from_slice(&body)?;
            {
                let mut guard = report_slot.0.lock().unwrap_or_else(|p| p.into_inner());
                *guard = Some(rep);
                report_slot.1.notify_all();
            }
            respond_bytes(
                req,
                200,
                "application/json; charset=utf-8",
                b"{\"ok\":true}".to_vec(),
            )?;
        }
        _ => {
            respond_bytes(req, 404, "text/plain; charset=utf-8", b"not found".to_vec())?;
        }
    }
    Ok(())
}
