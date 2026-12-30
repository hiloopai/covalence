#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

#[cfg(feature = "wasm-encoder")]
pub use wasm_encoder;
#[cfg(feature = "wasmparser")]
pub use wasmparser;
#[cfg(all(feature = "wasmtime", not(target_arch = "wasm32")))]
pub use wasmtime;
#[cfg(feature = "wit-component")]
pub use wit_component;
#[cfg(feature = "wit-parser")]
pub use wit_parser;

#[cfg(feature = "profile")]
mod error;
#[cfg(feature = "profile")]
mod profile;
#[cfg(feature = "profile")]
pub use {
    error::Error,
    profile::{Limits, Profile},
};

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
mod exchange;
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
mod native;
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
pub use native::{Artifact, Budget, CompiledModule, WasmRuntime, engine_config};
