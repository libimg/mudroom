use wasm_bindgen::prelude::*;

use mudroom_ui_core::RemoteHttpBackend;

use crate::MudroomApp;

/// Browser/PWA handle exposed to JavaScript for mounting Mudroom UI onto a WebGPU/WebGL2 canvas.
#[derive(Clone)]
#[wasm_bindgen]
pub struct WebHandle {
    runner: eframe::WebRunner,
}

impl Default for WebHandle {
    fn default() -> Self {
        Self::new()
    }
}

#[wasm_bindgen]
impl WebHandle {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self {
            runner: eframe::WebRunner::new(),
        }
    }

    /// Mounts Mudroom UI onto the target `<canvas>` element using WebGPU with WebGL2 fallback,
    /// connected to the host `mudroom ui --web` HTTP/SSE backend on the same origin.
    #[wasm_bindgen]
    pub async fn start(&self, canvas: web_sys::HtmlCanvasElement) -> Result<(), JsValue> {
        let web_options = eframe::WebOptions::default();
        self.runner
            .start(
                canvas,
                web_options,
                Box::new(|cc| {
                    Ok(Box::new(MudroomApp::new_with_ctx(
                        &cc.egui_ctx,
                        Box::new(RemoteHttpBackend::same_origin()),
                    )))
                }),
            )
            .await
    }

    #[wasm_bindgen]
    pub fn destroy(&self) {
        self.runner.destroy();
    }

    #[wasm_bindgen]
    pub fn has_panicked(&self) -> bool {
        self.runner.has_panicked()
    }
}
