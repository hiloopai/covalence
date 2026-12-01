#![doc = include_str!("../README.md")]
#![deny(missing_docs)]
mod ast;
mod lower;
mod parse;
pub use ast::{Arithmetic, Comparison, Contract, Expr, Formula, Logic};
pub use covalence_proof_ir::Natural;
pub use lower::{lower, lower_conjunction, lower_expr, lower_formula};

/// The supported assertion source languages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Syntax {
    /// The supported mathematical-integer ACSL fragment.
    Acsl,
    /// The supported mathematical-integer CN fragment.
    Cn,
}
/// Whether the input is one assertion or a sequence of contract clauses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Exactly one standalone assertion.
    Assertion,
    /// A nonempty sequence of requires and ensures clauses.
    Contract,
}
/// An unsupported source input or invalid contract shape.
#[derive(Debug, covalence_lib_error::snafu::Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[snafu(display("assertion input: {message}"))]
pub struct Error {
    /// The reason parsing or lowering was rejected.
    pub message: String,
}
/// Parse the supported fragment without generating target source.
pub fn parse(source: &str, syntax: Syntax, mode: Mode) -> Result<Contract, Error> {
    parse::parse_impl(source, syntax == Syntax::Cn, mode == Mode::Contract)
        .map_err(|message| Error { message })
}
#[cfg(test)]
mod tests;
