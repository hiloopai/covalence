//! A writable local index.

use std::path::Path;

use covalence_cas_trait::Cas;
use covalence_lib_cid::Cid;
use covalence_lib_sqlite::{Connection, Transaction, ValueRef};

use crate::{
    Change, Checkpoint, DocId, Entry, Error, Hit, Outcome, Query, Schema, Update,
    read::{self, FORMAT},
    schema::quoted_fields,
    update::seq_to_sql,
};

/// The oldest SQLite with FTS5's `contentless_delete` option.
const MIN_SQLITE: (u32, u32, u32) = (3, 43, 0);

/// A local full-text index in a SQLite database that this process writes.
///
/// It keeps, for each document, its ID, its latest sequence number and the
/// CID of the source of its text, and a contentless FTS5 table of that text:
/// the tokens that match, without the text itself.
#[derive(Debug)]
pub struct Index {
    connection: Connection,
    schema: Schema,
}

impl Index {
    /// Open the index at `path`, or create it there with `schema`.
    ///
    /// Opening an existing index checks the search object names and stored
    /// format, fields and tokenizer.
    ///
    /// # Errors
    ///
    /// - [`Error::Unsupported`] if the linked SQLite lacks FTS5 or is older
    ///   than 3.43.0.
    /// - [`Error::Layout`] if the expected search objects or metadata are
    ///   missing, or the stored format, fields or tokenizer differ.
    /// - [`Error::Sqlite`] if SQLite cannot open, read or write the file.
    pub fn open(path: impl AsRef<Path>, schema: Schema) -> Result<Self, Error> {
        Self::init(Connection::open(path)?, schema)
    }

    /// A new index in memory, with `schema`.
    ///
    /// # Errors
    ///
    /// As [`Index::open`].
    pub fn open_in_memory(schema: Schema) -> Result<Self, Error> {
        Self::init(Connection::open_in_memory()?, schema)
    }

    fn init(connection: Connection, schema: Schema) -> Result<Self, Error> {
        check_runtime(&connection)?;
        let tx = Transaction::immediate(&connection)?;
        let exists = tx.query_one_with(
            "SELECT count(*) FROM sqlite_schema WHERE name = 'search_meta'",
            (),
            |row| row.column::<i64>(0),
        )? > 0;
        if !exists {
            let fields = quoted_fields(schema.fields(), ", ");
            tx.execute_batch(&format!(
                "CREATE TABLE search_meta (
                     one INTEGER PRIMARY KEY CHECK (one = 1),
                     format TEXT NOT NULL,
                     fields TEXT NOT NULL,
                     tokenizer TEXT NOT NULL,
                     checkpoint_seq INTEGER,
                     checkpoint_source BLOB
                 ) STRICT;
                 CREATE TABLE search_documents (
                     rowid INTEGER PRIMARY KEY,
                     id BLOB NOT NULL UNIQUE,
                     seq INTEGER NOT NULL,
                     source BLOB
                 ) STRICT;
                 CREATE VIRTUAL TABLE search_text USING fts5(
                     {fields}, content='', contentless_delete=1,
                     tokenize='{}'
                 );",
                schema.tokenizer().spec()
            ))?;
            tx.execute(
                "INSERT INTO search_meta (one, format, fields, tokenizer) VALUES (1, ?1, ?2, ?3)",
                (FORMAT, read::field_list(&schema), schema.tokenizer().spec()),
            )?;
        }
        read::check_layout(&tx, &schema)?;
        tx.commit()?;
        Ok(Self { connection, schema })
    }

    /// The index's schema.
    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    /// Apply a batch of updates in order, then set the checkpoint, all in
    /// one transaction: either all of it is stored or none of it.
    ///
    /// For each update, against what the index holds for its document:
    ///
    /// - Nothing, or a smaller `seq`: [`Outcome::Applied`]. A put replaces
    ///   the text, or recreates a deleted document; a delete removes the
    ///   text and leaves a tombstone. The document keeps its row throughout.
    /// - A larger `seq`, live or deleted: [`Outcome::Stale`], ignored. So an
    ///   old put that arrives after a delete does not bring it back.
    /// - The same `seq`: [`Outcome::Unchanged`] if it is the same put source
    ///   or both are deletes. The text is not compared, as the index does
    ///   not keep it. Otherwise [`Error::Conflict`].
    ///
    /// Updates to one document within a batch see each other, in order.
    ///
    /// The checkpoint must not go back: a smaller `seq` than the index's
    /// fails with [`Error::CheckpointRegressed`], and the same `seq` with
    /// another source with [`Error::CheckpointConflict`]. Reusing the same
    /// checkpoint is allowed. Each update is still checked by document and
    /// sequence number. The caller ties the updates to the checkpoint.
    ///
    /// # Errors
    ///
    /// Those above, [`Error::SchemaMismatch`] for a document projected with
    /// another schema, [`Error::Sequence`] for a number above `i64::MAX`, or
    /// [`Error::Sqlite`]. Any error rolls back the whole batch.
    pub fn apply(
        &mut self,
        checkpoint: Checkpoint,
        updates: impl IntoIterator<Item = Update>,
    ) -> Result<Vec<Outcome>, Error> {
        let tx = Transaction::immediate(&self.connection)?;
        if let Some(stored) = read::checkpoint(&tx)? {
            if checkpoint.seq < stored.seq {
                return Err(Error::CheckpointRegressed {
                    stored: stored.seq,
                    given: checkpoint.seq,
                });
            }
            if checkpoint.seq == stored.seq && checkpoint.source != stored.source {
                return Err(Error::CheckpointConflict {
                    seq: checkpoint.seq,
                });
            }
        }
        let outcomes = updates
            .into_iter()
            .map(|update| apply_one(&tx, &self.schema, update))
            .collect::<Result<Vec<_>, _>>()?;
        tx.execute(
            "UPDATE search_meta SET checkpoint_seq = ?1, checkpoint_source = ?2 WHERE one = 1",
            (seq_to_sql(checkpoint.seq)?, checkpoint.source.to_bytes()),
        )?;
        tx.commit()?;
        Ok(outcomes)
    }

    /// The last checkpoint applied, if any.
    pub fn checkpoint(&self) -> Result<Option<Checkpoint>, Error> {
        read::checkpoint(&self.connection)
    }

    /// What the index holds for a document, if it has seen it.
    pub fn entry(&self, id: &DocId) -> Result<Option<Entry>, Error> {
        Ok(read::entry(&self.connection, id)?.map(|(_, entry)| entry))
    }

    /// At most `limit` live documents that match `query`, best first by
    /// SQLite's `bm25`, then by ID bytes.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownField`] if the query names a field the schema lacks,
    /// or [`Error::Sqlite`] for a malformed raw query.
    pub fn search(&self, query: &Query, limit: usize) -> Result<Vec<Hit>, Error> {
        read::search(&self.connection, &self.schema, query, limit)
    }

    /// Copy the index into `cas` as one SQLite file and return its CID.
    ///
    /// - First FTS5's `optimize` merges the full-text index. Until then,
    ///   tokens of deleted and replaced text can remain in its file.
    /// - Then `VACUUM INTO` copies the database, without free pages, to a
    ///   private temporary directory. The copy is read whole into memory
    ///   and stored.
    ///
    /// Open it with [`Snapshot::open`](crate::Snapshot::open). Two indexes
    /// with the same documents can make different bytes, and so different
    /// CIDs.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] or [`Error::Sqlite`] if the copy cannot be made, or
    /// [`Error::Store`] if the store refuses it.
    pub fn snapshot(&mut self, cas: &dyn Cas) -> Result<Cid, Error> {
        self.connection.execute(
            "INSERT INTO search_text (search_text) VALUES ('optimize')",
            (),
        )?;
        let dir = tempfile::tempdir().map_err(|source| Error::Io { source })?;
        let path = dir.path().join("snapshot.db");
        let path_text = path.to_str().ok_or_else(|| Error::Io {
            source: std::io::Error::other("the temporary path is not UTF-8"),
        })?;
        self.connection.execute("VACUUM INTO ?1", (path_text,))?;
        let bytes = std::fs::read(&path).map_err(|source| Error::Io { source })?;
        cas.put(bytes.into())
            .map_err(|source| Error::Store { source })
    }
}

fn apply_one(connection: &Connection, schema: &Schema, update: Update) -> Result<Outcome, Error> {
    let Update { id, seq, change } = update;
    let seq_sql = seq_to_sql(seq)?;
    if let Change::Put { document, .. } = &change
        && document.fields() != schema.fields().collect::<Vec<_>>()
    {
        return Err(Error::SchemaMismatch);
    }
    let existing = read::entry(connection, &id)?;
    if let Some((_, entry)) = &existing {
        if seq < entry.seq() {
            return Ok(Outcome::Stale);
        }
        if seq == entry.seq() {
            return match (entry, &change) {
                (Entry::Live { source: old, .. }, Change::Put { source, .. }) if old == source => {
                    Ok(Outcome::Unchanged)
                }
                (Entry::Deleted { .. }, Change::Delete) => Ok(Outcome::Unchanged),
                _ => Err(Error::Conflict { id, seq }),
            };
        }
    }
    let rowid = match existing {
        Some((rowid, entry)) => {
            if matches!(entry, Entry::Live { .. }) {
                connection.execute("DELETE FROM search_text WHERE rowid = ?1", (rowid,))?;
            }
            rowid
        }
        None => connection.query_one_with(
            "INSERT INTO search_documents (id, seq) VALUES (?1, ?2) RETURNING rowid",
            (id.as_bytes(), seq_sql),
            |row| row.column::<i64>(0),
        )?,
    };
    let source = match &change {
        Change::Put { source, document } => {
            insert_text(connection, schema, rowid, document)?;
            Some(source.to_bytes())
        }
        Change::Delete => None,
    };
    connection.execute(
        "UPDATE search_documents SET seq = ?1, source = ?2 WHERE rowid = ?3",
        (seq_sql, source, rowid),
    )?;
    Ok(Outcome::Applied)
}

fn insert_text(
    connection: &Connection,
    schema: &Schema,
    rowid: i64,
    document: &crate::Document,
) -> Result<(), Error> {
    let columns = quoted_fields(schema.fields(), ", ");
    let marks: Vec<String> = (2..=schema.fields().len() + 1)
        .map(|i| format!("?{i}"))
        .collect();
    let sql = format!(
        "INSERT INTO search_text (rowid, {columns}) VALUES (?1, {})",
        marks.join(", ")
    );
    let mut params = vec![ValueRef::Integer(rowid)];
    params.extend(document.texts().iter().map(|text| match text {
        Some(text) => ValueRef::Text(text),
        None => ValueRef::Null,
    }));
    connection.execute(&sql, params.as_slice())?;
    Ok(())
}

/// Fail unless the linked SQLite has FTS5 with `contentless_delete`.
fn check_runtime(connection: &Connection) -> Result<(), Error> {
    let (version, fts5) = connection.query_one_with(
        "SELECT sqlite_version(), sqlite_compileoption_used('ENABLE_FTS5')",
        (),
        |row| Ok((row.column::<String>(0)?, row.column::<bool>(1)?)),
    )?;
    let parsed: Vec<u32> = version.split('.').filter_map(|p| p.parse().ok()).collect();
    let parsed = (
        parsed.first().copied().unwrap_or(0),
        parsed.get(1).copied().unwrap_or(0),
        parsed.get(2).copied().unwrap_or(0),
    );
    if parsed < MIN_SQLITE {
        return Err(Error::Unsupported {
            what: format!("SQLite {version}; FTS5 contentless_delete needs 3.43.0"),
        });
    }
    if !fts5 {
        return Err(Error::Unsupported {
            what: format!("SQLite {version} without FTS5"),
        });
    }
    Ok(())
}
