//! A read-only index opened from a content-addressed store.

use std::sync::Arc;

use covalence_cas_trait::Cas;
use covalence_lib_cid::Cid;
use covalence_lib_sqlite::Connection;
use covalence_sqlite_cas::{Database, Options};

use crate::{Checkpoint, DocId, Entry, Error, Hit, Query, Schema, read};

/// An index snapshot, opened read-only from a store with
/// `covalence_sqlite_cas`.
///
/// It answers the same reads as the [`Index`](crate::Index) it was taken
/// from, at the moment it was taken. Every write fails.
pub struct Snapshot {
    database: Database,
    connection: Connection,
    schema: Schema,
}

impl std::fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Snapshot").field(self.cid()).finish()
    }
}

impl Snapshot {
    /// Open the snapshot `cid` in `cas`, checking its search object names
    /// and stored format, fields and tokenizer.
    ///
    /// `options` say how far the store is trusted and how it is read; the
    /// default downloads the whole file and checks it against `cid` first.
    /// See `covalence_sqlite_cas::Options`.
    ///
    /// # Errors
    ///
    /// - [`Error::Snapshot`] if the store or the file fails, as
    ///   `covalence_sqlite_cas` reports it.
    /// - [`Error::Layout`] if the expected search objects or metadata are
    ///   missing, or the stored format, fields or tokenizer differ.
    /// - [`Error::Sqlite`] if SQLite cannot read the metadata.
    pub fn open(
        cas: Arc<dyn Cas>,
        cid: &Cid,
        options: Options,
        schema: Schema,
    ) -> Result<Self, Error> {
        let database =
            Database::open(cas, cid, options).map_err(|source| Error::Snapshot { source })?;
        let connection = database
            .connect()
            .map_err(|source| Error::Snapshot { source })?;
        let snapshot = Self {
            database,
            connection,
            schema,
        };
        snapshot.read(read::check_layout)?;
        Ok(snapshot)
    }

    /// The CID the snapshot was opened with.
    pub fn cid(&self) -> &Cid {
        self.database.cid()
    }

    /// The checkpoint of the index when the snapshot was taken, if any.
    pub fn checkpoint(&self) -> Result<Option<Checkpoint>, Error> {
        self.read(|c, _| read::checkpoint(c))
    }

    /// What the snapshot holds for a document, as
    /// [`Index::entry`](crate::Index::entry).
    pub fn entry(&self, id: &DocId) -> Result<Option<Entry>, Error> {
        self.read(|c, _| Ok(read::entry(c, id)?.map(|(_, entry)| entry)))
    }

    /// Search the snapshot, as [`Index::search`](crate::Index::search).
    pub fn search(&self, query: &Query, limit: usize) -> Result<Vec<Hit>, Error> {
        self.read(|c, schema| read::search(c, schema, query, limit))
    }

    /// Run a read, turning SQLite's I/O errors into the store's cause.
    fn read<T>(
        &self,
        read: impl FnOnce(&Connection, &Schema) -> Result<T, Error>,
    ) -> Result<T, Error> {
        read(&self.connection, &self.schema).map_err(|error| match error {
            Error::Sqlite { source } => match self.database.explain(source) {
                covalence_sqlite_cas::Error::Sqlite { source } => Error::Sqlite { source },
                source => Error::Snapshot { source },
            },
            other => other,
        })
    }
}
