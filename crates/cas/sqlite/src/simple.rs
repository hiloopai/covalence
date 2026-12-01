//! A content-addressed store in SQLite.
//!
//! [`SimpleSqliteCas`] keeps blocks in a SQLite database, in a file or in memory,
//! and finds them by [BLAKE3](https://github.com/BLAKE3-team/BLAKE3-specs) or
//! SHA-256 digest. [`Sha256Policy`] decides which blocks SHA-256 finds.
//!
//! A [multicodec](https://github.com/multiformats/multicodec) code is a
//! registered number naming a format or hash function; the store records each
//! digest with the code of its hash function.
//!
//! ```
//! use covalence_cas_sqlite::SimpleSqliteCas;
//! use covalence_cas_trait::{Cas, Get, Put};
//! use covalence_lib_cid::{Cid, Sha256};
//! let store = SimpleSqliteCas::open_in_memory()?;
//! let cid: Cid = store.put("hello".into())?;
//! assert_eq!(store.get(&cid)?.unwrap(), "hello");
//! assert!(store.has(&cid)?);
//! let sha256: Sha256 = store.put("hello".into())?;
//! assert_eq!(store.get(&sha256)?.unwrap(), "hello");
//! # Ok::<(), covalence_cas_trait::Error>(())
//! ```
#![deny(missing_docs)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};
use std::{
    collections::VecDeque,
    path::Path,
    sync::{Arc, mpsc},
};

use covalence_cas_trait::{
    AsyncGet, AsyncPut, Cas, CasFuture, Error, Get, GetExt, Op, Put, map, ready,
};
use covalence_lib_cid::{Blake3, Cid, Fact, Hashed, Multicodec, O256, Sha256, storage};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::Snafu;
use covalence_lib_sqlite::{self as sqlite, Blob, Connection, ResultCode, Statement, Transaction};

#[path = "scope.rs"]
mod scope;

/// A store in SQLite.
///
/// The main block tables are:
///
/// - `blobs`: one row per block, its bytes inline in `data` when `storage` is
///   empty. Reading a row with other `storage` fails with a backend error.
/// - `hashes`: maps a digest and its hash function's multicodec code to a
///   block. Every block has a BLAKE3 row, and a SHA-256 row when indexed. Other
///   hashes, such as the SHA-1 of Git objects, fit the same table.
/// - `meta`: the [`Sha256Policy`] and the database's [`id`](SimpleSqliteCas::id).
///
/// Reads and writes:
///
/// - A BLAKE3 or SHA-256 CID with any codec finds its bytes, if it has the
///   row; [`Put`] over [`Cid`] returns the raw BLAKE3 CID.
/// - Rows can be corrupted on disk, so `get` checks the bytes it returns
///   against the requested hash, whichever row found them; `get_unchecked`,
///   sizes and ranges do not.
/// - Sizes and ranges read only the pages they need from the block when the
///   database keeps SQLite's pointer map (`auto_vacuum` of `INCREMENTAL` or
///   `FULL`), as databases this store creates do. Without one, as in
///   databases created by earlier versions, a range reads the block from its
///   start to the range's end.
/// - Opening a database never changes its `auto_vacuum` mode. Adding the map
///   to an existing file takes `PRAGMA auto_vacuum = INCREMENTAL;` then
///   `VACUUM;`, which rewrites the whole file, needs exclusive access and
///   free space for a copy, and is left to the database's operator.
/// - The map lets a read skip only over a block whose pages lie in order in
///   the file, as a block appended to it does. In a fragmented file a range
///   may still read more than its own length.
/// - `has` consults the hash index and block metadata, without loading or
///   checking the bytes.
/// - Puts hash in Rust. The SQL function `hash(code, data)`, registered on the
///   store's connection, serves only [`SimpleSqliteCas::index_sha256`] and
///   [`SimpleSqliteCas::verify`]: it never decides what a read checks.
/// - [`Cas::info`] is `{"name": "sqlite", "id": <hex id or null>}`;
///   [`Cas::stats`] counts `blocks` and the `bytes` of inline data.
///
/// Scope metadata, write claims and checked closure pins persist across
/// reopens. Reader guards use persistent claims so other connections honor
/// them. A process that exits without releasing a guard leaves its claim
/// in the database. See [`Cas::hold`] for guard semantics.
///
/// Concurrent puts may share a transaction; each returns after commit or rollback.
/// File-backed reads share a bounded pool of read-only connections, which
/// read with system calls unless [`SimpleSqliteCas::set_mmap_size`] maps the file. Writes
/// and private in-memory databases use a single connection. Files use SQLite's
/// write-ahead log (`journal_mode = WAL`) with `synchronous = NORMAL`. The
/// async methods call the sync ones, so they block.
pub struct SimpleSqliteCas {
    // SQLite checkpoints on last close if that handle is writable. Struct
    // fields drop in declaration order, so release our readers first.
    readers: Vec<Mutex<Connection>>,
    db: Mutex<Connection>,
    // None while idle; otherwise exactly one caller owns the writer turn.
    waiting: Mutex<Option<VecDeque<Waiter>>>,
    policy: Sha256Policy,
    read_only: bool,
}

// Stable affinity keeps SQLite page caches useful.
// The TLS holds no connections, so dropping the store releases every handle.
static NEXT_READER: AtomicUsize = AtomicUsize::new(0);
thread_local! { static READER: usize = NEXT_READER.fetch_add(1, Ordering::Relaxed); }

const SELECT_DATA: &str = "SELECT storage, data FROM hashes JOIN blobs USING (blobid)
                           WHERE digest = ?1 AND hashfn = ?2";
const SELECT_BLOB: &str = "SELECT blobid, storage FROM hashes JOIN blobs USING (blobid)
                           WHERE digest = ?1 AND hashfn = ?2";

struct BlockWrite {
    blake3: Blake3,
    sha256: Option<[u8; 32]>,
    data: Bytes,
}

type CommitResult = Result<(), Arc<sqlite::Error>>;
type Waiter = (BlockWrite, mpsc::Sender<Turn>);
enum Turn {
    Commit(BlockWrite),
    Finished(CommitResult),
}

/// A batch exceeded 128 keys or 16 MiB of payload.
#[derive(Debug, Snafu)]
#[snafu(
    crate_root(covalence_lib_error::snafu),
    display("SQLite block batch exceeds 128 keys or 16 MiB")
)]
pub struct BatchLimit;

const BATCH_KEYS: usize = 128;
const BATCH_BYTES: usize = 16 << 20;

/// When a store gives a block its SHA-256 row.
///
/// - Reads by SHA-256 find only blocks with the row.
/// - [`SimpleSqliteCas::index_sha256`] adds the missing rows under any policy.
/// - The policy is recorded in `meta`, as the codes hashed on every put
///   (`hashes`) and those hashed on request (`on-demand`).
///
/// ```
/// use covalence_cas_sqlite::{Sha256Policy, SimpleSqliteCas};
/// use covalence_cas_trait::{Get, Put};
/// use covalence_lib_cid::{Cid, Sha256};
/// let store = SimpleSqliteCas::open_in_memory_with(Sha256Policy::OnDemand)?;
/// let _: Cid = store.put("hello".into())?;
/// let sha256 = Sha256::of(b"hello");
/// assert_eq!(store.get(&sha256)?, None);
/// assert_eq!(store.index_sha256()?, 1);
/// assert_eq!(store.get(&sha256)?.unwrap(), "hello");
/// # Ok::<(), covalence_cas_trait::Error>(())
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sha256Policy {
    /// Every put hashes with SHA-256 too.
    Always,
    /// A [`Put`] over [`Sha256`] adds the row, including for a block already
    /// put by BLAKE3; a BLAKE3 put does not.
    #[default]
    OnDemand,
    /// No put adds the row: a [`Put`] over [`Sha256`] is unsupported.
    Never,
}

impl Sha256Policy {
    /// The codes hashed on every put, then on request, as `meta` records them.
    fn codes(self) -> [&'static str; 2] {
        match self {
            Sha256Policy::Always => ["blake3,sha2-256", ""],
            Sha256Policy::OnDemand => ["blake3", "sha2-256"],
            Sha256Policy::Never => ["blake3", ""],
        }
    }

    /// The policy `meta` records as `codes`, if any.
    fn from_codes(codes: [&str; 2]) -> Option<Self> {
        [Self::Always, Self::OnDemand, Self::Never]
            .into_iter()
            .find(|policy| policy.codes() == codes)
    }
}

/// A block kept in a storage this store cannot read: its `storage` column is
/// not empty.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[snafu(display("unknown blob storage {storage:?}"))]
pub struct UnknownStorage {
    storage: String,
}

/// Hashes recorded in `meta` that this store does not support.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[snafu(display("unsupported hashes {hashes:?}, on demand {on_demand:?}"))]
pub struct UnknownHashes {
    hashes: String,
    on_demand: String,
}

impl SimpleSqliteCas {
    /// A store in a fresh in-memory database, with the default policy.
    pub fn open_in_memory() -> Result<Self, Error> {
        Self::open_in_memory_with(Sha256Policy::default())
    }

    /// A store in a fresh in-memory database, with `policy`.
    pub fn open_in_memory_with(policy: Sha256Policy) -> Result<Self, Error> {
        let db = Connection::open_in_memory().map_err(backend)?;
        db.execute_batch(POINTER_MAP).map_err(backend)?;
        Self::new(db, Some(policy))
    }

    /// A store in the database file at `path`, created if missing, with the
    /// policy recorded there, or the default. Fails with a backend error,
    /// [`UnknownHashes`], if the recorded policy is not one this store knows.
    ///
    /// An existing database with an initialized scope schema can be opened
    /// while another connection is writing.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::new(open_file(path.as_ref())?, None)
    }

    /// A store in the database file at `path`, created if missing, recording
    /// `policy` for later opens in place of any recorded before.
    pub fn open_with(path: impl AsRef<Path>, policy: Sha256Policy) -> Result<Self, Error> {
        Self::new(open_file(path.as_ref())?, Some(policy))
    }

    /// Opens an existing store without write access or changes to its settings.
    ///
    /// Reads find only previously indexed keys. The store rejects puts and
    /// other changes to SQLite metadata.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self, Error> {
        let db = Connection::open_read_only(path).map_err(backend)?;
        let tx = Transaction::deferred(&db).map_err(backend)?;
        for sql in [
            "SELECT blobid, storage, data FROM main.blobs LIMIT 0",
            "SELECT digest, hashfn, blobid FROM main.hashes LIMIT 0",
            "SELECT key, value FROM main.meta LIMIT 0",
        ] {
            tx.prepare(sql).map_err(backend)?;
        }
        let policy = recorded_policy(&tx)?.unwrap_or_default();
        tx.commit().map_err(backend)?;
        add_hash_function(&db).map_err(backend)?;
        Self::from_connection(db, policy, true)
    }

    fn require_write(&self) -> Result<(), Error> {
        if self.read_only {
            return Err(Op::Put.unsupported());
        }
        Ok(())
    }

    fn new(db: Connection, policy: Option<Sha256Policy>) -> Result<Self, Error> {
        add_hash_function(&db).map_err(backend)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS blobs (
                blobid INTEGER PRIMARY KEY,
                storage TEXT NOT NULL DEFAULT '',
                data BLOB,
                arena_root INTEGER NOT NULL DEFAULT 1
            );
            CREATE TABLE IF NOT EXISTS hashes (
                digest BLOB NOT NULL,
                hashfn INTEGER NOT NULL,
                blobid INTEGER NOT NULL,
                PRIMARY KEY (digest, hashfn)
            ) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS meta (
                key TEXT PRIMARY KEY,
                value BLOB NOT NULL
            );",
        )
        .map_err(backend)?;
        scope::initialize(&db)?;
        let policy = match policy {
            Some(policy) => {
                let [hashes, on_demand] = policy.codes();
                db.execute(
                    "INSERT INTO meta (key, value) VALUES ('hashes', ?1), ('on-demand', ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value
                     WHERE meta.value IS NOT excluded.value",
                    (hashes.as_bytes(), on_demand.as_bytes()),
                )
                .map_err(backend)?;
                policy
            }
            None => recorded_policy(&db)?.unwrap_or_default(),
        };
        Self::from_connection(db, policy, false)
    }

    fn from_connection(
        db: Connection,
        policy: Sha256Policy,
        read_only: bool,
    ) -> Result<Self, Error> {
        let mut readers = Vec::new();
        if let Some(path) = db.path() {
            let count = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
            for _ in 0..count {
                let reader = Connection::open_read_only(&path).map_err(backend)?;
                reader
                    .execute_batch("PRAGMA cache_size = -512;")
                    .map_err(backend)?;
                // Load the schema once rather than on a burst of first reads.
                drop(reader.prepare(SELECT_DATA).map_err(backend)?);
                readers.push(Mutex::new(reader));
            }
        }
        Ok(Self {
            db: Mutex::new(db),
            readers,
            waiting: Mutex::default(),
            policy,
            read_only,
        })
    }

    /// Memory-map up to `bytes` of the database file for pooled reads
    /// (`PRAGMA mmap_size` on each read-only connection); 0 turns it off.
    ///
    /// Off by default. Mapped reads skip read(2), so syscall I/O accounting
    /// no longer sees them, and an I/O error on a mapped page can raise
    /// SIGBUS instead of returning an error. In-memory stores and writes are
    /// unaffected.
    pub fn set_mmap_size(&self, bytes: u64) -> Result<(), Error> {
        for reader in &self.readers {
            reader
                .lock()
                .unwrap()
                .execute_batch(&format!("PRAGMA mmap_size = {bytes};"))
                .map_err(backend)?;
        }
        Ok(())
    }

    /// The connection.
    fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap()
    }

    fn reader(&self) -> MutexGuard<'_, Connection> {
        if self.readers.is_empty() {
            self.db()
        } else {
            READER.with(|i| self.readers[i % self.readers.len()].lock().unwrap())
        }
    }

    /// When this store gives a block its SHA-256 row.
    pub fn policy(&self) -> Sha256Policy {
        self.policy
    }

    /// Read up to 128 blocks from a single snapshot, checking every found CID.
    ///
    /// Missing or unsupported keys yield `None` in input order. A corrupt
    /// block or more than 16 MiB of returned payload fails the whole batch.
    pub fn get_many(&self, keys: &[Cid]) -> Result<Vec<Option<Fact>>, Error> {
        if keys.len() > BATCH_KEYS {
            return Err(backend(BatchLimit));
        }
        let mut remaining = BATCH_BYTES;
        let bytes = {
            let db = self.reader();
            let tx = Transaction::deferred(&db).map_err(backend)?;
            let mut q = tx.prepare("SELECT storage, CASE WHEN octet_length(data) <= ?3 THEN data END,
                octet_length(data) FROM hashes JOIN blobs USING (blobid) WHERE digest = ?1 AND hashfn = ?2").map_err(backend)?;
            let rows = keys
                .iter()
                .map(|key| {
                    if key.raw_blake3().is_none() && key.raw_sha256().is_none() {
                        return Ok(None);
                    }
                    let row = q
                        .query_row_with(
                            (key.digest(), key.hash().0 as i64, remaining as i64),
                            |r| {
                                let storage: String = r.column(0)?;
                                Ok(if !storage.is_empty() {
                                    Err(backend(UnknownStorage { storage }))
                                } else if column_size(r, 2)? as usize > remaining {
                                    Err(backend(BatchLimit))
                                } else {
                                    Ok(r.column::<Bytes>(1)?)
                                })
                            },
                        )
                        .map_err(backend)?
                        .transpose()?;
                    remaining -= row.as_ref().map_or(0, Bytes::len);
                    Ok(row)
                })
                .collect::<Result<Vec<_>, Error>>()?;
            drop(q);
            tx.commit().map_err(backend)?;
            rows
        };
        // Hash after releasing the read handle; verification in different
        // calling threads can overlap. No unchecked prefix escapes on failure.
        keys.iter()
            .zip(bytes)
            .map(|(key, bytes)| Ok(bytes.map(|b| Fact::new(*key, b)).transpose()?))
            .collect()
    }

    /// Hash and atomically store up to 128 raw blocks and 16 MiB of payload.
    ///
    /// The returned raw BLAKE3 CIDs retain input order, including duplicates.
    /// Each input is hashed even if its bytes are already indexed.
    ///
    /// Use [`Put::put_many`] for an owned batch without these size limits.
    ///
    /// ```compile_fail
    /// use covalence_cas_sqlite::SimpleSqliteCas;
    ///
    /// let _ = SimpleSqliteCas::put_many;
    /// ```
    pub fn put_batch(&self, blocks: &[Bytes]) -> Result<Vec<Cid>, Error> {
        self.require_write()?;
        if blocks.len() > BATCH_KEYS
            || blocks
                .iter()
                .try_fold(BATCH_BYTES, |left, b| left.checked_sub(b.len()))
                .is_none()
        {
            return Err(backend(BatchLimit));
        }
        let writes: Vec<_> = blocks
            .iter()
            .map(|bytes| BlockWrite {
                blake3: Blake3::of(bytes),
                sha256: (self.policy == Sha256Policy::Always)
                    .then(|| storage::Sha256::digest_of(bytes)),
                data: bytes.clone(),
            })
            .collect();
        let db = self.db();
        let tx = Transaction::immediate(&db).map_err(backend)?;
        for write in &writes {
            write.store(&tx).map_err(backend)?;
        }
        tx.commit().map_err(backend)?;
        Ok(writes.iter().map(|w| w.blake3.into()).collect())
    }

    /// Adds a SHA-256 row for every inline block that lacks one, whatever the
    /// policy; returns how many it added.
    pub fn index_sha256(&self) -> Result<usize, Error> {
        self.require_write()?;
        let db = self.db();
        db.execute(
            "INSERT OR IGNORE INTO hashes (digest, hashfn, blobid)
                SELECT hash(?1, data), ?1, blobid FROM blobs
                WHERE storage = '' AND data IS NOT NULL AND blobid NOT IN
                    (SELECT blobid FROM hashes WHERE hashfn = ?1)",
            (Multicodec::SHA2_256.0 as i64,),
        )
        .map_err(backend)?;
        usize::try_from(db.changes()).map_err(backend)
    }

    /// The `blobid`s of inline blocks with a digest that does not match their
    /// bytes, in increasing order, hashing each inline block once per digest.
    /// Fails with a backend error if a digest's hash function is not one
    /// `hash` computes.
    pub fn verify(&self) -> Result<Vec<i64>, Error> {
        self.db()
            .prepare(
                "SELECT DISTINCT blobid FROM hashes JOIN blobs USING (blobid)
                WHERE storage = '' AND digest IS NOT hash(hashfn, data)
                ORDER BY blobid",
            )
            .and_then(|mut query| query.rows(())?.map(|row| row.column(0)).collect())
            .map_err(backend)
    }

    /// The database's id, if one was set.
    pub fn id(&self) -> Result<Option<O256>, Error> {
        let id = self
            .db()
            .prepare("SELECT value FROM meta WHERE key = 'id'")
            .and_then(|mut query| query.query_row_with((), |row| row.column(0)))
            .map_err(backend)?;
        Ok(id.map(O256::from_array))
    }

    /// Names the database with `id`, replacing any earlier one.
    pub fn set_id(&self, id: O256) -> Result<(), Error> {
        self.require_write()?;
        self.db()
            .execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('id', ?1)",
                (id.as_bytes(),),
            )
            .map_err(backend)?;
        Ok(())
    }

    /// The inline bytes of the blob with `digest` under `hash`.
    fn select(&self, hash: Multicodec, digest: &[u8]) -> Result<Option<Bytes>, Error> {
        let blob = self
            .reader()
            .prepare(SELECT_DATA)
            .and_then(|mut query| {
                query.query_row_with((digest, hash.0 as i64), |row| {
                    let storage: String = row.column(0)?;
                    Ok(if storage.is_empty() {
                        Ok(row.column::<Bytes>(1)?)
                    } else {
                        Err(UnknownStorage { storage })
                    })
                })
            })
            .map_err(backend)?;
        blob.map(|blob| blob.map_err(backend)).transpose()
    }

    /// The id of the inline blob under `digest`, or `None` if missing,
    /// without reading its payload.
    fn find_blob(db: &Connection, hash: Multicodec, digest: &[u8]) -> Result<Option<i64>, Error> {
        let mut query = db.prepare(SELECT_BLOB).map_err(backend)?;
        Self::lookup_blob(&mut query, hash, digest)
    }

    fn lookup_blob(
        query: &mut Statement,
        hash: Multicodec,
        digest: &[u8],
    ) -> Result<Option<i64>, Error> {
        let found = query
            .query_row_with((digest, hash.0 as i64), |row| {
                Ok((row.column::<i64>(0)?, row.column::<String>(1)?))
            })
            .map_err(backend)?;
        let Some((blobid, storage)) = found else {
            return Ok(None);
        };
        if !storage.is_empty() {
            return Err(backend(UnknownStorage { storage }));
        }
        Ok(Some(blobid))
    }

    /// Opens the inline blob under `digest` for incremental reads, or `None`
    /// if missing. Reads through it load only the bytes asked for.
    fn open_blob<'a>(
        db: &'a Connection,
        hash: Multicodec,
        digest: &[u8],
    ) -> Result<Option<Blob<'a>>, Error> {
        let Some(blobid) = Self::find_blob(db, hash, digest)? else {
            return Ok(None);
        };
        db.blob_open("blobs", "data", blobid)
            .map(Some)
            .map_err(backend)
    }

    /// Check the hash index and storage without reading the blob payload.
    fn contains(&self, hash: Multicodec, digest: &[u8]) -> Result<bool, Error> {
        Ok(Self::find_blob(&self.reader(), hash, digest)?.is_some())
    }

    /// The size of the inline blob under `digest`, not checked.
    fn select_size(&self, hash: Multicodec, digest: &[u8]) -> Result<Option<u64>, Error> {
        let found = self
            .reader()
            .prepare(
                "SELECT storage, CASE typeof(data) WHEN 'blob' THEN length(data)
                 WHEN 'text' THEN octet_length(data) END FROM hashes JOIN blobs USING (blobid)
             WHERE digest = ?1 AND hashfn = ?2",
            )
            .and_then(|mut q| {
                q.query_row_with((digest, hash.0 as i64), |row| {
                    let storage: String = row.column(0)?;
                    Ok(if storage.is_empty() {
                        Ok(u64::from(column_size(row, 1)?))
                    } else {
                        Err(UnknownStorage { storage })
                    })
                })
            })
            .map_err(backend)?;
        found.transpose().map_err(backend)
    }

    /// Up to `len` bytes from `start` of the inline blob under `digest`, not
    /// checked.
    fn select_range(
        &self,
        hash: Multicodec,
        digest: &[u8],
        start: u64,
        len: u64,
    ) -> Result<Option<Bytes>, Error> {
        let db = self.reader();
        // Keep the hash lookup and rowid open on the same snapshot.
        // Collection can delete a rowid and a concurrent writer can reuse it.
        let tx = Transaction::deferred(&db).map_err(backend)?;
        let Some(mut blob) = Self::open_blob(&tx, hash, digest)? else {
            return Ok(None);
        };
        let size = blob.len() as u64;
        let first = start.min(size);
        let mut bytes = vec![0; len.min(size - first) as usize];
        blob.read_at_exact(&mut bytes, first as usize)
            .map_err(backend)?;
        Ok(Some(bytes.into()))
    }

    /// Stores `data` unless a blob has its BLAKE3 digest, and adds a SHA-256
    /// row if `sha256` is given, in one write transaction.
    fn insert(&self, write: BlockWrite) -> Result<(), Error> {
        self.require_write()?;
        let mut queue = self.waiting.lock().unwrap();
        let first = if let Some(pending) = queue.as_mut() {
            let (tx, rx) = mpsc::channel();
            pending.push_back((write, tx));
            drop(queue);
            match rx.recv().expect("active SQLite writer") {
                Turn::Finished(result) => return result.map_err(backend),
                Turn::Commit(write) => write,
            }
        } else {
            *queue = Some(VecDeque::new());
            drop(queue);
            write
        };
        let mut group = Vec::new();
        {
            let mut queue = self.waiting.lock().unwrap();
            let queue = queue.as_mut().unwrap();
            let mut bytes = first.data.len();
            while group.len() < 63
                && let Some((next, _)) = queue.front()
            {
                bytes = bytes.saturating_add(next.data.len());
                if bytes > 4 << 20 {
                    break;
                }
                group.push(queue.pop_front().unwrap());
            }
        }
        let result = (|| {
            let db = self.db();
            let tx = Transaction::immediate(&db)?;
            first.store(&tx)?;
            for (write, _) in &group {
                write.store(&tx)?;
            }
            tx.commit()
        })()
        .map_err(Arc::new);
        let mut queue = self.waiting.lock().unwrap();
        if let Some((next, sender)) = queue.as_mut().unwrap().pop_front() {
            sender.send(Turn::Commit(next)).expect("waiting writer");
        } else {
            *queue = None;
        }
        drop(queue);
        for (_, sender) in group {
            sender
                .send(Turn::Finished(result.clone()))
                .expect("waiting writer");
        }
        result.map_err(backend)
    }
}

impl BlockWrite {
    fn store(&self, tx: &Connection) -> sqlite::Result<()> {
        self.store_block(tx, true).map(|_| ())
    }

    fn store_block(&self, tx: &Connection, durable: bool) -> sqlite::Result<i64> {
        let blake3 = self.blake3.digest();
        let found = tx
            .prepare("SELECT blobid FROM hashes WHERE digest = ?1 AND hashfn = ?2")?
            .query_row_with((blake3, Multicodec::BLAKE3.0 as i64), |row| row.column(0))?;
        let blobid: i64 = match found {
            Some(blobid) => {
                if durable {
                    tx.prepare(
                        "UPDATE blobs SET arena_root = 1 WHERE blobid = ?1 AND arena_root = 0",
                    )?
                    .execute((blobid,))?;
                }
                blobid
            }
            None => {
                tx.prepare("INSERT INTO blobs (data, arena_root) VALUES (?1, ?2)")?
                    .execute((self.data.as_ref(), durable))?;
                let blobid = tx.last_insert_rowid();
                add_row(tx, blake3, Multicodec::BLAKE3, blobid)?;
                blobid
            }
        };
        if let Some(sha256) = &self.sha256 {
            add_row(tx, sha256, Multicodec::SHA2_256, blobid)?;
        }
        Ok(blobid)
    }
}

/// Maps `digest` under `hash` to `blobid`, unless it maps somewhere already.
fn add_row(db: &Connection, digest: &[u8], hash: Multicodec, blobid: i64) -> sqlite::Result<()> {
    db.prepare("INSERT OR IGNORE INTO hashes (digest, hashfn, blobid) VALUES (?1, ?2, ?3)")?
        .execute((digest, hash.0 as i64, blobid))?;
    Ok(())
}

/// Keep SQLite's pointer map in a new database, so a read can skip to the
/// page it needs in a long block instead of following the block's chain of
/// overflow pages from its start.
///
/// It takes effect only before the first table is created, and before
/// `journal_mode = WAL` writes a new file's header.
const POINTER_MAP: &str = "PRAGMA auto_vacuum = INCREMENTAL;";

/// A file database in WAL mode, with a pointer map if this call creates it.
fn open_file(path: &Path) -> Result<Connection, Error> {
    let db = Connection::open(path).map_err(backend)?;
    retry_busy(|| init_pointer_map(&db)).map_err(backend)?;
    retry_busy(|| db.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;"))
        .map_err(backend)?;
    Ok(db)
}

/// How long [`retry_busy`] keeps trying, matching the connection busy timeout.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// `step`, tried again while it fails with `SQLITE_BUSY`, for up to
/// [`BUSY_TIMEOUT`].
///
/// Connections opening a new file at once can each hold a shared lock while
/// asking for a write lock. SQLite then fails one with `SQLITE_BUSY` at once
/// rather than wait for a lock it could never get. That one has released its
/// locks, so trying again after the other finishes succeeds.
fn retry_busy<T>(mut step: impl FnMut() -> sqlite::Result<T>) -> sqlite::Result<T> {
    let deadline = Instant::now() + BUSY_TIMEOUT;
    let mut pause = Duration::from_millis(1);
    loop {
        match step() {
            Err(error)
                if error.code().primary() == ResultCode::BUSY
                    && Instant::now() + pause < deadline =>
            {
                std::thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(50));
            }
            result => return result,
        }
    }
}

/// Ask for a pointer map if the database has no pages yet, and leave any
/// existing database's `auto_vacuum` mode as it is.
///
/// - On an existing `FULL` database the pragma would switch it to
///   `INCREMENTAL`, so a database with pages is left alone.
/// - An empty database is checked again inside a read transaction. Its shared
///   lock keeps any other connection from creating the database before the
///   pragma runs. A write transaction would not do: starting one creates the
///   database at once, with no map.
fn init_pointer_map(db: &Connection) -> sqlite::Result<()> {
    let pages = || {
        db.query_row_with("PRAGMA page_count", (), |row| row.column::<i64>(0))
            .and_then(require_row)
    };
    if pages()? > 0 {
        return Ok(());
    }
    let tx = Transaction::deferred(db)?;
    if pages()? == 0 {
        db.execute_batch(POINTER_MAP)?;
    }
    tx.commit()
}

/// The policy recorded in `meta`, if any.
fn recorded_policy(db: &Connection) -> Result<Option<Sha256Policy>, Error> {
    let codes = |key: &str| -> Result<Option<String>, Error> {
        let codes: Option<Vec<u8>> = db
            .query_row_with("SELECT value FROM meta WHERE key = ?1", (key,), |row| {
                row.column(0)
            })
            .map_err(backend)?;
        Ok(codes.map(|codes| String::from_utf8_lossy(&codes).into_owned()))
    };
    let (Some(hashes), on_demand) = (codes("hashes")?, codes("on-demand")?) else {
        return Ok(None);
    };
    let on_demand = on_demand.unwrap_or_default();
    Sha256Policy::from_codes([&hashes, &on_demand])
        .map(Some)
        .ok_or_else(|| backend(UnknownHashes { hashes, on_demand }))
}

/// Registers `hash(code, data)`: the digest of `data` under the hash function
/// with multicodec `code`, or null for null data. An error for a code
/// [`Multicodec::digest`] does not compute.
fn add_hash_function(db: &Connection) -> sqlite::Result<()> {
    db.register_deterministic_function("hash", 2, |args| {
        let code = args.integer(0)?;
        let Some(data) = args.bytes(1)? else {
            return Ok(sqlite::Value::Null);
        };
        Multicodec(code as u64)
            .digest(data)
            .map(sqlite::Value::Blob)
            .ok_or_else(|| {
                sqlite::Error::with_message(
                    ResultCode::MISMATCH,
                    format!("unknown hash function {code:#x}"),
                )
            })
    })
}

fn require_row<T>(row: Option<T>) -> sqlite::Result<T> {
    row.ok_or_else(|| sqlite::Error::with_message(ResultCode::DONE, "query returned no rows"))
}

fn column_size(row: &mut sqlite::StepResult<'_>, index: usize) -> sqlite::Result<u32> {
    u32::try_from(row.column::<i64>(index)?)
        .map_err(|_| sqlite::Error::with_message(ResultCode::MISMATCH, "invalid blob length"))
}

fn backend(error: impl std::error::Error + Send + Sync + 'static) -> Error {
    Error::Backend {
        source: error.into(),
    }
}

impl Get<Blake3> for SimpleSqliteCas {
    fn get_unchecked(&self, key: &Blake3) -> Result<Option<Bytes>, Error> {
        self.select(Multicodec::BLAKE3, key.digest())
    }

    fn size_unchecked(&self, key: &Blake3) -> Result<Option<u64>, Error> {
        self.select_size(Multicodec::BLAKE3, key.digest())
    }

    fn get_range_unchecked(
        &self,
        key: &Blake3,
        start: u64,
        len: u64,
    ) -> Result<Option<Bytes>, Error> {
        self.select_range(Multicodec::BLAKE3, key.digest(), start, len)
    }

    /// The bytes under `key`, checked against it.
    fn get(&self, key: &Blake3) -> Result<Option<Bytes>, Error> {
        Ok(self.get_fact(key)?.map(|fact| fact.bytes().clone()))
    }
}

impl Get<Sha256> for SimpleSqliteCas {
    fn get_unchecked(&self, key: &Sha256) -> Result<Option<Bytes>, Error> {
        self.select(Multicodec::SHA2_256, key.digest())
    }

    fn size_unchecked(&self, key: &Sha256) -> Result<Option<u64>, Error> {
        self.select_size(Multicodec::SHA2_256, key.digest())
    }

    fn get_range_unchecked(
        &self,
        key: &Sha256,
        start: u64,
        len: u64,
    ) -> Result<Option<Bytes>, Error> {
        self.select_range(Multicodec::SHA2_256, key.digest(), start, len)
    }

    /// The bytes under `key`, checked against it.
    fn get(&self, key: &Sha256) -> Result<Option<Bytes>, Error> {
        Ok(self.get_fact(key)?.map(|fact| fact.bytes().clone()))
    }
}

impl Get for SimpleSqliteCas {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        if let Some(key) = key.raw_blake3() {
            self.get_unchecked(&key)
        } else {
            key.raw_sha256()
                .map_or(Ok(None), |key| self.get_unchecked(&key))
        }
    }

    fn size_unchecked(&self, key: &Cid) -> Result<Option<u64>, Error> {
        if let Some(key) = key.raw_blake3() {
            self.size_unchecked(&key)
        } else {
            key.raw_sha256()
                .map_or(Ok(None), |key| self.size_unchecked(&key))
        }
    }

    fn get_range_unchecked(&self, key: &Cid, start: u64, len: u64) -> Result<Option<Bytes>, Error> {
        if let Some(key) = key.raw_blake3() {
            self.get_range_unchecked(&key, start, len)
        } else {
            key.raw_sha256()
                .map_or(Ok(None), |key| self.get_range_unchecked(&key, start, len))
        }
    }

    /// The bytes under `key`, checked against it.
    fn get(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        if let Some(key) = key.raw_blake3() {
            self.get(&key)
        } else {
            key.raw_sha256().map_or(Ok(None), |key| self.get(&key))
        }
    }
}

impl AsyncGet for SimpleSqliteCas {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }

    fn asize_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<u64>> {
        ready(self.size_unchecked(key))
    }

    fn aget_range_unchecked<'a>(
        &'a self,
        key: &'a Cid,
        start: u64,
        len: u64,
    ) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_range_unchecked(key, start, len))
    }

    fn aget<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get(key))
    }
}

impl AsyncGet<Sha256> for SimpleSqliteCas {
    fn aget_unchecked<'a>(&'a self, key: &'a Sha256) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }

    fn asize_unchecked<'a>(&'a self, key: &'a Sha256) -> CasFuture<'a, Option<u64>> {
        ready(self.size_unchecked(key))
    }

    fn aget_range_unchecked<'a>(
        &'a self,
        key: &'a Sha256,
        start: u64,
        len: u64,
    ) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_range_unchecked(key, start, len))
    }

    fn aget<'a>(&'a self, key: &'a Sha256) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get(key))
    }
}

impl Put<Blake3> for SimpleSqliteCas {
    /// Also adds the SHA-256 row under [`Sha256Policy::Always`].
    fn put(&self, bytes: Bytes) -> Result<Blake3, Error> {
        self.put_fact(Fact::of(bytes))
    }

    /// Stores `fact` without hashing it again; also adds the SHA-256 row
    /// under [`Sha256Policy::Always`].
    fn put_fact(&self, fact: Fact<Blake3>) -> Result<Blake3, Error> {
        let sha256 =
            (self.policy == Sha256Policy::Always).then(|| storage::Sha256::digest_of(fact.bytes()));
        self.insert(BlockWrite {
            blake3: *fact.claim(),
            sha256,
            data: fact.bytes().clone(),
        })?;
        Ok(*fact.claim())
    }
}

impl Put<Sha256> for SimpleSqliteCas {
    /// Stores the block once, with both rows; unsupported under
    /// [`Sha256Policy::Never`].
    fn put(&self, bytes: Bytes) -> Result<Sha256, Error> {
        if self.policy == Sha256Policy::Never {
            return Err(Op::Put.unsupported());
        }
        let fact = Fact::<Sha256>::of(bytes);
        let blake3 = Blake3::of(fact.bytes());
        self.insert(BlockWrite {
            blake3,
            sha256: Some(*fact.claim().digest()),
            data: fact.bytes().clone(),
        })?;
        Ok(*fact.claim())
    }
}

impl Put for SimpleSqliteCas {
    fn put(&self, bytes: Bytes) -> Result<Cid, Error> {
        Ok(Put::<Blake3>::put(self, bytes)?.into())
    }

    /// Stores a BLAKE3 `fact` without hashing; puts any other.
    fn put_fact(&self, fact: Fact) -> Result<Cid, Error> {
        match fact.raw_blake3() {
            Some(fact) => Ok(self.put_fact(fact)?.into()),
            None => self.put(fact.bytes().clone()),
        }
    }
    /// Stores every value in one write transaction; also adds each SHA-256
    /// row under [`Sha256Policy::Always`].
    fn put_many(&self, values: Vec<Bytes>) -> Result<Vec<Cid>, Error> {
        self.require_write()?;
        let writes: Vec<_> = values
            .into_iter()
            .map(|data| BlockWrite {
                blake3: Blake3::of(&data),
                sha256: (self.policy == Sha256Policy::Always)
                    .then(|| storage::Sha256::digest_of(&data)),
                data,
            })
            .collect();
        let db = self.db();
        let tx = Transaction::immediate(&db).map_err(backend)?;
        for write in &writes {
            write.store(&tx).map_err(backend)?;
        }
        tx.commit().map_err(backend)?;
        Ok(writes.iter().map(|w| w.blake3.into()).collect())
    }
}

impl AsyncPut for SimpleSqliteCas {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }

    fn aput_fact(&self, fact: Fact) -> CasFuture<'_, Cid> {
        ready(self.put_fact(fact))
    }
}

impl AsyncPut<Sha256> for SimpleSqliteCas {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Sha256> {
        ready(self.put(bytes))
    }
}

impl Cas for SimpleSqliteCas {
    fn scope_storage(&self) -> Option<&dyn covalence_cas_trait::ScopeStorage> {
        Some(self)
    }

    /// Check the hash index and block storage without reading the payload.
    ///
    /// - BLAKE3 and indexed SHA-256 CIDs match regardless of codec.
    /// - Missing keys, unsupported hashes and dangling index rows return false.
    /// - Payload corruption is not checked; unknown storage is a backend error.
    fn has(&self, key: &Cid) -> Result<bool, Error> {
        if key.raw_blake3().is_none() && key.raw_sha256().is_none() {
            return Ok(false);
        }
        self.contains(key.hash(), key.digest())
    }

    /// Probe up to 1,024 keys per read transaction, preserving order and duplicates.
    fn missing(&self, keys: &[Cid]) -> Result<Vec<Cid>, Error> {
        let mut missing = Vec::new();
        for chunk in keys.chunks(1024) {
            let db = self.reader();
            let tx = Transaction::deferred(&db).map_err(backend)?;
            let mut query = tx.prepare(SELECT_BLOB).map_err(backend)?;
            for key in chunk {
                if (key.raw_blake3().is_none() && key.raw_sha256().is_none())
                    || Self::lookup_blob(&mut query, key.hash(), key.digest())?.is_none()
                {
                    missing.push(*key);
                }
            }
            drop(query);
            tx.commit().map_err(backend)?;
        }
        Ok(missing)
    }

    /// The name `sqlite` and the database's id as hex, or null if unset.
    fn info(&self) -> Result<Value, Error> {
        let id = match self.id()? {
            Some(id) => Value::String(id.to_string()),
            None => Value::Null,
        };
        Ok(map([("name", Value::String("sqlite".into())), ("id", id)]))
    }

    fn stats(&self) -> Result<Value, Error> {
        let (blocks, bytes) = self
            .db()
            .query_row_with(
                "SELECT COUNT(*), COALESCE(SUM(LENGTH(data)), 0) FROM blobs",
                (),
                |row| Ok((row.column(0)?, row.column(1)?)),
            )
            .and_then(require_row)
            .map_err(backend)?;
        Ok(map([
            ("blocks", Value::Integer(blocks)),
            ("bytes", Value::Integer(bytes)),
        ]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existence_checks_cannot_read_payloads() -> Result<(), Error> {
        use covalence_lib_cid::Format;

        let store = SimpleSqliteCas::open_in_memory()?;
        let cid: Cid = store.put(vec![7; 8 << 20].into())?;
        let empty: Cid = store.put(Bytes::new())?;
        let unindexed: Cid = store.put("not indexed".into())?;
        let unindexed_sha: Cid = Sha256::of(b"not indexed").into();
        let sha256: Sha256 = store.put("indexed".into())?;
        let sha256: Cid = sha256.into();
        let drisl = Cid::new(Format::DRISL_BLAKE3, cid.digest()).unwrap();
        let unsupported = Cid::new(Format::GIT_SHA1, &[0; 20]).unwrap();
        let missing: Cid = Blake3::of(b"missing").into();
        store
            .db()
            .execute_batch("ALTER TABLE blobs RENAME COLUMN data TO hidden_data")
            .map_err(backend)?;
        // Exercise the public API through the shared-store forwarding boundary.
        let store = store.into_dyn();
        assert!(store.has(&cid)?);
        assert!(store.has(&empty)?);
        assert!(store.has(&sha256)?);
        assert!(store.has(&drisl)?);
        assert!(store.has(&unindexed)?);
        assert!(!store.has(&unindexed_sha)?);
        assert!(!store.has(&unsupported)?);
        assert!(!store.has(&missing)?);
        assert_eq!(
            store.missing(&[cid, missing, empty, missing, sha256])?,
            vec![missing, missing]
        );
        // Verify that a query which needs the payload does fail.
        assert!(matches!(
            store.get_unchecked(&cid),
            Err(Error::Backend { .. })
        ));
        Ok(())
    }

    #[test]
    fn new_databases_keep_a_pointer_map() -> Result<(), Error> {
        let store = SimpleSqliteCas::open_in_memory()?;
        let mode: i64 = store
            .db()
            .query_row_with("PRAGMA auto_vacuum", (), |row| row.column(0))
            .and_then(require_row)
            .map_err(backend)?;
        assert_eq!(mode, 2, "incremental");
        Ok(())
    }

    #[test]
    fn dangling_hash_rows_are_missing() -> Result<(), Error> {
        let store = SimpleSqliteCas::open_in_memory()?;
        let cid: Cid = store.put("gone".into())?;
        store
            .db()
            .execute("DELETE FROM blobs", ())
            .map_err(backend)?;
        assert!(!store.has(&cid)?);
        assert_eq!(store.missing(&[cid])?, vec![cid]);
        Ok(())
    }
}
