#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

mod module;
mod term;
pub use module::{Declaration, DeclarationKind, Module, Parameter};
pub use term::{Name, Natural, Sort, Term};

/// An invalid value in the source-construction IR.
#[derive(Debug, PartialEq, Eq, covalence_lib_error::snafu::Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
pub enum Error {
    /// A global name or one of its components is empty.
    #[snafu(display("a name must have at least one nonempty component"))]
    EmptyName,
    /// A natural literal is not a canonical unsigned decimal string.
    #[snafu(display("expected a canonical unsigned decimal literal"))]
    InvalidNatural,
}

/// A replaceable consumer of a structured source module.
///
/// Rendering does not check the module's types or prove its declarations.
pub trait Backend {
    /// The artifact produced by this implementation.
    type Output;
    /// A target-specific unsupported construct or emission failure.
    type Error;
    /// Produce an artifact without modifying the supplied module.
    fn emit(&self, module: &Module) -> Result<Self::Output, Self::Error>;
}
