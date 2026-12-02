//! Stateless LCF inference over immutable, checked types and terms.
//!
//! [`Thm`] is opaque: syntax, stored bytes and [`Sequent`] values cannot mint
//! one. Pure inference accepts only checked [`Tm`] and already derived theorems.
//! A CAS is supplied per call only at decoding and definition boundaries.

pub mod foundation;
mod judgment;
mod subtype;
mod syntax;
mod theorem;
mod typedef;
mod wire;

pub use covalence_lib_cid::Cid;
pub use covalence_lib_dasl::Value;
pub use covalence_lib_num::Nat;
pub use judgment::JudgmentLimits;
pub use subtype::{SubtypeDefinition, define_subtype};
pub use syntax::{
    BOOL, ConstantCache, DecodeLimits, FALSE, ListOp, NAT, TRUE, Tm, TmKind, Ty, TyKind, TypeOp,
    Var,
};
pub use theorem::{Definition, ReductionLimits, Sequent, Thm, define};
pub use typedef::{TypeDefinition, new_basic_type_definition};
pub use wire::{intern, read, read_with_limit};

use covalence_lib_error::snafu::Snafu;

/// Errors from the untrusted store, CID layer and DASL layer.
pub type CasError = covalence_cas_trait::Error;
/// CID authentication or representation errors.
pub type CidError = covalence_lib_cid::Error;
/// Canonical data encoding errors.
pub type DaslError = covalence_lib_dasl::Error;

/// Typed syntax, storage and inference failures.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
pub enum Error {
    /// Invalid data encoding.
    #[snafu(display("invalid kernel data: {source}"), context(false))]
    Data { source: DaslError },
    /// Invalid authenticated content identifier.
    #[snafu(display("invalid kernel CID: {source}"), context(false))]
    Cid { source: CidError },
    /// Storage failure.
    #[snafu(display("kernel storage failed: {source}"), context(false))]
    Cas { source: CasError },
    /// Referenced content is absent.
    #[snafu(display("missing kernel block {cid}"))]
    Missing { cid: Cid },
    /// A checked side condition failed.
    #[snafu(display("invalid kernel inference: {message}"))]
    Invalid { message: String },
    /// Work exceeds the execution profile, not a logical side condition.
    #[snafu(display("kernel computation exceeds its execution limit"))]
    Limit,
    /// Recursive certificate replay exceeds its bounded execution profile.
    #[snafu(display("kernel proof exceeds the replay depth limit"))]
    Depth,
}

/// Kernel operation result.
pub type Result<T> = std::result::Result<T, Error>;

pub(crate) fn invalid(message: impl Into<String>) -> Error {
    Error::Invalid {
        message: message.into(),
    }
}

pub(crate) fn require(condition: bool, message: impl Into<String>) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(invalid(message))
    }
}
