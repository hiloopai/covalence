#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_error::snafu::Snafu;

mod authority;
mod bridge;
mod check;
pub mod kernel;
mod milawa;
mod promote;
mod records;

pub use authority::{Authority, Claim, Collected, Durability, Head, Receipt, closure};
pub use bridge::ArchiveProver;
pub use check::{Outcome, Replay, check, pin, replay};
pub use milawa::{
    EpochCertificate, EpochPromotion, EpochRefusal, MILAWA_ABI, MILAWA_KERNEL, MILAWA_SEMANTICS,
    certify_milawa_epoch, promote_milawa_epoch,
};
pub use promote::{Certified, Promotion, certify, promote};
pub use records::{
    ABI, Certificate, Checker, Dependencies, KERNEL, Proof, Request, Resolution, SCHEMA, SEMANTICS,
    Text, Theory, Upgrade, Verdict, put_text,
};

/// Failures that prevent a check, a replay or an authority operation.
///
/// Missing inputs to a check are an [`Outcome`], not an error.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// A store read or write failed.
    #[snafu(context(false), display("{source}"))]
    Store {
        /// The store failure.
        source: covalence_cas_trait::Error,
    },
    /// A scoped archive operation failed.
    #[snafu(display("checked archive: {source}"))]
    Archive {
        /// The scoped archive failure.
        source: covalence_cas_checked::Error,
    },
    /// A commit header or object-index state is invalid.
    #[snafu(context(false), display("{source}"))]
    Index {
        /// The object-index failure.
        source: covalence_cas_object_index::Error,
    },
    /// A record could not be encoded or decoded.
    #[snafu(context(false), display("{source}"))]
    Codec {
        /// The DASL failure.
        source: covalence_lib_dasl::Error,
    },
    /// A block's links could not be read, or a closure copy failed.
    #[snafu(context(false), display("{source}"))]
    Closure {
        /// The closure failure.
        source: covalence_cas_vfs::Error,
    },
    /// The authority's SQLite tables failed.
    #[snafu(context(false), display("{source}"))]
    Sqlite {
        /// The SQLite failure.
        source: covalence_lib_sqlite::Error,
    },
    /// A file operation on the authority's directory failed.
    #[snafu(context(false), display("{source}"))]
    Io {
        /// The I/O failure.
        source: std::io::Error,
    },
    /// A store returned bytes that do not hash to the requested CID.
    #[snafu(display("block {cid} does not match its CID"))]
    Corrupt {
        /// The requested CID.
        cid: Cid<Bdasl>,
    },
    /// A record does not follow its profile.
    #[snafu(display("invalid record: {reason}"))]
    Invalid {
        /// The rule broken.
        reason: &'static str,
    },
    /// A request's pins disagree with its manifest, theory or commit.
    #[snafu(display("request does not match its inputs: {what}"))]
    Mismatch {
        /// Which pin disagrees.
        what: &'static str,
    },
    /// Blocks an operation needs are unavailable.
    #[snafu(display("{} blocks are missing", blocks.len()))]
    Missing {
        /// The unavailable blocks.
        blocks: Vec<Cid<Bdasl>>,
    },
    /// The checker manifest names a kernel, format or semantics this crate lacks.
    #[snafu(display("unsupported checker {code}"))]
    Unsupported {
        /// The manifest's code identity.
        code: String,
    },
    /// A conditional ref update or claim lost to another writer.
    #[snafu(display("{name} is at generation {current}, not {expected}"))]
    Stale {
        /// The ref or claim name.
        name: String,
        /// The generation the caller observed.
        expected: u64,
        /// The current generation.
        current: u64,
    },
    /// The ref is a checker ref, which only a certified promotion moves.
    #[snafu(display("ref {name} is a checker ref: only a certified promotion moves it"))]
    Protected {
        /// The ref name.
        name: String,
    },
    /// The claim name already retains another root.
    #[snafu(display("claim {name} retains another root"))]
    Claimed {
        /// The claim name.
        name: String,
    },
    /// The domain is unknown or already closed.
    #[snafu(display("domain {domain} is not open"))]
    Closed {
        /// The domain.
        domain: u64,
    },
    /// The store is in use, so it cannot be checkpointed or collected.
    #[snafu(display("the block store is busy"))]
    Busy,
    /// The authority's path no longer reaches the store it opened.
    ///
    /// The path now names another directory or none (the directory was
    /// moved, replaced or swapped for a symlink), or the block store file in
    /// it was replaced. Retaining and collecting check this before their
    /// commit points, so this error leaves the store, refs, domains and claims
    /// unchanged; [`Authority::retain`] may leave an unreferenced receipt
    /// block. SQLite opens files by path, so a check after an open can only
    /// see that the path changed meanwhile. SQLite may then have opened an
    /// existing database where the path led; it never creates one there.
    #[snafu(display("{} no longer holds the store this authority opened", path.display()))]
    Displaced {
        /// The directory's absolute path, as resolved at open.
        path: std::path::PathBuf,
    },
    /// A collection replaced the block store, then a later step failed.
    ///
    /// The new store, holding exactly the live closures, is in place: a fresh
    /// [`Authority::open`] reads it. The failed step was the directory sync,
    /// so the rename may not survive a crash (either store is complete), or
    /// reopening the store. This authority now fails with [`Error::Failed`]:
    /// drop it and open the directory again.
    #[snafu(display("the collection committed, then failed: {source}"))]
    Committed {
        /// What the collection kept.
        collected: Collected,
        /// The failure after the swap.
        source: Box<Error>,
    },
    /// This authority cannot reach its block store any more: drop it and open
    /// the directory again.
    ///
    /// [`Authority::collect`] answers it when it refused a collection under
    /// the lock and then could not reopen the store: nothing changed. After
    /// that, or after [`Error::Committed`], every later operation except
    /// [`Authority::head`] and [`Authority::claim`] answers it.
    #[snafu(display("the authority failed: open its directory again"))]
    Failed,
}
