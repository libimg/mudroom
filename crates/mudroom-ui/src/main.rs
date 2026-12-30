#![forbid(unsafe_code)]

#[cfg(not(target_arch = "wasm32"))]
fn main() -> eframe::Result {
    use mudroom_ui::MudroomApp;
    use mudroom_ui_core::LocalBackend;

    let native_options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1240.0, 820.0])
            .with_min_inner_size([360.0, 600.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Mudroom Transport",
        native_options,
        Box::new(|cc| {
            Ok(Box::new(MudroomApp::new_with_ctx(
                &cc.egui_ctx,
                Box::new(LocalBackend::new()),
            )))
        }),
    )
}

#[cfg(target_arch = "wasm32")]
fn main() {}
