#![forbid(unsafe_code)]
//! Pure-Rust `wasm32`-clean view-model, 0 ms live plan preview, doctor status,
//! and non-blocking backend abstraction for the Mudroom Transport UI.

pub mod backend;
pub mod catalog;
pub mod doctor;
pub mod layout;
#[cfg(not(target_arch = "wasm32"))]
pub mod local_backend;
pub mod media;
pub mod plan;
pub mod remote_backend;
pub mod state;

pub use backend::*;
pub use catalog::*;
pub use doctor::*;
pub use layout::*;
#[cfg(not(target_arch = "wasm32"))]
pub use local_backend::*;
pub use media::*;
pub use plan::*;
pub use remote_backend::*;
pub use state::*;
