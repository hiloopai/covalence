//! Refs in SQLite: a store of its own, or a table in your transaction.

use std::{
    num::NonZeroUsize,
    path::Path,
    sync::{Arc, Mutex, PoisonError},
};

use covalence_lib_error::BoxError;
use covalence_lib_sqlite::{Connection, GroupCommit, Readers, Transaction, retry_busy};

use crate::{
    Error, Head, Refs, Root, Version, backend,
    cell::{Cell, Write, writes},
    check_name,
};

const TABLE: &str = "refs";

/// Refs in a SQLite file, shared by any number of threads and processes.
///
/// - The file uses SQLite's write-ahead log with full synchronization, so a
///   write that returned survives a power failure. Do not put it on a network
///   filesystem.
/// - It can also hold a SQLite store of `covalence-cas-sqlite`. A ref then
///   never survives a power failure without the blocks stored before it. Open
///   the block store first, since it chooses the layout of a new file.
/// - Reads do not wait for writes. Writes that arrive during a commit share
///   the next one, so share one store among the threads of a process.
/// - List many refs in pages. SQLite cannot shorten its log while it reads
///   one, so scans of a large table that always overlap let the log grow.
/// - Writers in different processes, or with a store each, take turns in no
///   fixed order. One that waits more than five seconds fails with
///   [`Error::Backend`].
///
/// ```
/// use covalence_cas_refs::{Refs, Root, sqlite::SqliteRefs};
/// use covalence_lib_cid::{Codec, HashFn};
/// # let dir = tempfile::tempdir()?;
/// # let path = dir.path().join("refs.db");
/// let refs = SqliteRefs::open(&path)?;
/// let head = refs.create("main", Root::of(Codec::Raw, HashFn::Blake3, b"one"))?;
/// drop(refs);
/// assert_eq!(SqliteRefs::open(&path)?.get("main")?, Some(head));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct SqliteRefs {
    // SQLite removes the log when a connection that can write closes last.
    // Fields drop in this order.
    readers: Readers,
    db: Mutex<Connection>,
    writes: GroupCommit<(String, Write), Result<Cell, Error>>,
    epoch: u64,
}

impl SqliteRefs {
    /// Open the refs in the file at `path`, creating what is missing.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let db = Connection::open(&path).map_err(backend)?;
        let mode: String =
            retry_busy(|| db.query_one_with("PRAGMA journal_mode = WAL", (), |row| row.column(0)))
                .map_err(backend)?;
        if mode != "wal" {
            return Err(backend("the refs need a file with a write-ahead log"));
        }
        db.execute_batch("PRAGMA synchronous = FULL")
            .map_err(backend)?;
        let tx = Transaction::immediate(&db).map_err(backend)?;
        Table::init(&tx, TABLE)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS refs_epoch (
                 id INTEGER PRIMARY KEY CHECK (id = 0), epoch INTEGER NOT NULL
             )",
        )
        .map_err(backend)?;
        tx.execute(
            "INSERT OR IGNORE INTO refs_epoch VALUES (0, ?1)",
            (covalence_lib_rand::random::<i64>(),),
        )
        .map_err(backend)?;
        let epoch: i64 = tx
            .query_one_with("SELECT epoch FROM refs_epoch", (), |row| row.column(0))
            .map_err(backend)?;
        tx.commit().map_err(backend)?;
        Ok(Self {
            readers: Readers::open(path, |_| Ok(())).map_err(backend)?,
            db: Mutex::new(db),
            writes: GroupCommit::new(|_| 0),
            epoch: epoch as u64,
        })
    }

    fn write(&self, name: &str, write: Write) -> Result<Cell, Error> {
        check_name(name)?;
        self.writes.run((name.to_owned(), write), |writes| {
            self.commit(writes).unwrap_or_else(|error| {
                let error: Arc<dyn std::error::Error + Send + Sync> = Arc::from(error);
                let failed = |_| Err(backend(error.clone()));
                writes.iter().map(failed).collect()
            })
        })
    }

    /// Apply each write in turn and commit those that succeed. Fails as a
    /// whole if SQLite gives up the transaction.
    fn commit(&self, writes: &[(String, Write)]) -> Result<Vec<Result<Cell, Error>>, BoxError> {
        // A transaction that a panic interrupted is rolled back when dropped.
        let db = self.db.lock().unwrap_or_else(PoisonError::into_inner);
        let tx = Transaction::immediate(&db)?;
        let table = Table::new(&tx, TABLE, self.epoch);
        let results = writes
            .iter()
            .map(|(name, write)| match table.write(name, *write) {
                Err(Error::Backend { source }) if tx.is_autocommit() => Err(source),
                result => Ok(result),
            })
            .collect::<Result<_, _>>()?;
        tx.commit()?;
        Ok(results)
    }
}

impl Refs for SqliteRefs {
    fn get(&self, name: &str) -> Result<Option<Head>, Error> {
        Table::new(&self.readers.get(), TABLE, self.epoch).get(name)
    }

    writes!();

    fn list(
        &self,
        prefix: &str,
        after: &str,
        limit: NonZeroUsize,
    ) -> Result<Vec<(String, Head)>, Error> {
        Table::new(&self.readers.get(), TABLE, self.epoch).list(prefix, after, limit)
    }
}

/// A table of refs in a database that you manage.
///
/// Its writes take part in your transaction. Start it with
/// [`Transaction::immediate`], and commit or roll back yourself. Outside a
/// transaction a write is not atomic.
///
/// ```
/// use covalence_cas_refs::{Refs, Root, sqlite::Table};
/// use covalence_lib_cid::{Codec, HashFn};
/// use covalence_lib_sqlite::{Connection, Transaction};
///
/// let db = Connection::open_in_memory()?;
/// db.execute_batch("CREATE TABLE log (line TEXT)")?;
/// let tx = Transaction::immediate(&db)?;
/// Table::init(&tx, "heads")?;
/// Table::new(&tx, "heads", 1).create("main", Root::of(Codec::Raw, HashFn::Blake3, b"one"))?;
/// tx.execute("INSERT INTO log VALUES (?1)", ("moved main",))?;
/// tx.rollback()?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct Table<'a> {
    db: &'a Connection,
    table: &'static str,
    epoch: u64,
}

impl<'a> Table<'a> {
    /// Create the table if the database does not have it.
    pub fn init(db: &Connection, table: &'static str) -> Result<(), Error> {
        db.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS {table} (
                 name TEXT PRIMARY KEY, root BLOB, generation INTEGER NOT NULL
             )"
        ))
        .map_err(backend)
    }

    /// The refs in `table`, whose versions have this `epoch`.
    ///
    /// - The table has the columns that [`Table::init`] gives it. `table` is
    ///   used as SQL.
    /// - Keep the epoch with the database. Use a new random one for a new
    ///   database, so that versions of an old one do not fit it.
    pub fn new(db: &'a Connection, table: &'static str, epoch: u64) -> Self {
        Self { db, table, epoch }
    }

    fn cell(&self, name: &str) -> Result<Cell, Error> {
        check_name(name)?;
        let row = self
            .db
            .query_row_with(
                &format!(
                    "SELECT root, generation FROM {} WHERE name = ?1",
                    self.table
                ),
                (name,),
                |row| Ok((row.column(0)?, row.column(1)?)),
            )
            .map_err(backend)?;
        row.map_or(Ok(Cell::missing(self.epoch)), |(root, generation)| {
            self.parse(root, generation)
        })
    }

    fn parse(&self, root: Option<Vec<u8>>, generation: i64) -> Result<Cell, Error> {
        Ok(Cell {
            root: root
                .map(|root| Root::from_bytes(&root).map_err(backend))
                .transpose()?,
            version: Version {
                epoch: self.epoch,
                generation: generation.try_into().map_err(backend)?,
            },
        })
    }

    fn write(&self, name: &str, write: Write) -> Result<Cell, Error> {
        let next = write.apply(self.cell(name)?)?;
        let root = next.root.map(|root| root.to_bytes());
        self.db
            .execute(
                &format!(
                    "INSERT INTO {} (name, root, generation) VALUES (?1, ?2, ?3)
                     ON CONFLICT (name) DO UPDATE
                     SET root = excluded.root, generation = excluded.generation",
                    self.table
                ),
                (&name, &root, &(next.version.generation as i64)),
            )
            .map_err(backend)?;
        Ok(next)
    }
}

impl Refs for Table<'_> {
    fn get(&self, name: &str) -> Result<Option<Head>, Error> {
        Ok(self.cell(name)?.head())
    }

    writes!();

    fn list(
        &self,
        prefix: &str,
        after: &str,
        limit: NonZeroUsize,
    ) -> Result<Vec<(String, Head)>, Error> {
        // SQLite compares text as bytes, like Rust.
        let mut statement = self
            .db
            .prepare(&format!(
                "SELECT name, root, generation FROM {}
                 WHERE name >= ?1 AND name <> ?2 AND root IS NOT NULL
                 ORDER BY name",
                self.table
            ))
            .map_err(backend)?;
        let rows = statement
            .rows((prefix.max(after), after))
            .map_err(backend)?
            .map(|row| Ok((row.column(0)?, row.column(1)?, row.column(2)?)));
        let mut heads = Vec::new();
        for row in rows {
            let (name, root, generation): (String, _, _) = row.map_err(backend)?;
            if !name.starts_with(prefix) {
                break;
            }
            let head = self.parse(root, generation)?.head();
            heads.push((name, head.expect("the query leaves out deleted refs")));
            if heads.len() == limit.get() {
                break;
            }
        }
        Ok(heads)
    }
}

#[cfg(test)]
mod tests {
    use covalence_lib_cid::{Codec, HashFn};

    use super::*;

    #[test]
    fn a_damaged_ref_does_not_fail_the_writes_that_share_its_commit() {
        let dir = tempfile::tempdir().unwrap();
        let refs = SqliteRefs::open(dir.path().join("refs.db")).unwrap();
        let root = Root::of(Codec::Raw, HashFn::Blake3, b"root");
        let sql = "INSERT INTO refs VALUES ('bad', x'00', 1)";
        refs.db.lock().unwrap().execute_batch(sql).unwrap();
        let create = |name: &str| (name.to_owned(), Write::Create(root));
        let results = refs.commit(&["a", "bad", "a", "b"].map(create)).unwrap();
        assert!(matches!(
            results.as_slice(),
            [
                Ok(_),
                Err(Error::Backend { .. }),
                Err(Error::Conflict { .. }),
                Ok(_)
            ]
        ));
        assert_eq!(refs.get("b").unwrap(), results[3].as_ref().unwrap().head());
    }
}
