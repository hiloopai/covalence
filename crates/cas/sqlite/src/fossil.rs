use std::{
    collections::HashSet,
    path::Path,
    sync::{Arc, Mutex},
};

use covalence_cas_trait::{
    AsyncGet, AsyncPut, Cas, CasFuture, Error, Get, GetExt, Op, Put, map, ready,
};
use covalence_lib_cid::{Blake3, Cid, Format, Multicodec, Sha256};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::Snafu;
use covalence_lib_sqlite::{Connection, Statement};

use crate::fossil_format::{apply, compress, inflate};

const APPLICATION_ID: i64 = 0x43464341;
const VERSION: i64 = 1;
const HASH_TABLE: &str = "CREATE TABLE covalence_hash (
    digest BLOB NOT NULL, hashfn INTEGER NOT NULL, rid INTEGER NOT NULL,
    PRIMARY KEY (digest, hashfn)
) WITHOUT ROWID;
CREATE INDEX covalence_hash_rid ON covalence_hash (rid, hashfn);";
const REPOSITORY_HASH_TABLE: &str = "CREATE TEMP TABLE covalence_hash (
    digest BLOB NOT NULL, hashfn INTEGER NOT NULL, uuid TEXT NOT NULL,
    PRIMARY KEY (digest, hashfn)
) WITHOUT ROWID;
CREATE INDEX temp.covalence_hash_uuid ON covalence_hash (uuid, hashfn);";

/// An invalid database, artifact encoding, or decoding limit.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
pub enum FossilError {
    /// The database is not a supported store or Fossil repository.
    #[snafu(display("unsupported SQLite database: {reason}"))]
    Database {
        /// Why the format was rejected.
        reason: &'static str,
    },
    /// Compressed data or a delta chain is malformed.
    #[snafu(display("corrupt Fossil artifact: {reason}"))]
    Corrupt {
        /// Which encoding rule failed.
        reason: &'static str,
    },
    /// A blob, compressed payload, delta program, or chain exceeds a limit.
    #[snafu(display("Fossil artifact exceeds the configured size or delta depth limit"))]
    Limit,
    /// Compression or decompression failed.
    #[snafu(context(false), display("Fossil compression: {source}"))]
    Compression {
        /// The codec's error.
        source: std::io::Error,
    },
}

/// A compressed SQLite store using Fossil's artifact and delta encodings.
///
/// Native stores write fulltexts and index BLAKE3. [`Self::put_as`] adds an
/// alias for SHA-1, SHA-256 or SHA3-256 without duplicating the payload.
/// [`Self::open_repository`] reads actual Fossil repositories without changing
/// them. See the [crate documentation](crate) for the compatibility boundary.
///
/// One mutex protects one connection. Async methods block on the sync methods.
pub struct FossilCas {
    db: Mutex<Database>,
    repository: bool,
    read_only: bool,
    max_blob_size: usize,
    max_delta_depth: usize,
}

struct Database {
    connection: Arc<Connection>,
    find_uuid: Option<Statement>,
    find_alias: Statement,
    metadata: Statement,
    payload: Statement,
    size: Statement,
    insert_blob: Option<Statement>,
    insert_alias: Option<Statement>,
    index: Statement,
}

impl Database {
    fn new(
        connection: Arc<Connection>,
        repository: bool,
        read_only: bool,
    ) -> covalence_lib_sqlite::Result<Self> {
        let (aliases, identity) = if repository {
            ("temp.covalence_hash", "uuid")
        } else {
            ("main.covalence_hash", "rid")
        };
        Ok(Self {
            find_uuid: if repository { Some(connection.prepare("SELECT rid FROM main.blob WHERE uuid = ?1 AND size >= 0 AND content IS NOT NULL")?) } else { None },
            find_alias: connection.prepare(&format!("SELECT rid FROM {aliases} JOIN main.blob USING ({identity}) WHERE digest = ?1 AND hashfn = ?2 AND size >= 0 AND content IS NOT NULL"))?,
            metadata: connection.prepare("SELECT size, srcid, content IS NULL, length(content) FROM main.blob LEFT JOIN main.delta USING (rid) WHERE rid = ?1")?,
            payload: connection.prepare("SELECT content FROM main.blob WHERE rid = ?1")?,
            size: connection.prepare("SELECT size FROM main.blob WHERE rid = ?1")?,
            insert_blob: if read_only { None } else { Some(connection.prepare("INSERT INTO main.blob (size, content) VALUES (?1, ?2) RETURNING rid")?) },
            insert_alias: if read_only && !repository {
                None
            } else if repository {
                Some(connection.prepare("INSERT INTO temp.covalence_hash (digest, hashfn, uuid)
                    SELECT ?1, ?2, uuid FROM main.blob WHERE rid = ?3
                    ON CONFLICT (digest, hashfn) DO UPDATE SET uuid = excluded.uuid
                    WHERE NOT EXISTS (SELECT 1 FROM main.blob
                        WHERE uuid = covalence_hash.uuid AND size >= 0 AND content IS NOT NULL)
                    RETURNING 1")?)
            } else {
                Some(connection.prepare("INSERT OR IGNORE INTO main.covalence_hash (digest, hashfn, rid) VALUES (?1, ?2, ?3) RETURNING 1")?)
            },
            index: connection.prepare(&format!("SELECT rid FROM main.blob WHERE size >= 0 AND content IS NOT NULL AND NOT EXISTS (SELECT 1 FROM {aliases} h WHERE h.{identity} = blob.{identity} AND h.hashfn = ?1) ORDER BY rid"))?,
            connection,
        })
    }
}

impl std::ops::Deref for Database {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.connection
    }
}

// All connection and statement values are private to the store. Its outer
// mutex protects this entire transaction, including all uses of owned queries.
struct Transaction {
    connection: Arc<Connection>,
    active: bool,
}
impl Transaction {
    fn new(connection: &Arc<Connection>, immediate: bool) -> Result<Self, Error> {
        connection
            .execute_batch(if immediate {
                "BEGIN IMMEDIATE"
            } else {
                "BEGIN"
            })
            .map_err(backend)?;
        Ok(Self {
            connection: Arc::clone(connection),
            active: true,
        })
    }
    fn commit(mut self) -> Result<(), Error> {
        self.connection.execute_batch("COMMIT").map_err(backend)?;
        self.active = false;
        Ok(())
    }
}
impl Drop for Transaction {
    fn drop(&mut self) {
        if self.active {
            let _ = self.connection.execute_batch("ROLLBACK");
        }
    }
}
impl std::ops::Deref for Transaction {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.connection
    }
}

impl FossilCas {
    /// Creates a native store in memory.
    pub fn open_in_memory() -> Result<Self, Error> {
        Self::native(Connection::open_in_memory().map_err(backend)?, false)
    }

    /// Opens or creates a native compressed store at `path`.
    ///
    /// Rejects other nonempty SQLite databases before changing their schema or
    /// journal mode. Files use WAL and `synchronous = NORMAL`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let store = Self::native(Connection::open(path).map_err(backend)?, false)?;
        store
            .db
            .lock()
            .unwrap()
            .execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")
            .map_err(backend)?;
        Ok(store)
    }

    /// Opens an existing native compressed store without database write access.
    ///
    /// Validates the format without creating tables, changing journal settings,
    /// or updating metadata. Puts and [`Self::index_hash`] return
    /// [`Error::Unsupported`]. Use [`Self::open_repository`] for an actual
    /// Fossil repository and its in-memory alias index.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::native(Connection::open_read_only(path).map_err(backend)?, true)
    }

    /// Opens an existing Fossil repository read-only, without creating a file.
    ///
    /// - SHA-1 and SHA3-256 CIDs look up Fossil's native artifact IDs.
    /// - [`Self::index_hash`] adds other aliases in memory for this handle.
    /// - All puts return [`Error::Unsupported`].
    /// - Private and shunned artifacts present locally are readable; this is
    ///   raw local access, without Fossil's network or checkout policies.
    pub fn open_repository(path: impl AsRef<Path>) -> Result<Self, Error> {
        let db = Arc::new(Connection::open_read_only(path).map_err(backend)?);
        db.prepare("SELECT rid, size, uuid, content FROM blob LIMIT 0")
            .map_err(backend)?;
        db.prepare("SELECT rid, srcid FROM delta LIMIT 0")
            .map_err(backend)?;
        db.prepare("SELECT name, value FROM config LIMIT 0")
            .map_err(backend)?;
        db.execute_batch("PRAGMA temp_store = MEMORY;")
            .map_err(backend)?;
        // TEMP objects remain writable on a read-only main database. Qualify
        // every use so a repository cannot supply its own alias table.
        // UUIDs remain stable when Fossil removes artifacts and reuses RIDs.
        db.execute_batch(REPOSITORY_HASH_TABLE).map_err(backend)?;
        Self::new(db, true, true)
    }

    /// Sets the per-blob byte limit and the maximum number of delta links.
    ///
    /// Defaults are 64 MiB and 128 links. The byte limit applies separately to
    /// inflated delta programs and reconstructed fulltexts. Stored payloads
    /// may exceed it by up to 1 MiB for compression framing and overhead.
    /// Sizes can still be queried above the byte limit. Writes obey it too.
    /// Fossil's compression header also limits fulltexts to `u32::MAX` bytes.
    pub fn with_limits(mut self, max_blob_size: usize, max_delta_depth: usize) -> Self {
        self.max_blob_size = max_blob_size;
        self.max_delta_depth = max_delta_depth;
        self
    }

    fn new(db: Arc<Connection>, repository: bool, read_only: bool) -> Result<Self, Error> {
        Ok(Self {
            db: Mutex::new(Database::new(db, repository, read_only).map_err(backend)?),
            repository,
            read_only,
            max_blob_size: 64 * 1024 * 1024,
            max_delta_depth: 128,
        })
    }

    fn native(db: Connection, read_only: bool) -> Result<Self, Error> {
        let db = Arc::new(db);
        let tx = Transaction::new(&db, !read_only)?;
        let app: i64 = tx
            .query_row_with("PRAGMA application_id", (), |row| row.column::<i64>(0))
            .map_err(backend)?
            .expect("pragma returns a row");
        let version: i64 = tx
            .query_row_with("PRAGMA user_version", (), |row| row.column::<i64>(0))
            .map_err(backend)?
            .expect("pragma returns a row");
        let tables: i64 = tx
            .query_row_with(
                "SELECT COUNT(*) FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*'",
                (),
                |row| row.column::<i64>(0),
            )
            .map_err(backend)?
            .expect("aggregate returns a row");
        if !read_only && app == 0 && version == 0 && tables == 0 {
            tx.execute_batch("CREATE TABLE blob (
                rid INTEGER PRIMARY KEY, size INTEGER NOT NULL CHECK (size >= 0), content BLOB NOT NULL
            );
            CREATE TABLE delta (rid INTEGER PRIMARY KEY, srcid INTEGER NOT NULL);").map_err(backend)?;
            tx.execute_batch(HASH_TABLE).map_err(backend)?;
            tx.execute_batch(&format!(
                "PRAGMA application_id = {APPLICATION_ID}; PRAGMA user_version = {VERSION};"
            ))
            .map_err(backend)?;
        } else if app != APPLICATION_ID || version != VERSION {
            return Err(backend(FossilError::Database {
                reason: "expected a native FossilCas store; use open_repository for Fossil",
            }));
        }
        tx.prepare("SELECT rid, size, content FROM blob LIMIT 0")
            .map_err(backend)?;
        tx.prepare("SELECT rid, srcid FROM delta LIMIT 0")
            .map_err(backend)?;
        tx.prepare("SELECT digest, hashfn, rid FROM covalence_hash LIMIT 0")
            .map_err(backend)?;
        tx.commit()?;
        Self::new(db, false, read_only)
    }

    fn find(&self, db: &mut Database, key: &Cid) -> Result<Option<i64>, Error> {
        if !supported(key.hash()) || key.digest().len() != digest_len(key.hash()) {
            return Ok(None);
        }
        if self.repository && matches!(key.hash(), Multicodec::SHA1 | Multicodec::SHA3_256) {
            let uuid: String = key.digest().iter().map(|b| format!("{b:02x}")).collect();
            let found = db
                .find_uuid
                .as_mut()
                .expect("repository UUID query")
                .query_row_with((&uuid,), |row| row.column::<i64>(0))
                .map_err(backend)?;
            if let Some(rid) = found {
                return Ok(Some(rid));
            }
        }
        db.find_alias
            .query_row_with((key.digest(), key.hash().0 as i64), |row| {
                row.column::<i64>(0)
            })
            .map_err(backend)
    }

    // Read metadata first, then decode from the base upwards. Only two
    // fulltexts and one delta program need be live, even for a long chain.
    fn read(&self, db: &mut Database, rid: i64) -> Result<Option<Bytes>, Error> {
        let mut current = rid;
        let mut seen = HashSet::new();
        let mut chain = Vec::new();
        loop {
            if !seen.insert(current) {
                return Err(backend(FossilError::Corrupt {
                    reason: "delta cycle",
                }));
            }
            let metadata = db
                .metadata
                .query_row_with((current,), |row| {
                    Ok((
                        row.column::<i64>(0)?,
                        row.column::<Option<i64>>(1)?,
                        row.column::<bool>(2)?,
                        row.column::<Option<i64>>(3)?,
                    ))
                })
                .map_err(backend)?;
            let Some((size, base, absent, stored_size)) = metadata else {
                return Ok(None);
            };
            if size < 0 || absent {
                return Ok(None);
            }
            let size = usize::try_from(size).map_err(|_| backend(FossilError::Limit))?;
            if size > self.max_blob_size
                || stored_size.unwrap_or(0) as u64
                    > (self.max_blob_size as u64).saturating_add(1024 * 1024)
            {
                return Err(backend(FossilError::Limit));
            }
            chain.push((current, size));
            match base {
                None => break,
                Some(base) => {
                    if chain.len() > self.max_delta_depth {
                        return Err(backend(FossilError::Limit));
                    }
                    current = base;
                }
            }
        }
        let mut fulltext: Option<Vec<u8>> = None;
        for (rid, size) in chain.into_iter().rev() {
            let payload: Vec<u8> = db
                .payload
                .query_row_with((rid,), |row| row.column::<Vec<u8>>(0))
                .map_err(backend)?
                .ok_or_else(|| {
                    backend(FossilError::Corrupt {
                        reason: "artifact disappeared during read",
                    })
                })?;
            let decoded = inflate(&payload, self.max_blob_size).map_err(backend)?;
            fulltext = Some(match fulltext {
                Some(base) => apply(&base, &decoded, size).map_err(backend)?,
                None if decoded.len() == size => decoded,
                None => {
                    return Err(backend(FossilError::Corrupt {
                        reason: "fulltext size mismatch",
                    }));
                }
            });
        }
        Ok(fulltext.map(Bytes::from))
    }

    /// Stores bytes and adds a raw CID alias for `hash`, as well as BLAKE3.
    ///
    /// Supports BLAKE3, SHA-1, SHA-256 and SHA3-256; other hashes and read-only
    /// stores return [`Error::Unsupported`]. SHA-1 hashes exactly these
    /// bytes. To store a Git object, include its `kind length\0` header in the
    /// bytes, then relabel the returned CID with the `git-raw` codec.
    pub fn put_as(&self, bytes: Bytes, hash: Multicodec) -> Result<Cid, Error> {
        if self.read_only || !supported(hash) {
            return Err(Op::Put.unsupported());
        }
        if bytes.len() > self.max_blob_size {
            return Err(backend(FossilError::Limit));
        }
        let blake3 = Blake3::of(&bytes);
        let key = if hash == Multicodec::BLAKE3 {
            blake3.into()
        } else {
            Cid::new(
                Format {
                    codec: Multicodec::RAW,
                    hash,
                },
                &hash.digest(&bytes).unwrap(),
            )?
        };
        let mut db = self.db.lock().unwrap();
        let tx = Transaction::new(&db.connection, true)?;
        let rid = match self.find(&mut db, &blake3.into())? {
            Some(rid) => rid,
            None => {
                let compressed = compress(&bytes).map_err(backend)?;
                let rid = db
                    .insert_blob
                    .as_mut()
                    .expect("native insert query")
                    .query_row_with((bytes.len() as i64, &compressed), |row| {
                        row.column::<i64>(0)
                    })
                    .map_err(backend)?
                    .expect("insert returns a row");
                add_alias(&mut db, &blake3.into(), rid)?;
                rid
            }
        };
        add_alias(&mut db, &key, rid)?;
        tx.commit()?;
        Ok(key)
    }

    /// Indexes available fulltexts by `hash`, returning the number of new aliases.
    ///
    /// Supports the same hashes as [`Self::put_as`]. Native aliases persist;
    /// repository aliases live only in this handle's TEMP table. Phantoms and
    /// artifacts with unavailable bases are skipped. Malformed compression or
    /// deltas abort and roll back the index operation; existing artifact names
    /// are not verified. This scans and hashes bytes;
    /// opening a repository does not do this work implicitly.
    /// Native read-only stores return [`Error::Unsupported`].
    pub fn index_hash(&self, hash: Multicodec) -> Result<usize, Error> {
        if (self.read_only && !self.repository) || !supported(hash) {
            return Err(Op::Put.unsupported());
        }
        let mut db = self.db.lock().unwrap();
        let tx = Transaction::new(&db.connection, !self.repository)?;
        db.index.bind((hash.0 as i64,)).map_err(backend)?;
        let mut rids = Vec::new();
        while let Some(mut row) = db.index.step().map_err(backend)? {
            rids.push(row.column::<i64>(0).map_err(backend)?);
        }
        let mut added = 0;
        for rid in rids {
            if let Some(bytes) = self.read(&mut db, rid)? {
                let key = Cid::new(
                    Format {
                        codec: Multicodec::RAW,
                        hash,
                    },
                    &hash.digest(&bytes).unwrap(),
                )?;
                added += add_alias(&mut db, &key, rid)?;
            }
        }
        tx.commit()?;
        Ok(added)
    }
}

fn supported(hash: Multicodec) -> bool {
    matches!(
        hash,
        Multicodec::BLAKE3 | Multicodec::SHA1 | Multicodec::SHA2_256 | Multicodec::SHA3_256
    )
}

fn digest_len(hash: Multicodec) -> usize {
    if hash == Multicodec::SHA1 { 20 } else { 32 }
}

fn add_alias(db: &mut Database, key: &Cid, rid: i64) -> Result<usize, Error> {
    db.insert_alias
        .as_mut()
        .expect("writable alias query")
        .query_row_with((key.digest(), key.hash().0 as i64, rid), |_| Ok(()))
        .map(|row| usize::from(row.is_some()))
        .map_err(backend)
}

fn backend(source: impl std::error::Error + Send + Sync + 'static) -> Error {
    Error::Backend {
        source: source.into(),
    }
}

impl Get for FossilCas {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        let mut db = self.db.lock().unwrap();
        let tx = Transaction::new(&db.connection, false)?;
        let bytes = self
            .find(&mut db, key)?
            .map(|rid| self.read(&mut db, rid))
            .transpose()?
            .flatten();
        tx.commit()?;
        Ok(bytes)
    }

    fn get(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        Ok(self.get_fact(key)?.map(|fact| fact.bytes().clone()))
    }

    fn size_unchecked(&self, key: &Cid) -> Result<Option<u64>, Error> {
        let mut db = self.db.lock().unwrap();
        let tx = Transaction::new(&db.connection, false)?;
        let size = match self.find(&mut db, key)? {
            Some(rid) => db
                .size
                .query_row_with((rid,), |row| row.column::<i64>(0))
                .map_err(backend)?,
            None => None,
        };
        tx.commit()?;
        Ok(size.map(|size| size as u64))
    }
}

impl Put for FossilCas {
    fn put(&self, bytes: Bytes) -> Result<Cid, Error> {
        self.put_as(bytes, Multicodec::BLAKE3)
    }
}

impl AsyncPut for FossilCas {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl AsyncGet for FossilCas {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
    fn aget<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get(key))
    }
    fn asize_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<u64>> {
        ready(self.size_unchecked(key))
    }
}

impl Get<Blake3> for FossilCas {
    fn get_unchecked(&self, key: &Blake3) -> Result<Option<Bytes>, Error> {
        Get::<Cid>::get_unchecked(self, &(*key).into())
    }
    fn get(&self, key: &Blake3) -> Result<Option<Bytes>, Error> {
        Get::<Cid>::get(self, &(*key).into())
    }
    fn size_unchecked(&self, key: &Blake3) -> Result<Option<u64>, Error> {
        Get::<Cid>::size_unchecked(self, &(*key).into())
    }
}

impl Put<Blake3> for FossilCas {
    fn put(&self, bytes: Bytes) -> Result<Blake3, Error> {
        Ok(Put::<Cid>::put(self, bytes)?.raw_blake3().unwrap())
    }
}

impl Get<Sha256> for FossilCas {
    fn get_unchecked(&self, key: &Sha256) -> Result<Option<Bytes>, Error> {
        Get::<Cid>::get_unchecked(self, &(*key).into())
    }
    fn get(&self, key: &Sha256) -> Result<Option<Bytes>, Error> {
        Get::<Cid>::get(self, &(*key).into())
    }
    fn size_unchecked(&self, key: &Sha256) -> Result<Option<u64>, Error> {
        Get::<Cid>::size_unchecked(self, &(*key).into())
    }
}

impl Put<Sha256> for FossilCas {
    fn put(&self, bytes: Bytes) -> Result<Sha256, Error> {
        Ok(self
            .put_as(bytes, Multicodec::SHA2_256)?
            .raw_sha256()
            .unwrap())
    }
}

impl Cas for FossilCas {
    fn has(&self, key: &Cid) -> Result<bool, Error> {
        Ok(self.find(&mut self.db.lock().unwrap(), key)?.is_some())
    }

    fn info(&self) -> Result<Value, Error> {
        Ok(map([
            (
                "name",
                Value::String(
                    if self.repository {
                        "fossil-repository"
                    } else {
                        "fossil-sqlite"
                    }
                    .into(),
                ),
            ),
            ("read-only", Value::Bool(self.read_only)),
        ]))
    }

    fn stats(&self) -> Result<Value, Error> {
        let (blocks, bytes, stored) = self.db.lock().unwrap().query_row_with(
            "SELECT COUNT(*), COALESCE(SUM(size), 0), COALESCE(SUM(length(content)), 0) FROM main.blob WHERE size >= 0 AND content IS NOT NULL", (),
            |row| Ok((row.column::<i64>(0)?, row.column::<i64>(1)?, row.column::<i64>(2)?))
        ).map_err(backend)?.expect("aggregate returns one row");
        Ok(map([
            ("blocks", Value::Integer(blocks)),
            ("bytes", Value::Integer(bytes)),
            ("stored_bytes", Value::Integer(stored)),
        ]))
    }
}
