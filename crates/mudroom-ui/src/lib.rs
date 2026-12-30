#![forbid(unsafe_code)]
//! Pure-Rust GPU UI (`wgpu` Desktop, Mobile-responsive, and `wasm32` PWA) for Mudroom.

pub mod app;
pub mod theme;
#[cfg(target_arch = "wasm32")]
pub mod web;

pub use app::MudroomApp;
#[cfg(target_arch = "wasm32")]
pub use web::WebHandle;
