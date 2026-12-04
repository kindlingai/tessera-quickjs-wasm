//! Prebuilt gzip-compressed QuickJS WebAssembly guest module for Tessera.
//!
//! This crate contains only the compressed `.wasm` blob and build provenance
//! metadata. Consuming it requires no C compiler and pulls zero dependencies.

#![no_std]

mod meta;

/// Gzip-compressed `wasm32-unknown-unknown` QuickJS guest binary.
pub const WASM_GZ: &[u8] = include_bytes!("../blob/quickjs.wasm.gz");

/// Build provenance document embedded in the published crate.
pub const PROVENANCE_JSON: &str = include_str!("../PROVENANCE.json");

pub use meta::{
    ABI_VERSION, CLANG_VERSION, QUICKJS_REV, RQUICKJS_REV, RUSTC_VERSION, SOURCE_REV,
    SWC_TS_FAST_STRIP_VERSION, WASM_GZ_LEN, WASM_GZ_SHA256, WASM_LEN, WASM_SHA256,
};
