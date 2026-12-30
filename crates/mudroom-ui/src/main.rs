#![forbid(unsafe_code)]

#[cfg(not(target_arch = "wasm32"))]
fn main() -> eframe::Result {
    mudroom_ui::run_native()
}

#[cfg(target_arch = "wasm32")]
fn main() {}
