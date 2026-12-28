use covalence_lib_data::{MaybeSend, MaybeSync};

use crate::{Deleted, Document, Error, Hit, Position, Query, Schema, Sort, bundle::Files};

/// An open segment and its deleted documents.
pub type Live<'a, R> = (&'a R, &'a Deleted);

/// A format for segments: how to write, read, merge and search them.
///
/// [`SegmentStore`](crate::SegmentStore) owns everything else: blobs, manifests,
/// deletes, merge policy and concurrency. An engine only turns documents into
/// files and files into answers. It does no I/O of its own.
///
/// Rules that the store relies on:
///
/// - Documents are numbered from zero in the order given.
/// - `merge` keeps live documents in the order of its inputs, so a deleted
///   number can be moved from an input to the output without reading either.
/// - The same calls on equal engines return the same bytes, in any process on any
///   machine, for one [`Engine::FORMAT`]. Remove random names and times from the
///   files.
/// - An engine's settings can change bytes, but not answers or what it can read:
///   any engine of one format reads and merges segments from any other.
/// - Inputs are already checked against the schema and limits.
pub trait Engine {
    /// The name of the format in a manifest. Change it when files change in a
    /// way that an older reader cannot read or that changes their bytes.
    const FORMAT: &'static str;

    /// An open segment. It must not depend on which documents are deleted, since
    /// roots that delete different ones share it.
    type Reader: MaybeSend + MaybeSync;

    /// Write a segment with at least one document.
    fn build(&self, schema: &Schema, documents: &[Document]) -> Result<Files, Error>;

    /// Open a segment of `docs` documents. Its files share one buffer.
    fn open(&self, schema: &Schema, files: Files, docs: u32) -> Result<Self::Reader, Error>;

    /// The numbers of the documents that match, deleted or not, in any order.
    fn find(&self, reader: &Self::Reader, query: &Query) -> Result<Vec<u32>, Error>;

    /// Write one segment with the live documents of at least one segment.
    fn merge(&self, schema: &Schema, segments: &[Live<'_, Self::Reader>]) -> Result<Files, Error>;

    /// The first `limit` live matches after a position. See [`Snapshot::search`](crate::Snapshot::search).
    ///
    /// Count words over all the segments, so that how documents are divided
    /// among segments does not change their order. Deleted documents may count
    /// until a merge removes them.
    fn search(
        &self,
        segments: &[Live<'_, Self::Reader>],
        query: &Query,
        order: &[Sort],
        limit: usize,
        after: Option<&Position>,
    ) -> Result<Vec<Hit>, Error>;
}
