#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

mod arena;
mod artifact;
mod indexes;
mod model;
mod validation;
mod wire;

pub use arena::*;
pub use artifact::*;
pub use covalence_cas_object_index::{
    DomainId, ObjectId,
    citation::{AtCutCitation, EntityRef},
};
pub use indexes::{IndexKind, verify_indexes};
pub use model::*;
pub use validation::{normalize_arxiv, normalize_doi, normalize_isbn, parse_inline_refs};

use covalence_lib_error::snafu::Snafu;

/// A failure to read, validate, or write arena data.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
pub enum Error {
    /// A record or reference violates the arena profile.
    #[snafu(display("invalid arena data: {reason}"))]
    Invalid {
        /// The violated rule.
        reason: &'static str,
    },
    /// An underlying store, codec, or index operation failed.
    #[snafu(display("{operation}: {source}"))]
    Operation {
        /// The failed operation.
        operation: &'static str,
        /// The underlying failure.
        source: covalence_lib_error::BoxError,
    },
}

fn invalid(reason: &'static str) -> Error {
    Error::Invalid { reason }
}

trait Operation<T> {
    fn context(self, operation: &'static str) -> Result<T, Error>;
}

impl<T, E: std::error::Error + Send + Sync + 'static> Operation<T> for Result<T, E> {
    fn context(self, operation: &'static str) -> Result<T, Error> {
        self.map_err(|source| Error::Operation {
            operation,
            source: Box::new(source),
        })
    }
}
