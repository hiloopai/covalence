//! Document identities, versions and the changes an index applies.

use std::fmt;

use covalence_lib_cid::Cid;

use crate::{Document, Error};

/// The stable identity of a document: bytes the caller chooses, such as an
/// object ID, that stay the same across its edits, deletion and recreation.
///
/// ```
/// use covalence_sqlite_search::DocId;
///
/// let id = DocId::new([7; 32])?;
/// assert_eq!(id.as_bytes(), [7; 32]);
/// assert!(DocId::new([]).is_err());
/// # Ok::<(), covalence_sqlite_search::Error>(())
/// ```
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DocId(Vec<u8>);

impl DocId {
    /// The longest ID, in bytes.
    pub const MAX_LEN: usize = 256;

    /// An ID of these bytes.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidId`] if there are no bytes or more than
    /// [`DocId::MAX_LEN`].
    pub fn new(bytes: impl AsRef<[u8]>) -> Result<Self, Error> {
        let bytes = bytes.as_ref();
        if bytes.is_empty() || bytes.len() > Self::MAX_LEN {
            return Err(Error::InvalidId { len: bytes.len() });
        }
        Ok(Self(bytes.to_vec()))
    }

    /// The ID's bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Display for DocId {
    /// The bytes in lower-case hexadecimal.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl fmt::Debug for DocId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DocId({self})")
    }
}

/// One change to one document, at a sequence number.
///
/// `seq` orders the changes to one document: a larger number is newer. It
/// can be a commit height, a log offset or a per-document revision; the
/// index does not relate it to other documents' numbers or to the
/// checkpoint. It is at most `i64::MAX`.
#[derive(Clone, Debug)]
pub struct Update {
    /// The document.
    pub id: DocId,
    /// The document's version.
    pub seq: u64,
    /// What happens to it.
    pub change: Change,
}

/// What an [`Update`] does.
#[derive(Clone, Debug)]
pub enum Change {
    /// Set the document's text.
    Put {
        /// The CID of the source record the text was projected from. With
        /// `seq`, it identifies a replay: see [`Outcome::Unchanged`].
        source: Cid,
        /// The projected text.
        document: Document,
    },
    /// Remove the document's text, and keep a tombstone of its `seq`.
    Delete,
}

/// What applying one [`Update`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The update was newer than what the index had, or the document was
    /// new, and it is now the document's state.
    Applied,
    /// The index already had this exact update: the same `seq` and the same
    /// put source, or a delete at the same `seq`. Nothing changed.
    Unchanged,
    /// The index has a newer state of the document, live or deleted. The
    /// update was ignored.
    Stale,
}

/// How far into its source the index has applied changes.
///
/// It only moves forward: see [`Index::apply`](crate::Index::apply).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Checkpoint {
    /// The position in the source, at most `i64::MAX`.
    pub seq: u64,
    /// The CID of the source state at that position, such as a commit.
    pub source: Cid,
}

/// What the index holds for one document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    /// The document is searchable.
    Live {
        /// The version of its text.
        seq: u64,
        /// The CID of the source of its text.
        source: Cid,
    },
    /// The document was deleted: a tombstone.
    Deleted {
        /// The version of the delete.
        seq: u64,
    },
}

impl Entry {
    /// The sequence number of the document's latest change.
    pub fn seq(&self) -> u64 {
        match self {
            Self::Live { seq, .. } | Self::Deleted { seq } => *seq,
        }
    }
}

/// One search result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    /// The document.
    pub id: DocId,
    /// The version of the text that matched.
    pub seq: u64,
    /// The CID of the source of that text.
    pub source: Cid,
}

pub(crate) fn seq_to_sql(seq: u64) -> Result<i64, Error> {
    i64::try_from(seq).map_err(|_| Error::Sequence { seq })
}
