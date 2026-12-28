use covalence_cas_client::record;
use covalence_cas_trait::Error as CasError;
use covalence_lib_cid::Cid;
use covalence_lib_error::{BoxError, snafu::Snafu};

/// Why an index could not be read, changed or searched.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The caller's schema, document or query breaks a rule. Nothing was stored.
    #[snafu(display("{reason}"))]
    Input {
        /// The rule.
        reason: &'static str,
    },
    /// The root's manifest is missing or invalid.
    #[snafu(context(false), display("{source}"))]
    Manifest {
        /// The failure to read it.
        source: record::Error,
    },
    /// The store failed, or returned bytes that do not match their CID.
    #[snafu(context(false), display("{source}"))]
    Store {
        /// The store's error.
        source: CasError,
    },
    /// The store has no block for a segment that the root lists.
    #[snafu(display("missing segment {blob}"))]
    Missing {
        /// The segment's CID.
        blob: Cid,
    },
    /// A segment is not a bundle that this version reads.
    #[snafu(display("invalid segment bundle: {reason}"))]
    Bundle {
        /// The check that failed.
        reason: &'static str,
    },
    /// A segment was written in a format that the engine does not read.
    ///
    /// Build the index again from its source.
    #[snafu(display("unknown segment format {found:?}"))]
    Format {
        /// The format that the manifest names.
        found: String,
    },
    /// The search engine failed.
    #[snafu(display("search engine: {source}"))]
    Engine {
        /// The engine's own error.
        source: BoxError,
    },
}

pub(crate) fn input(reason: &'static str) -> Error {
    Error::Input { reason }
}
