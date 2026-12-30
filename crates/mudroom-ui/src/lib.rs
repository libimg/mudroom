#![forbid(unsafe_code)]
//! Pure-Rust GPU UI (`wgpu` Desktop, Mobile-responsive, and `wasm32` PWA) for Mudroom.

pub mod app;
pub mod catalog_panel;
pub mod theme;
#[cfg(target_arch = "wasm32")]
pub mod web;

pub use app::MudroomApp;
#[cfg(target_arch = "wasm32")]
pub use web::WebHandle;

/// Launches the native `wgpu` desktop window backed by `LocalBackend`.
#[cfg(not(target_arch = "wasm32"))]
pub fn run_native() -> eframe::Result {
    run_native_with_route_and_catalog(mudroom_ui_core::RouteBuilderState::default(), None)
}

/// Launches the native `wgpu` desktop window pre-populated with `route`.
#[cfg(not(target_arch = "wasm32"))]
pub fn run_native_with_route(route: mudroom_ui_core::RouteBuilderState) -> eframe::Result {
    run_native_with_route_and_catalog(route, None)
}

/// Launches the native `wgpu` desktop window pre-populated with `route` and optional `catalog_path`.
#[cfg(not(target_arch = "wasm32"))]
pub fn run_native_with_route_and_catalog(
    route: mudroom_ui_core::RouteBuilderState,
    catalog_path: Option<String>,
) -> eframe::Result {
    use mudroom_ui_core::LocalBackend;

    let native_options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1240.0, 820.0])
            .with_min_inner_size([360.0, 600.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Mudroom",
        native_options,
        Box::new(move |cc| {
            let backend = LocalBackend::new().with_configs(route.cloud.clone(), route.nas.clone());
            Ok(Box::new(MudroomApp::new_with_route_and_catalog(
                &cc.egui_ctx,
                route,
                catalog_path,
                Box::new(backend),
            )))
        }),
    )
}
