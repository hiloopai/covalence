#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

mod compressed;
mod disk;
mod export;
mod hierarchy;
mod native;
mod prefetch;
mod provider;
mod receipt;
mod scope;
mod stream;
mod walk;

/// Eager checked byte concatenation.
pub mod concat;
/// Separate identities for flat files and manifests.
pub mod file;
/// Offline checked copies with optional per-block compression.
pub mod offline;

pub use compressed::BoundedKv;
pub use export::{ExportOptions, ExtractionReport, checked_export};
pub use hierarchy::{DescentStep, Hierarchy, descend_hierarchy};
pub use native::{ExternalError, NativeLinkDispatch, conceal_external};
pub use prefetch::{Prefetch, Prefetched};
pub use provider::{Cache, Evidence, Legacy, Mirrored, Provider, Query, Unchecked, Vouched};
pub use receipt::{CompletenessEvidence, ExportClaimSet, ExportReceipt, RetentionBoundary};
pub use scope::{Authority, Operation, RangeLimits, Scope, View};
pub use stream::{CheckedStream, Complete, IrohOutboard, IrohProof, spool_async};
pub use walk::{BudgetLimit, BudgetUsage, GraphLimits, Walk, WalkLimits};

use std::io;

use covalence_lib_error::snafu::Snafu;

/// Why a scoped storage operation did not succeed.
///
/// A provider miss is `Ok(None)`, not an error or a proof of absence.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The authority denied the operation or its view lease expired.
    #[snafu(display("access denied"))]
    Denied,
    /// The selected root was absent.
    #[snafu(display("selected root absent"))]
    Absent,
    /// A lookup for a referenced block, auxiliary root or entity binding missed.
    #[snafu(display("selection dependency absent"))]
    MissingDependency,
    /// The record profile was refused before schema validation.
    #[snafu(display("unsupported record profile {profile}"))]
    UnsupportedProfile {
        /// The profile tag from the verified record.
        profile: String,
    },
    /// A verified block does not follow its record schema.
    #[snafu(display("malformed record"))]
    MalformedRecord,
    /// A graph budget was exhausted.
    #[snafu(display("graph budget exceeded: {limit:?}"))]
    BudgetExceeded {
        /// The exhausted budget.
        limit: BudgetLimit,
    },
    /// A selector cannot be applied to this record.
    #[snafu(display("invalid hierarchy step"))]
    InvalidStep,
    /// An entity edge was requested at a different cut.
    #[snafu(display("entity edge uses another cut"))]
    WrongCut,
    /// The bytes, name, proof, or framing do not match.
    #[snafu(display("invalid block or evidence"))]
    Corrupt,
    /// An expected object or part of its response was missing.
    #[snafu(display("incomplete response or closure"))]
    Incomplete,
    /// The provider or verifier does not support the requested operation.
    #[snafu(display("unsupported operation"))]
    Unsupported,
    /// The object can exist, but its proof material is unavailable.
    #[snafu(display("range proof unavailable"))]
    ProofUnavailable,
    /// The provider could not accept the work.
    #[snafu(display("provider overloaded"))]
    Overloaded,
    /// A caller-specified work, byte, or item limit was exceeded.
    #[snafu(display("storage operation budget exceeded"))]
    Budget,
    /// The requested interval is not within the authenticated extent.
    #[snafu(display("byte interval out of bounds"))]
    Bounds,
    /// A traversal encountered an active node.
    #[snafu(display("cycle in traversal"))]
    Cycle,
    /// The stream or transport failed.
    #[snafu(context(false), display("{source}"))]
    Io {
        /// The underlying I/O failure.
        source: io::Error,
    },
    /// The underlying block store failed.
    #[snafu(display("{source}"))]
    Backend {
        /// The store failure.
        source: Box<covalence_cas_trait::Error>,
    },
}

impl From<covalence_lib_cid::Error> for Error {
    fn from(error: covalence_lib_cid::Error) -> Self {
        use covalence_lib_cid::Error as CidError;
        match error {
            CidError::Hash { .. } | CidError::Unsupported { .. } => Self::Unsupported,
            _ => Self::Corrupt,
        }
    }
}

impl From<covalence_cas_trait::Error> for Error {
    fn from(error: covalence_cas_trait::Error) -> Self {
        use covalence_cas_trait::Error as LegacyError;
        match error {
            LegacyError::Mismatch => Self::Corrupt,
            LegacyError::Check { source } => (*source).into(),
            LegacyError::Unsupported { .. } => Self::Unsupported,
            LegacyError::Io { source } => Self::Io { source },
            source => Self::Backend {
                source: Box::new(source),
            },
        }
    }
}

impl From<covalence_lib_cid::range::Error> for Error {
    fn from(error: covalence_lib_cid::range::Error) -> Self {
        use covalence_lib_cid::range::Error as RangeError;
        match error {
            RangeError::Bounds => Self::Bounds,
            RangeError::Budget => Self::Budget,
            _ => Self::Corrupt,
        }
    }
}
