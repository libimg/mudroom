#![forbid(unsafe_code)]
//! Pure-Rust GPU UI (`wgpu` Desktop, Mobile-responsive, and `wasm32` PWA) for Mudroom.

pub mod app;
pub mod theme;
#[cfg(target_arch = "wasm32")]
pub mod web;

pub use app::MudroomApp;
#[cfg(target_arch = "wasm32")]
pub use web::WebHandle;

/// Launches the native `wgpu` desktop window backed by `LocalBackend`.
#[cfg(not(target_arch = "wasm32"))]
pub fn run_native() -> eframe::Result {
    run_native_with_route(mudroom_ui_core::RouteBuilderState::default())
}

/// Launches the native `wgpu` desktop window pre-populated with `route`.
#[cfg(not(target_arch = "wasm32"))]
pub fn run_native_with_route(route: mudroom_ui_core::RouteBuilderState) -> eframe::Result {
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
        Box::new(move |cc| {
            Ok(Box::new(MudroomApp::new_with_route(
                &cc.egui_ctx,
                route,
                Box::new(LocalBackend::new()),
            )))
        }),
    )
}
