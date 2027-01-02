use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use mudroom_server::{
    ApiRequest, ApiResponse, EventSink, MudroomRuntime, RuntimeConfig, load_default_config,
};
use mudroom_ui_core::RouteBuilderState;

pub struct DesktopBackend {
    runtime: Option<Arc<MudroomRuntime>>,
}

impl DesktopBackend {
    pub fn start(default_catalog: Option<PathBuf>, event_sink: Option<EventSink>) -> Result<Self> {
        let loaded = load_default_config()?;
        let default_route = RouteBuilderState::from_mudroom_config(&loaded.config);
        let initial_catalog = default_catalog.map(|p| p.display().to_string());

        let runtime = MudroomRuntime::start(RuntimeConfig {
            mudroom_config: loaded.config,
            config_path: loaded.path,
            config_source: loaded.source.as_str().to_owned(),
            default_route,
            default_catalog: initial_catalog,
            is_desktop: true,
            event_sink,
        })?;

        Ok(Self {
            runtime: Some(Arc::new(runtime)),
        })
    }

    pub fn into_runtime(mut self) -> Arc<MudroomRuntime> {
        self.runtime.take().expect("desktop runtime active")
    }

    pub fn dispatch(&self, req: ApiRequest) -> ApiResponse {
        self.runtime
            .as_ref()
            .expect("desktop runtime active")
            .dispatch(req)
    }

    pub fn shutdown(&mut self) {
        if let Some(rt) = self.runtime.take() {
            rt.shutdown();
        }
    }
}

impl Drop for DesktopBackend {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn parse_launch_library_arg<I, S>(args: I) -> Option<PathBuf>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        let s = arg.as_ref();
        if s == "--library" || s == "--lib" || s == "--catalog" {
            if let Some(val) = iter.next() {
                let trimmed = val.as_ref().trim();
                if !trimmed.is_empty() {
                    return Some(PathBuf::from(trimmed));
                }
            }
            return None;
        }
        if let Some(val) = s
            .strip_prefix("--library=")
            .or_else(|| s.strip_prefix("--lib="))
            .or_else(|| s.strip_prefix("--catalog="))
        {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
            return None;
        }
        // Ignore macOS Finder LaunchServices `-psn_*` and other flags.
        if !s.starts_with('-') && !s.trim().is_empty() {
            return Some(PathBuf::from(s.trim()));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Mutex;

    use mudroom_server::ApiMethod;

    #[test]
    fn desktop_parse_launch_library_arg_handles_flags_and_macos_psn() {
        assert_eq!(
            parse_launch_library_arg(["mudroom-desktop", "-psn_0_12345"]),
            None
        );
        assert_eq!(
            parse_launch_library_arg(["mudroom-desktop", "/tmp/my.sqlite"]),
            Some(PathBuf::from("/tmp/my.sqlite"))
        );
        assert_eq!(
            parse_launch_library_arg(["mudroom-desktop", "--library", "/tmp/lib.sqlite"]),
            Some(PathBuf::from("/tmp/lib.sqlite"))
        );
        assert_eq!(
            parse_launch_library_arg(["mudroom-desktop", "--lib=/tmp/lib2.sqlite"]),
            Some(PathBuf::from("/tmp/lib2.sqlite"))
        );
    }

    #[test]
    fn desktop_backend_dispatches_in_process_without_http_server_and_emits_events() {
        let tmp = tempfile::TempDir::new().unwrap();
        let lib_path = tmp.path().join("desktop.sqlite");
        let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let events_sink = Arc::clone(&events);

        let mut backend = DesktopBackend::start(
            None,
            Some(Arc::new(move |json| {
                events_sink
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(json.to_owned());
            })),
        )
        .unwrap();

        let caps = backend.dispatch(ApiRequest {
            method: ApiMethod::Get,
            raw_url: "/api/capabilities".to_owned(),
            if_none_match: None,
            body: Vec::new(),
        });
        assert_eq!(caps.status, 200);
        let caps_json: serde_json::Value = serde_json::from_slice(&caps.body).unwrap();
        assert_eq!(caps_json["platform"], "desktop");
        assert_eq!(caps_json["capabilities"]["has_directory_picker"], true);
        assert!(caps_json.get("auth_required").is_none());

        // Non-API path returns 404 without opening any TCP server.
        let not_found = backend.dispatch(ApiRequest {
            method: ApiMethod::Get,
            raw_url: "/not-an-api".to_owned(),
            if_none_match: None,
            body: Vec::new(),
        });
        assert_eq!(not_found.status, 404);

        // Initialize library, upload PNG in-process, search, and render thumbnail via media endpoint.
        let init_resp = backend.dispatch(ApiRequest {
            method: ApiMethod::Post,
            raw_url: "/api/library/init".to_owned(),
            if_none_match: None,
            body: serde_json::to_vec(&serde_json::json!({ "path": lib_path })).unwrap(),
        });
        assert_eq!(init_resp.status, 200);
        assert!(
            events
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.contains("LibraryUpdated")),
            "expected LibraryUpdated on desktop event sink"
        );

        let mut rgba = vec![0u8; 16 * 16 * 4];
        for px in rgba.as_chunks_mut::<4>().0 {
            px[0] = 60;
            px[1] = 120;
            px[2] = 200;
            px[3] = 255;
        }
        let png =
            mudroom_ui_core::encode_rgba8_to_png_with_icc(16, 16, &rgba, false, None).unwrap();

        let up = backend.dispatch(ApiRequest {
            method: ApiMethod::Post,
            raw_url: "/api/library/import/upload?batch_id=desk1&rel_path=img.png".to_owned(),
            if_none_match: None,
            body: png,
        });
        assert_eq!(up.status, 200);

        let fin = backend.dispatch(ApiRequest {
            method: ApiMethod::Post,
            raw_url: "/api/library/import/upload?batch_id=desk1&finalize=1".to_owned(),
            if_none_match: None,
            body: b"{}".to_vec(),
        });
        assert_eq!(fin.status, 200);

        let search = backend.dispatch(ApiRequest {
            method: ApiMethod::Post,
            raw_url: "/api/catalog/search".to_owned(),
            if_none_match: None,
            body: serde_json::to_vec(&serde_json::json!({
                "catalog_path": lib_path,
                "query": "",
                "limit": 10
            }))
            .unwrap(),
        });
        assert_eq!(search.status, 200);
        let search_json: serde_json::Value = serde_json::from_slice(&search.body).unwrap();
        let asset_id = search_json["hits"][0]["asset_id"]
            .as_str()
            .expect("ingested asset_id")
            .to_owned();

        let thumb = backend.dispatch(ApiRequest {
            method: ApiMethod::Get,
            raw_url: format!("/api/media/thumb/{asset_id}"),
            if_none_match: None,
            body: Vec::new(),
        });
        assert_eq!(thumb.status, 200);
        assert!(thumb.content_type.starts_with("image/"));
        assert!(!thumb.body.is_empty());

        // Non-existent catalog path returns clean 400 JSON error.
        let missing_path = tmp.path().join("does-not-exist/lib.sqlite");
        let err_resp = backend.dispatch(ApiRequest {
            method: ApiMethod::Post,
            raw_url: "/api/library/open".to_owned(),
            if_none_match: None,
            body: serde_json::to_vec(&serde_json::json!({ "path": missing_path })).unwrap(),
        });
        assert_eq!(err_resp.status, 400);

        // Traversal rel_path in upload is rejected with 400.
        let bad_rel = backend.dispatch(ApiRequest {
            method: ApiMethod::Post,
            raw_url: "/api/library/import/upload?batch_id=desk1&rel_path=../escape.png".to_owned(),
            if_none_match: None,
            body: b"123".to_vec(),
        });
        assert_eq!(bad_rel.status, 400);

        // Verify shared web/ bundle referenced by tauri.conf.json frontendDist exists and
        // bridge.js / app.js / app.rs match flat api_request & mud:// CORS contract.
        let web_dir = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../web"));
        assert!(
            fs::canonicalize(&web_dir)
                .unwrap()
                .join("index.html")
                .is_file()
        );
        let bridge_js = fs::read_to_string(web_dir.join("src/bridge.js")).unwrap();
        assert!(bridge_js.contains("tryTauriInvoke('api_request', {"));
        assert!(bridge_js.contains("mud://localhost"));
        assert!(bridge_js.contains("plugin:event|listen"));
        let index_html = fs::read_to_string(web_dir.join("index.html")).unwrap();
        assert!(!index_html.contains("sw.js"));
        assert!(!index_html.contains("manifest.webmanifest"));
        assert!(!index_html.contains("auth-overlay"));
        let app_rs =
            fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/app.rs")).unwrap();
        assert!(app_rs.contains("ACCESS_CONTROL_ALLOW_ORIGIN"));
        assert!(app_rs.contains("disable_drag_drop_handler()"));

        backend.shutdown();
    }

    #[test]
    fn desktop_upload_rejects_empty_body_and_exports_upload_cap() {
        let tmp = tempfile::TempDir::new().unwrap();
        let lib_path = tmp.path().join("cap.sqlite");
        let backend = DesktopBackend::start(None, None).unwrap();
        let init_resp = backend.dispatch(ApiRequest {
            method: ApiMethod::Post,
            raw_url: "/api/library/init".to_owned(),
            if_none_match: None,
            body: serde_json::to_vec(&serde_json::json!({ "path": lib_path })).unwrap(),
        });
        assert_eq!(init_resp.status, 200);
        assert_eq!(mudroom_server::MAX_IMPORT_UPLOAD_BYTES, 256 * 1024 * 1024);

        let empty = backend.dispatch(ApiRequest {
            method: ApiMethod::Post,
            raw_url: "/api/library/import/upload?batch_id=b0&rel_path=empty.png".to_owned(),
            if_none_match: None,
            body: Vec::new(),
        });
        assert_eq!(empty.status, 400);
    }
}
