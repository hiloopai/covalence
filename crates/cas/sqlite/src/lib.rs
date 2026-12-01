#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

mod fossil;
mod fossil_format;
mod simple;

pub use fossil::{FossilCas, FossilError};
pub use simple::{BatchLimit, Sha256Policy, SimpleSqliteCas, UnknownHashes, UnknownStorage};

/// The original uncompressed SQLite store.
pub type SqliteCas = SimpleSqliteCas;
