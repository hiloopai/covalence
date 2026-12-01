#![doc = include_str!("../README.md")]
#![deny(missing_docs)]
//! `hscore-lean`: Haskell Core to idiomatic Lean, with an optional proved relation to
//! the deep Core semantics (#2451).
//!
//! Pipeline: [`ast::Module::from_json`] → [`profile::check`] → [`emit::module`].

pub mod ast;
pub mod emit;
pub mod mangle;
pub mod profile;
