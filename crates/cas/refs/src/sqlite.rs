//! Refs in SQLite: a store of its own, or a table in your transaction.

use std::{
    num::NonZeroUsize,
    path::Path,
    sync::{Mutex, MutexGuard, PoisonError},
};

use covalence_lib_sqlite::{Connection, Transaction, retry_busy};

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
/// - A call that waits more than five seconds for another writer fails with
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
    db: Mutex<Connection>,
    epoch: u64,
}

impl SqliteRefs {
    /// Open the refs in the file at `path`, creating what is missing.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let db = Connection::open(path).map_err(backend)?;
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
            db: Mutex::new(db),
            epoch: epoch as u64,
        })
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        // A transaction that a panic interrupted is rolled back when dropped.
        self.db.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self, name: &str, write: Write) -> Result<Cell, Error> {
        let db = self.db();
        let tx = Transaction::immediate(&db).map_err(backend)?;
        let cell = Table::new(&tx, TABLE, self.epoch).write(name, write)?;
        tx.commit().map_err(backend)?;
        Ok(cell)
    }
}

impl Refs for SqliteRefs {
    fn get(&self, name: &str) -> Result<Option<Head>, Error> {
        Table::new(&self.db(), TABLE, self.epoch).get(name)
    }

    writes!();

    fn list(
        &self,
        prefix: &str,
        after: &str,
        limit: NonZeroUsize,
    ) -> Result<Vec<(String, Head)>, Error> {
        Table::new(&self.db(), TABLE, self.epoch).list(prefix, after, limit)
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
