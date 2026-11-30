#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

pub mod closure;
mod delta;
mod entry;
pub mod file;
#[cfg(feature = "fixture")]
pub mod fixture;
#[cfg(unix)]
pub mod host;
mod path;
mod profile;
pub mod project;
mod rewrite;
mod times;
mod tree;

use covalence_cas_prolly as prolly;
use covalence_lib_cid::{Bdasl, Blake3, Cid};
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::Snafu;

pub use delta::{
    Changes, Delta, Edit, Edits, apply, changes, compose, compose_limited, diff, diff_limited,
};
pub use entry::{Content, Entry, FileLink, MAX_TARGET, ManifestCid};
pub use path::{MAX_NAME, Path, is_name};
pub use profile::Profile;
pub use times::{InodeMetadata, InodeTimes, Timestamp};
pub use tree::{Tree, Walk};

/// Why a change map is not the canonical one for its basis; see
/// [`Error::InvalidDelta`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Invalid {
    /// An edit lies under a path that another edit replaces or removes.
    EditBelowEdit,
    /// A parent of the edited path is absent from the basis.
    MissingParent,
    /// A parent of the edited path is not a directory in the basis.
    ParentNotDirectory,
    /// The edit removes a path the basis lacks.
    RemoveAbsent,
    /// The edit sets the entry the basis already has.
    SetEqual,
    /// The edit replaces a directory with a directory, where the changes
    /// under it should be listed instead.
    SetDirectoryOverDirectory,
}

/// Errors from reading, building and replaying trees, files and deltas.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu), visibility(pub(crate)))]
#[non_exhaustive]
pub enum Error {
    /// The store failed, or a block's bytes do not hash to its CID.
    #[snafu(context(false), display("{source}"))]
    Cas {
        /// The store's error.
        source: covalence_cas_trait::Error,
    },
    /// A directory or change map failed as a Prolly map: a node is missing,
    /// or is not a canonical node where it was found.
    #[snafu(context(false), display("{source}"))]
    Map {
        /// The map's error.
        source: prolly::Error,
    },
    /// The store has no block `cid`.
    #[snafu(display("{cid} not found"))]
    Missing {
        /// The block's CID.
        cid: Cid<Bdasl>,
    },
    /// The supplied bytes do not hash to the block's CID.
    #[snafu(display("block bytes do not hash to {cid}"))]
    HashMismatch {
        /// The expected block CID.
        cid: Cid<Bdasl>,
    },
    /// Block `cid` is not what the format requires where it was found.
    #[snafu(display("{cid} is malformed: {reason}"))]
    Malformed {
        /// The block's CID.
        cid: Cid<Bdasl>,
        /// What is wrong.
        reason: &'static str,
    },
    /// A record or profile ID this crate does not read. Unlike
    /// [`Error::Malformed`], the data may be valid under another format.
    #[snafu(display("unsupported {what}: {found}"))]
    Unsupported {
        /// What was not recognised: `"record type"` or `"profile"`.
        what: &'static str,
        /// The record's `$type`, or the profile ID.
        found: String,
    },
    /// The parameters are outside what a profile allows.
    #[snafu(display("no profile has {chunk_bits} chunk bits and {fanout_bits} fan-out bits"))]
    Parameters {
        /// The base-2 logarithm of the chunk size.
        chunk_bits: u8,
        /// The base-2 logarithm of the fan-out.
        fanout_bits: u8,
    },
    /// The bytes are not a name: see [`is_name`].
    #[snafu(display("invalid name {name:?}"))]
    Name {
        /// The bytes.
        name: Bytes,
    },
    /// The value is not an entry of this profile, or the entry cannot be
    /// written under it.
    #[snafu(display("invalid entry: {reason}"))]
    Entry {
        /// What is wrong.
        reason: &'static str,
    },
    /// Entry `name` of directory `directory` is not a name and an entry.
    #[snafu(display("entry {name:?} of {directory} is malformed: {reason}"))]
    MalformedEntry {
        /// The directory's root.
        directory: Cid<Bdasl>,
        /// The entry's key.
        name: Bytes,
        /// What is wrong.
        reason: &'static str,
    },
    /// A name on the way to `path` is not a directory.
    #[snafu(display("{path} is not a directory"))]
    NotADirectory {
        /// The path of the entry that is not a directory.
        path: Path,
    },
    /// Nothing is at `path`.
    #[snafu(display("{path} does not exist"))]
    NotFound {
        /// The path.
        path: Path,
    },
    /// The entry at `path` is not a file.
    #[snafu(display("{path} is not a file"))]
    NotAFile {
        /// The path.
        path: Path,
    },
    /// Two edits name `path`, or one names a path under it.
    #[snafu(display("conflicting edits at {path}"))]
    Conflict {
        /// The path.
        path: Path,
    },
    /// The delta is for another profile than the tree.
    #[snafu(display("the delta is for profile {found}, not {expected}"))]
    ProfileMismatch {
        /// The tree's profile.
        expected: Profile,
        /// The delta's profile.
        found: Profile,
    },
    /// The delta's basis is not the tree it is applied to, or two deltas do
    /// not meet: the second does not start where the first ends.
    #[snafu(display("the delta starts from {found}, not {expected}"))]
    BasisMismatch {
        /// The root of the tree.
        expected: Cid<Bdasl>,
        /// The basis the delta declares.
        found: Cid<Bdasl>,
    },
    /// Replaying the delta built another tree than the result it declares.
    #[snafu(display("the delta declares result {expected}, but replay built {found}"))]
    ResultMismatch {
        /// The result the delta declares.
        expected: Cid<Bdasl>,
        /// The root of the tree that replay built.
        found: Cid<Bdasl>,
    },
    /// The change map is not the canonical one for its basis.
    #[snafu(display("invalid edit at {path}: {reason:?}"))]
    InvalidDelta {
        /// The path of the edit.
        path: Path,
        /// What is wrong with it.
        reason: Invalid,
    },
    /// A change map key is not the key of a non-root path, or its value is
    /// neither `null` nor an entry.
    #[snafu(display("change {key:?} of {changes} is malformed: {reason}"))]
    MalformedChange {
        /// The change map's root.
        changes: Cid<Bdasl>,
        /// The key.
        key: Bytes,
        /// What is wrong.
        reason: &'static str,
    },
    /// A record cannot be encoded as DRISL.
    #[snafu(context(false), display("{source}"))]
    Encode {
        /// The encoding error.
        source: covalence_lib_dasl::Error,
    },
    /// The store put block `cid` under a key with another hash or digest.
    #[snafu(display("the store did not keep {cid} under its hash"))]
    Rekeyed {
        /// The block's CID.
        cid: Cid<Bdasl>,
    },
    /// Two trees differ at more paths than the caller allowed; see
    /// [`diff_limited`].
    #[snafu(display("the trees differ at more than {limit} paths"))]
    TooManyEdits {
        /// The most edits that were allowed.
        limit: u64,
    },
    /// A destination cannot hold what a tree has at `path`; see
    /// [`project`].
    #[snafu(display("{path} cannot be represented there: {refusal:?}"))]
    Unrepresentable {
        /// The path.
        path: Path,
        /// What the destination refuses.
        refusal: project::Refusal,
    },
    /// The bytes under a content link do not have the flat CID they were
    /// said to have.
    #[snafu(display("the file's bytes have flat CID {found}, not {expected}"))]
    FlatMismatch {
        /// The flat CID that was to be checked.
        expected: Blake3,
        /// The flat CID of the bytes that were read.
        found: Blake3,
    },
    /// A file is 2^63 bytes or longer.
    #[snafu(display("a file of 2^63 bytes or more cannot be stored"))]
    TooLarge,
}

impl Error {
    /// The block the store lacked, if that is why the operation failed.
    ///
    /// A replica that replays a delta without its basis, or with only part of
    /// the delta, learns from this which block to fetch.
    pub fn missing_block(&self) -> Option<Cid<Bdasl>> {
        match self {
            Error::Missing { cid } => Some(*cid),
            Error::Map {
                source: prolly::Error::Missing { cid },
            } => Some(*cid),
            _ => None,
        }
    }
}
