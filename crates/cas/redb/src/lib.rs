#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error, Get, Put, map, ready};
use covalence_lib_cid::{Blake3, Cid, Claim, Fact};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use redb::backends::{FileBackend, InMemoryBackend};
use redb::{CompactionMode, Database, ReadableDatabase, ReadableTable, TableDefinition};

pub use redb::Durability;

const BLOCKS: TableDefinition<&[u8; 32], &[u8]> = TableDefinition::new("blocks_v1");
const COUNTS: TableDefinition<(), (u64, u64)> = TableDefinition::new("counts_v1");

/// Configure the durability of writes and removals.
#[derive(Clone, Copy, Debug)]
pub struct RedbOptions {
    /// Commit immediately by default, or defer persistence until an immediate commit.
    pub durability: Durability,
}

impl Default for RedbOptions {
    fn default() -> Self {
        Self {
            durability: Durability::Immediate,
        }
    }
}

/// A local cache of blocks indexed by BLAKE3 digest.
///
/// Clones share one database handle. Transactions can run concurrently within
/// redb's limits. Maintenance takes exclusive access across all clones.
#[derive(Clone)]
pub struct RedbCas {
    db: Arc<RwLock<Database>>,
    path: Option<Arc<PathBuf>>,
    options: RedbOptions,
}

impl RedbCas {
    /// Open an existing cache with immediate durability.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::open_with_options(path, RedbOptions::default())
    }

    /// Create a cache with immediate durability at a path that does not exist.
    pub fn create(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(backend)?;
        let db = Database::builder()
            .create_with_backend(FileBackend::new(file))
            .map_err(backend)?;
        Self::initialize(db, Some(path))
    }

    /// Open an existing cache using the supplied durability for future writes.
    pub fn open_with_options(path: impl AsRef<Path>, options: RedbOptions) -> Result<Self, Error> {
        let path = path.as_ref();
        let db = Database::open(path).map_err(backend)?;
        {
            let read = db.begin_read().map_err(backend)?;
            read.open_table(BLOCKS).map_err(backend)?;
            counts(&read.open_table(COUNTS).map_err(backend)?)?;
        }
        Ok(Self::new(db, Some(path), options))
    }

    /// Create an empty cache backed by memory.
    pub fn in_memory() -> Result<Self, Error> {
        let db = Database::builder()
            .create_with_backend(InMemoryBackend::new())
            .map_err(backend)?;
        Self::initialize(db, None)
    }

    fn initialize(db: Database, path: Option<&Path>) -> Result<Self, Error> {
        let write = db.begin_write().map_err(backend)?;
        write.open_table(BLOCKS).map_err(backend)?;
        write
            .open_table(COUNTS)
            .map_err(backend)?
            .insert((), (0, 0))
            .map_err(backend)?;
        write.commit().map_err(backend)?;
        Ok(Self::new(db, path, RedbOptions::default()))
    }

    fn new(db: Database, path: Option<&Path>, options: RedbOptions) -> Self {
        Self {
            db: Arc::new(RwLock::new(db)),
            path: path.map(|path| Arc::new(path.to_owned())),
            options,
        }
    }

    fn database(&self) -> Result<RwLockReadGuard<'_, Database>, Error> {
        self.db.read().map_err(lock_error)
    }

    fn maintenance(&self) -> Result<RwLockWriteGuard<'_, Database>, Error> {
        self.db.write().map_err(lock_error)
    }

    fn read<T>(
        &self,
        key: &Cid,
        f: impl FnOnce(&[u8]) -> Result<T, Error>,
    ) -> Result<Option<T>, Error> {
        let Some(key) = key.raw_blake3() else {
            return Ok(None);
        };
        let db = self.database()?;
        let read = db.begin_read().map_err(backend)?;
        let blocks = read.open_table(BLOCKS).map_err(backend)?;
        blocks
            .get(key.digest())
            .map_err(backend)?
            .map(|entry| f(entry.value()))
            .transpose()
    }

    fn insert(&self, entries: impl IntoIterator<Item = (Blake3, Bytes)>) -> Result<(), Error> {
        let db = self.database()?;
        let mut write = db.begin_write().map_err(backend)?;
        write
            .set_durability(self.options.durability)
            .map_err(backend)?;
        {
            let mut blocks = write.open_table(BLOCKS).map_err(backend)?;
            let mut metadata = write.open_table(COUNTS).map_err(backend)?;
            let (mut block_count, mut total_bytes) = counts(&metadata)?;
            for (key, bytes) in entries {
                let digest = key.digest();
                if blocks.get(digest).map_err(backend)?.is_none() {
                    blocks.insert(digest, bytes.as_ref()).map_err(backend)?;
                    block_count = block_count.checked_add(1).ok_or_else(invalid_counts)?;
                    total_bytes = total_bytes
                        .checked_add(bytes.len() as u64)
                        .ok_or_else(invalid_counts)?;
                }
            }
            metadata
                .insert((), (block_count, total_bytes))
                .map_err(backend)?;
        }
        write.commit().map_err(backend)
    }

    /// Remove the block for this BLAKE3 digest and report whether it existed.
    pub fn remove(&self, key: &Cid) -> Result<bool, Error> {
        let Some(key) = key.raw_blake3() else {
            return Ok(false);
        };
        let db = self.database()?;
        let mut write = db.begin_write().map_err(backend)?;
        write
            .set_durability(self.options.durability)
            .map_err(backend)?;
        {
            let mut blocks = write.open_table(BLOCKS).map_err(backend)?;
            let Some(entry) = blocks.remove(key.digest()).map_err(backend)? else {
                return Ok(false);
            };
            let mut metadata = write.open_table(COUNTS).map_err(backend)?;
            let (block_count, total_bytes) = counts(&metadata)?;
            let block_count = block_count.checked_sub(1).ok_or_else(invalid_counts)?;
            let total_bytes = total_bytes
                .checked_sub(entry.value().len() as u64)
                .ok_or_else(invalid_counts)?;
            metadata
                .insert((), (block_count, total_bytes))
                .map_err(backend)?;
        }
        write.commit().map_err(backend)?;
        Ok(true)
    }

    /// Compact the database and report whether redb performed compaction.
    pub fn compact(&self) -> Result<bool, Error> {
        self.maintenance()?
            .compact(CompactionMode::Balanced)
            .map_err(backend)
    }

    /// Make all earlier committed writes and removals durable.
    pub fn sync(&self) -> Result<(), Error> {
        let db = self.database()?;
        db.begin_write().map_err(backend)?.commit().map_err(backend)
    }

    /// Count the distinct stored blocks.
    pub fn block_count(&self) -> Result<u64, Error> {
        Ok(self.counts()?.0)
    }

    /// Count the bytes in the stored payloads.
    pub fn total_bytes(&self) -> Result<u64, Error> {
        Ok(self.counts()?.1)
    }

    /// Check the database structure and let redb attempt recovery if needed.
    ///
    /// Returns true if it passed, false if redb repaired it, or an error if
    /// it could not be checked or repaired. Use a checked CAS read to verify
    /// an individual payload against its CID.
    pub fn check_integrity(&self) -> Result<bool, Error> {
        self.maintenance()?.check_integrity().map_err(backend)
    }

    fn counts(&self) -> Result<(u64, u64), Error> {
        let db = self.database()?;
        let read = db.begin_read().map_err(backend)?;
        counts(&read.open_table(COUNTS).map_err(backend)?)
    }
}

fn counts(table: &impl ReadableTable<(), (u64, u64)>) -> Result<(u64, u64), Error> {
    table
        .get(())
        .map_err(backend)?
        .map(|entry| entry.value())
        .ok_or_else(invalid_counts)
}

fn invalid_counts() -> Error {
    backend(io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid cache counters",
    ))
}

fn lock_error<T>(_: PoisonError<T>) -> Error {
    backend(io::Error::other("cache database lock poisoned"))
}

fn backend(source: impl std::error::Error + Send + Sync + 'static) -> Error {
    Error::Backend {
        source: Box::new(source),
    }
}

impl Get for RedbCas {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        self.read(key, |bytes| Ok(Bytes::copy_from_slice(bytes)))
    }

    fn get(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        self.read(key, |bytes| {
            key.check(bytes)?;
            Ok(Bytes::copy_from_slice(bytes))
        })
    }

    fn size_unchecked(&self, key: &Cid) -> Result<Option<u64>, Error> {
        self.read(key, |bytes| Ok(bytes.len() as u64))
    }

    fn get_range_unchecked(&self, key: &Cid, start: u64, len: u64) -> Result<Option<Bytes>, Error> {
        self.read(key, |bytes| {
            let size = bytes.len() as u64;
            let first = start.min(size) as usize;
            let last = start.saturating_add(len).min(size) as usize;
            Ok(Bytes::copy_from_slice(&bytes[first..last]))
        })
    }
}

impl AsyncGet for RedbCas {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }

    fn aget<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get(key))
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
}

impl Put for RedbCas {
    fn put(&self, bytes: Bytes) -> Result<Cid, Error> {
        let key = Blake3::of(&bytes);
        self.insert([(key, bytes)])?;
        Ok(key.into())
    }

    fn put_fact(&self, fact: Fact) -> Result<Cid, Error> {
        match fact.claim().raw_blake3() {
            Some(key) => {
                self.insert([(key, fact.bytes().clone())])?;
                Ok(key.into())
            }
            None => self.put(fact.bytes().clone()),
        }
    }

    fn put_many(&self, values: Vec<Bytes>) -> Result<Vec<Cid>, Error> {
        let keys: Vec<_> = values.iter().map(|bytes| Blake3::of(bytes)).collect();
        if !keys.is_empty() {
            self.insert(keys.iter().copied().zip(values))?;
        }
        Ok(keys.into_iter().map(Cid::from).collect())
    }
}

impl AsyncPut for RedbCas {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }

    fn aput_fact(&self, fact: Fact) -> CasFuture<'_, Cid> {
        ready(self.put_fact(fact))
    }
}

impl Cas for RedbCas {
    fn has(&self, key: &Cid) -> Result<bool, Error> {
        Ok(self.size_unchecked(key)?.is_some())
    }

    fn missing(&self, keys: &[Cid]) -> Result<Vec<Cid>, Error> {
        let db = self.database()?;
        let read = db.begin_read().map_err(backend)?;
        let blocks = read.open_table(BLOCKS).map_err(backend)?;
        let mut missing = Vec::new();
        for key in keys {
            if let Some(raw) = key.raw_blake3()
                && blocks.get(raw.digest()).map_err(backend)?.is_some()
            {
                continue;
            }
            missing.push(*key);
        }
        Ok(missing)
    }

    fn info(&self) -> Result<Value, Error> {
        let (kind, path) = match &self.path {
            Some(path) => ("file", Value::String(path.to_string_lossy().into_owned())),
            None => ("memory", Value::Null),
        };
        Ok(map([
            ("name", Value::String("redb".into())),
            ("backend", Value::String(kind.into())),
            ("path", path),
        ]))
    }

    fn stats(&self) -> Result<Value, Error> {
        let (blocks, bytes) = self.counts()?;
        Ok(map([
            (
                "blocks",
                Value::Integer(i64::try_from(blocks).map_err(backend)?),
            ),
            (
                "bytes",
                Value::Integer(i64::try_from(bytes).map_err(backend)?),
            ),
        ]))
    }
}

#[cfg(test)]
mod tests;
