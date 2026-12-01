#![doc = include_str!("../README.md")]
#![deny(missing_docs)]
use covalence_lean_export::Export;
use serde::{Deserialize, Serialize};
use std::time::Duration;

mod axioms;
pub use axioms::{AllowedAxiom, AxiomError};

/// The trust policy supplied to a checker.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Policy {
    /// Axioms approved by the caller, including their declaration closures.
    pub allowed_axioms: Vec<AllowedAxiom>,
    /// Permit nanoda's natural-number reduction extension.
    pub nat_extension: bool,
    /// Permit nanoda's string-literal reduction extension.
    pub string_extension: bool,
}
/// An explicitly identified checker implementation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendIdentity {
    /// Implementation name.
    pub name: String,
    /// Caller-supplied executable or implementation digest.
    pub digest: String,
}
/// The outcome of a complete backend invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The backend completed checking under the supplied policy.
    Accepted,
    /// The request failed axiom preflight or the backend reported a proof rejection.
    Rejected(String),
    /// The backend does not support this request.
    Declined(String),
    /// An execution, decoding, or unclassified backend failure occurred.
    Failed(String),
    /// The invocation exceeded its wall-clock budget.
    TimedOut,
}
/// The explicit request passed to an implementation-independent checker.
pub struct Request<'a> {
    /// The ordered export, including all required declarations.
    pub export: &'a Export,
    /// The axiom and reduction-extension policy.
    pub policy: &'a Policy,
    /// Wall-clock budget for this invocation.
    pub timeout: Duration,
}
/// A backend seam independent of NDJSON files and future DAG transports.
pub trait Checker {
    /// Return the implementation identity bound into any check receipt.
    fn identity(&self) -> &BackendIdentity;
    /// Check the request without conflating execution failure with rejection.
    fn check(&self, request: Request<'_>) -> Outcome;
}

#[cfg(feature = "nanoda")]
mod nanoda;
/// Run the nanoda executable in a supervised child process.
#[cfg(feature = "nanoda")]
pub use nanoda::Nanoda;
