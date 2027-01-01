#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

mod lthash;
mod names;
mod repo;
mod snapshot;

use covalence_lib_error::snafu::Snafu;

pub use covalence_cas_client::record::Link;
pub use lthash::{InvalidState, LtHash};
pub use names::{InvalidName, RecordPath, SpaceRef, SpaceUri, next_tid};
pub use proto_blue_syntax::{AtUri, Datetime, Did, Nsid, RecordKey, Tid};
pub use repo::{Applied, MAX_RECORD_BYTES, Repo, Swap, Write};
pub use snapshot::{Commit, RepoOp, Snapshot};

/// Why a repository could not be read or changed.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// A record or the repository is not in the state that a write expects.
    /// Nothing changed.
    #[snafu(display(
        "{} {}",
        path.as_ref().map_or("the repository".into(), ToString::to_string),
        current.map_or("does not exist".into(), |cid| format!("is at {cid}")),
    ))]
    Conflict {
        /// The record, or `None` if it was the repository's commit.
        path: Option<RecordPath>,
        /// The CID that the write found there, if any.
        current: Option<Link>,
    },
    /// A record path appears twice in a snapshot or a batch of writes.
    #[snafu(display("duplicate record path {path}"))]
    Duplicate {
        /// The record.
        path: RecordPath,
    },
    /// A record's content cannot be stored at its path.
    #[snafu(display("invalid record {path}: {reason}"))]
    Record {
        /// Where the record was to be stored.
        path: RecordPath,
        /// The rule it breaks.
        reason: String,
    },
    /// The commit is of another space or repository.
    #[snafu(display("commit {commit} is of another repository"))]
    Foreign {
        /// The commit's CID.
        commit: Link,
    },
    /// The commit's record map is not one that this crate writes.
    #[snafu(display("malformed commit {commit}: {reason}"))]
    Malformed {
        /// The commit's CID.
        commit: Link,
        /// What is wrong.
        reason: &'static str,
    },
    /// No later revision fits in a TID.
    #[snafu(display("no later revision fits in a TID"))]
    Rev,
    /// A commit or record block is missing or invalid, or could not be read.
    #[snafu(context(false), display("{source}"))]
    Block {
        /// The failure.
        source: covalence_cas_client::record::Error,
    },
    /// The record map could not be read or written.
    #[snafu(context(false), display("{source}"))]
    Map {
        /// The failure.
        source: covalence_cas_prolly::Error,
    },
    /// The repository's name could not be read or moved.
    ///
    /// After [`Backend`](covalence_cas_refs::Error::Backend) a write may have
    /// been applied: read the repository again.
    #[snafu(context(false), display("{source}"))]
    Ref {
        /// The failure.
        source: covalence_cas_refs::Error,
    },
    /// The store failed.
    #[snafu(context(false), display("{source}"))]
    Store {
        /// The failure.
        source: covalence_cas_trait::Error,
    },
}
