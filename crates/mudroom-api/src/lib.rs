#![forbid(unsafe_code)]
//! Canonical Mudroom Minimal Foundation Host API spec, codegen, and Rust-JS parity gate.

pub mod codegen;
pub mod generated;
#[cfg(feature = "parity")]
pub mod js_conformance;
#[cfg(feature = "parity")]
pub mod mock;
#[cfg(feature = "parity")]
pub mod parity;
pub mod spec;
