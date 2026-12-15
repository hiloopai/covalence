#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

use serde_json::Value;

/// A malformed, unsupported, or over-budget export.
#[derive(Debug, covalence_lib_error::snafu::Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[snafu(display("Lean export: {message}"))]
pub struct Error {
    /// The reason the export was rejected.
    pub message: String,
}
fn bad(message: impl Into<String>) -> Error {
    Error {
        message: message.into(),
    }
}
/// Limits applied before and during decoding.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Maximum encoded input length.
    pub bytes: usize,
    /// Maximum length of one NDJSON line.
    pub line_bytes: usize,
    /// Maximum number of events, including metadata.
    pub events: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            bytes: 256 * 1024 * 1024,
            line_bytes: 16 * 1024 * 1024,
            events: 4_000_000,
        }
    }
}
/// The table an event reference addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Domain {
    /// Hierarchical Lean names, with anonymous name at index zero.
    Name,
    /// Universe levels, with zero level at index zero.
    Level,
    /// Kernel expressions.
    Expr,
}
impl Domain {
    fn index(self) -> usize {
        match self {
            Self::Name => 0,
            Self::Level => 1,
            Self::Expr => 2,
        }
    }
}
/// A JSON event with its table references exposed independently of transport.
#[derive(Clone, Debug)]
pub struct Event {
    value: Value,
    refs: Vec<(String, Domain)>,
    defines: Option<(Domain, u64)>,
}
impl Event {
    /// Return the event's JSON representation.
    pub fn json(&self) -> &Value {
        &self.value
    }
    /// Return JSON pointers and domains of references in this event.
    pub fn references(&self) -> &[(String, Domain)] {
        &self.refs
    }
    /// Return the table entry introduced by this event, if any.
    pub fn definition(&self) -> Option<(Domain, u64)> {
        self.defines
    }
}
/// A structurally validated 3.1.0 export; this does not establish type correctness.
#[derive(Clone, Debug)]
pub struct Export {
    events: Vec<Event>,
}

#[cfg(feature = "cas")]
mod cas;
mod dag;
mod dependencies;
mod ndjson;
#[cfg(feature = "cas")]
pub use cas::StoreError;
pub use dag::Dag;
pub use dependencies::Dependencies;
