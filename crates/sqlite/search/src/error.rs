//! The crate's error.

use std::io;

use covalence_lib_error::snafu::Snafu;
use covalence_lib_sqlite as sqlite;

use crate::DocId;

/// Why an index could not be opened, changed, searched or snapshotted.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu), visibility(pub(crate)))]
#[non_exhaustive]
pub enum Error {
    /// The linked SQLite lacks something this crate needs. Nothing was
    /// created or changed.
    #[snafu(display("unsupported: {what}"))]
    Unsupported {
        /// What is missing.
        what: String,
    },
    /// A schema's field list is not valid.
    #[snafu(display("invalid schema: {reason}"))]
    Schema {
        /// What is wrong.
        reason: String,
    },
    /// A field is not in the schema's allowlist.
    #[snafu(display("the schema has no field {field:?}"))]
    UnknownField {
        /// The field asked for.
        field: String,
    },
    /// A source value does not fit the schema: it is not a map, or an
    /// allowlisted field holds something other than text or null.
    #[snafu(display("cannot project the source: {reason}"))]
    Projection {
        /// What is wrong.
        reason: String,
    },
    /// A document was projected with another schema than the index's.
    #[snafu(display("the document was projected with another schema"))]
    SchemaMismatch,
    /// A document ID is empty or longer than [`DocId::MAX_LEN`] bytes.
    #[snafu(display("a document ID has {len} bytes, not 1 to {}", DocId::MAX_LEN))]
    InvalidId {
        /// The length given.
        len: usize,
    },
    /// A sequence number is larger than `i64::MAX`, which SQLite cannot
    /// store as an integer.
    #[snafu(display("sequence number {seq} is larger than i64::MAX"))]
    Sequence {
        /// The number given.
        seq: u64,
    },
    /// Two different changes claim the same document and sequence number.
    /// The batch was rolled back.
    #[snafu(display("conflicting changes to document {id} at sequence {seq}"))]
    Conflict {
        /// The document.
        id: DocId,
        /// The sequence number both changes claim.
        seq: u64,
    },
    /// A batch's checkpoint is before the index's. The batch was rolled back.
    #[snafu(display("checkpoint {given} is before the index's checkpoint {stored}"))]
    CheckpointRegressed {
        /// The index's checkpoint sequence number.
        stored: u64,
        /// The batch's checkpoint sequence number.
        given: u64,
    },
    /// A batch's checkpoint has the index's sequence number but another
    /// source CID. The batch was rolled back.
    #[snafu(display("checkpoint {seq} names another source than the index's"))]
    CheckpointConflict {
        /// The shared sequence number.
        seq: u64,
    },
    /// The database is not an index of this layout, or not of the schema
    /// and tokenizer the caller expects.
    #[snafu(display("not the expected search index: {reason}"))]
    Layout {
        /// What differs.
        reason: String,
    },
    /// SQLite failed, including for a malformed full-text query.
    #[snafu(display("{source}"))]
    Sqlite {
        /// SQLite's error.
        source: sqlite::Error,
    },
    /// A snapshot could not be opened or read from the store.
    #[snafu(display("{source}"))]
    Snapshot {
        /// The snapshot reader's error.
        source: covalence_sqlite_cas::Error,
    },
    /// The store failed to take a snapshot's bytes.
    #[snafu(display("{source}"))]
    Store {
        /// The store's error.
        source: covalence_cas_trait::Error,
    },
    /// A local temporary file could not be made or read.
    #[snafu(display("{source}"))]
    Io {
        /// The I/O error.
        source: io::Error,
    },
}

impl From<sqlite::Error> for Error {
    fn from(source: sqlite::Error) -> Self {
        Self::Sqlite { source }
    }
}
