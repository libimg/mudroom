use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use mudroom_server::{
    ApiMethod, ApiRequest, ApiResponse, EventSink, MAX_IMPORT_UPLOAD_BYTES, MudroomRuntime,
};
use tauri::http::header::{HeaderName, HeaderValue};
use tauri::ipc::InvokeBody;
use tauri::{Emitter, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_dialog::DialogExt;

use crate::desktop::{DesktopBackend, parse_launch_library_arg};

struct DesktopState {
    runtime: Mutex<Option<Arc<MudroomRuntime>>>,
}

const PICK_FILTER_EXTS: &[&str] = &[
    "jpg",
    "jpeg",
    "png",
    "tif",
    "tiff",
    "webp",
    "heic",
    "heif",
    "avif",
    "jxl",
    "dng",
    "arw",
    "cr2",
    "cr3",
    "nef",
    "nrw",
    "raf",
    "orf",
    "rw2",
    "pef",
    "srw",
    "rwl",
    "3fr",
    "fff",
    "iiq",
    "mrw",
    "x3f",
    "lrcat",
    "lrlibrary",
    "cocatalogdb",
    "db",
    "xmp",
    "json",
];

#[derive(serde::Serialize)]
struct ApiInvokeResp {
    status: u16,
    body: serde_json::Value,
}

fn is_app_origin_url(url: &tauri::Url) -> bool {
    (url.scheme() == "tauri" && url.host_str() == Some("localhost"))
        || (matches!(url.scheme(), "http" | "https") && url.host_str() == Some("tauri.localhost"))
}

fn allowed_cors_origin(origin_hdr: Option<&str>) -> &'static str {
    match origin_hdr.map(str::trim) {
        Some("tauri://localhost") => "tauri://localhost",
        Some("http://tauri.localhost") => "http://tauri.localhost",
        Some("https://tauri.localhost") => "https://tauri.localhost",
        _ => {
            if cfg!(windows) {
                "http://tauri.localhost"
            } else {
                "tauri://localhost"
            }
        }
    }
}

fn verify_main_app_origin<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
) -> std::result::Result<(), String> {
    if webview.window().label() != "main" {
        return Err("forbidden window".to_owned());
    }
    let url = webview
        .url()
        .map_err(|e| format!("failed reading webview URL: {e}"))?;
    if !is_app_origin_url(&url) {
        return Err("forbidden origin".to_owned());
    }
    Ok(())
}

fn clone_runtime(
    state: &tauri::State<'_, DesktopState>,
) -> std::result::Result<Arc<MudroomRuntime>, String> {
    state
        .runtime
        .lock()
        .map_err(|_| "desktop runtime lock poisoned".to_owned())?
        .as_ref()
        .map(Arc::clone)
        .ok_or_else(|| "desktop runtime shut down".to_owned())
}

fn api_resp_to_invoke(resp: ApiResponse) -> ApiInvokeResp {
    let body = if resp.content_type.contains("application/json") {
        if resp.body.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&resp.body).unwrap_or(serde_json::Value::Null)
        }
    } else if resp.body.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::Value::String(String::from_utf8_lossy(&resp.body).into_owned())
    };
    ApiInvokeResp {
        status: resp.status,
        body,
    }
}

fn internal_error_http_response(cors_origin: &str) -> tauri::http::Response<Vec<u8>> {
    let mut r = tauri::http::Response::new(Vec::new());
    *r.status_mut() = tauri::http::StatusCode::INTERNAL_SERVER_ERROR;
    if let Ok(v) = HeaderValue::from_str(cors_origin) {
        r.headers_mut()
            .insert(tauri::http::header::ACCESS_CONTROL_ALLOW_ORIGIN, v);
    }
    r.headers_mut().insert(
        tauri::http::header::VARY,
        HeaderValue::from_static("Origin"),
    );
    r
}

fn api_resp_to_http(resp: ApiResponse, cors_origin: &str) -> tauri::http::Response<Vec<u8>> {
    let mut out = tauri::http::Response::new(resp.body);
    *out.status_mut() = tauri::http::StatusCode::from_u16(resp.status)
        .unwrap_or(tauri::http::StatusCode::INTERNAL_SERVER_ERROR);
    let headers = out.headers_mut();
    if !resp.content_type.is_empty()
        && let Ok(v) = HeaderValue::from_str(&resp.content_type)
    {
        headers.insert(tauri::http::header::CONTENT_TYPE, v);
    }
    for (k, v) in resp.headers {
        if let Ok(name) = HeaderName::from_bytes(k.as_bytes())
            && let Ok(val) = HeaderValue::from_str(&v)
        {
            headers.append(name, val);
        }
    }
    if let Ok(v) = HeaderValue::from_str(cors_origin) {
        headers.insert(tauri::http::header::ACCESS_CONTROL_ALLOW_ORIGIN, v);
    }
    headers.insert(
        tauri::http::header::VARY,
        HeaderValue::from_static("Origin"),
    );
    out
}

#[tauri::command]
async fn api_request(
    method: String,
    path: String,
    body: Option<serde_json::Value>,
    webview: tauri::Webview<tauri::Wry>,
    state: tauri::State<'_, DesktopState>,
) -> std::result::Result<ApiInvokeResp, String> {
    verify_main_app_origin(&webview)?;
    let api_method =
        ApiMethod::parse(&method).ok_or_else(|| format!("unsupported HTTP method '{method}'"))?;
    if !path.starts_with("/api/") {
        return Err("invalid API path".to_owned());
    }
    let body_bytes = match body {
        Some(val) => serde_json::to_vec(&val).map_err(|e| format!("serialize body: {e}"))?,
        None => Vec::new(),
    };
    let rt = clone_runtime(&state)?;
    let resp = tauri::async_runtime::spawn_blocking(move || {
        rt.dispatch(ApiRequest {
            method: api_method,
            raw_url: path,
            if_none_match: None,
            body: body_bytes,
        })
    })
    .await
    .map_err(|e| format!("desktop dispatch failed: {e}"))?;
    Ok(api_resp_to_invoke(resp))
}

#[tauri::command]
async fn api_upload(
    req: tauri::ipc::Request<'_>,
    webview: tauri::Webview<tauri::Wry>,
    state: tauri::State<'_, DesktopState>,
) -> std::result::Result<ApiInvokeResp, String> {
    verify_main_app_origin(&webview)?;
    let raw_url = req
        .headers()
        .get("x-mudroom-path")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .ok_or_else(|| "missing x-mudroom-path header".to_owned())?;
    if raw_url != "/api/library/import/upload"
        && !raw_url.starts_with("/api/library/import/upload?")
    {
        return Err("invalid upload path".to_owned());
    }
    let body = match req.body() {
        InvokeBody::Raw(bytes) => {
            if (bytes.len() as u64) > MAX_IMPORT_UPLOAD_BYTES {
                return Ok(ApiInvokeResp {
                    status: 413,
                    body: serde_json::json!({ "error": "uploaded file exceeds 256 MiB limit" }),
                });
            }
            bytes.clone()
        }
        InvokeBody::Json(_) => return Err("expected raw binary upload body".to_owned()),
    };
    let rt = clone_runtime(&state)?;
    let resp = tauri::async_runtime::spawn_blocking(move || {
        rt.dispatch(ApiRequest {
            method: ApiMethod::Post,
            raw_url,
            if_none_match: None,
            body,
        })
    })
    .await
    .map_err(|e| format!("desktop upload failed: {e}"))?;
    Ok(api_resp_to_invoke(resp))
}

#[tauri::command]
async fn pick_import_folder(
    app: tauri::AppHandle,
    webview: tauri::Webview<tauri::Wry>,
) -> std::result::Result<Option<String>, String> {
    verify_main_app_origin(&webview)?;
    let (tx, mut rx) = tauri::async_runtime::channel(1);
    let mut builder = app.dialog().file().set_title("Choose Photo Folder");
    if let Some(win) = app.get_webview_window("main") {
        builder = builder.set_parent(&win);
    }
    builder.pick_folder(move |picked| {
        let out = picked
            .and_then(|fp| fp.into_path().ok())
            .map(|p| p.display().to_string());
        let _ = tx.try_send(out);
    });
    Ok(rx.recv().await.flatten())
}

#[tauri::command]
async fn pick_import_files(
    app: tauri::AppHandle,
    webview: tauri::Webview<tauri::Wry>,
) -> std::result::Result<Vec<String>, String> {
    verify_main_app_origin(&webview)?;
    let (tx, mut rx) = tauri::async_runtime::channel(1);
    let mut builder = app
        .dialog()
        .file()
        .set_title("Choose Photos or Catalog")
        .add_filter("Photos & Catalogs", PICK_FILTER_EXTS);
    if let Some(win) = app.get_webview_window("main") {
        builder = builder.set_parent(&win);
    }
    builder.pick_files(move |picked| {
        let out = picked
            .unwrap_or_default()
            .into_iter()
            .filter_map(|fp| fp.into_path().ok())
            .map(|p| p.display().to_string())
            .collect();
        let _ = tx.try_send(out);
    });
    Ok(rx.recv().await.unwrap_or_default())
}

#[cfg(target_os = "macos")]
fn build_desktop_menu(app: &tauri::App) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{MenuBuilder, SubmenuBuilder};

    let app_menu = SubmenuBuilder::new(app, "Mudroom")
        .about(None)
        .separator()
        .services()
        .separator()
        .hide()
        .hide_others()
        .show_all()
        .separator()
        .quit()
        .build()?;
    let edit_menu = SubmenuBuilder::new(app, "Edit")
        .undo()
        .redo()
        .separator()
        .cut()
        .copy()
        .paste()
        .select_all()
        .build()?;
    let window_menu = SubmenuBuilder::new(app, "Window")
        .minimize()
        .maximize()
        .separator()
        .close_window()
        .build()?;

    MenuBuilder::new(app)
        .items(&[&app_menu, &edit_menu, &window_menu])
        .build()
}

pub fn run_app() -> Result<()> {
    let default_catalog = parse_launch_library_arg(std::env::args());

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .register_asynchronous_uri_scheme_protocol("mud", |ctx, request, responder| {
            let cors_origin = allowed_cors_origin(
                request
                    .headers()
                    .get("origin")
                    .and_then(|v| v.to_str().ok()),
            );
            if ctx.webview_label() != "main" {
                responder.respond(api_resp_to_http(
                    ApiResponse::error(403, "forbidden webview"),
                    cors_origin,
                ));
                return;
            }
            if request.method() == tauri::http::Method::OPTIONS {
                responder.respond(api_resp_to_http(
                    ApiResponse::empty(204)
                        .with_header("Access-Control-Allow-Methods", "GET, OPTIONS")
                        .with_header("Access-Control-Allow-Headers", "If-None-Match"),
                    cors_origin,
                ));
                return;
            }
            if request.method() != tauri::http::Method::GET {
                responder.respond(api_resp_to_http(
                    ApiResponse::error(405, "method not allowed"),
                    cors_origin,
                ));
                return;
            }
            let raw_url = request
                .uri()
                .path_and_query()
                .map_or("/", |pq| pq.as_str())
                .to_owned();
            if !raw_url.starts_with("/api/media/") {
                responder.respond(api_resp_to_http(
                    ApiResponse::error(404, "unknown media endpoint"),
                    cors_origin,
                ));
                return;
            }
            let if_none_match = request
                .headers()
                .get("if-none-match")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let rt = ctx
                .app_handle()
                .try_state::<DesktopState>()
                .and_then(|st| clone_runtime(&st).ok());
            let Some(rt) = rt else {
                responder.respond(api_resp_to_http(
                    ApiResponse::error(503, "desktop runtime unavailable"),
                    cors_origin,
                ));
                return;
            };
            tauri::async_runtime::spawn_blocking(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    rt.dispatch(ApiRequest {
                        method: ApiMethod::Get,
                        raw_url,
                        if_none_match,
                        body: Vec::new(),
                    })
                }));
                match outcome {
                    Ok(resp) => responder.respond(api_resp_to_http(resp, cors_origin)),
                    Err(_) => responder.respond(internal_error_http_response(cors_origin)),
                }
            });
        })
        .invoke_handler(tauri::generate_handler![
            api_request,
            api_upload,
            pick_import_folder,
            pick_import_files,
        ])
        .setup(move |app| {
            let app_handle = app.handle().clone();
            let sink: EventSink = Arc::new(move |json_str| {
                let _ = app_handle.emit_str("mudroom-event", json_str.to_owned());
            });
            let backend = DesktopBackend::start(default_catalog.clone(), Some(sink))?;

            app.manage(DesktopState {
                runtime: Mutex::new(Some(backend.into_runtime())),
            });

            #[cfg(target_os = "macos")]
            {
                let menu = build_desktop_menu(app)?;
                app.set_menu(menu)?;
            }

            WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                .title("Mudroom")
                .inner_size(1280.0, 860.0)
                .min_inner_size(760.0, 560.0)
                .disable_drag_drop_handler()
                .on_navigation(is_app_origin_url)
                .build()?;

            Ok(())
        })
        .build(tauri::generate_context!())
        .context("build Mudroom desktop application")?;

    app.run(|app_handle, event| {
        if let RunEvent::Exit = event
            && let Some(state) = app_handle.try_state::<DesktopState>()
            && let Ok(mut guard) = state.runtime.lock()
        {
            let rt = guard.take();
            drop(guard);
            if let Some(rt) = rt {
                rt.shutdown();
            }
        }
    });

    Ok(())
}
