use std::{
    num::NonZeroU64,
    path::Path,
    sync::{Arc, Mutex},
};

use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Get, Op, Put, ready};
use covalence_lib_cid::{Bdasl, Cid, O256};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_rand::{TryRngCore, rngs::OsRng};
use covalence_lib_sqlite::{
    Connection, OptionalExtension,
    rusqlite::{OpenFlags, Transaction, TransactionBehavior, params},
};

use crate::{ArenaId, Limits, ObjectId, ObjectIndex, RetainError, retention};

const HEAD: &str = "head";

/// An independent reason to retain a closure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimKind {
    /// Temporary data held by a job.
    Job,
    /// A pinned immutable snapshot.
    Snapshot,
    /// Data held for recovery.
    Backup,
    /// Data held while a client reads a pinned root.
    Reader,
}

impl ClaimKind {
    fn key(self) -> &'static str {
        match self {
            Self::Job => "job",
            Self::Snapshot => "snapshot",
            Self::Backup => "backup",
            Self::Reader => "reader",
        }
    }
}

/// A root and the generation assigned by publication.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Published {
    /// The current root.
    pub root: Cid<Bdasl>,
    /// The generation, starting at one.
    pub generation: i64,
}

/// A trusted local authority for numbering, publication and retention.
///
/// Each authority owns a SQLite file and its adjacent journal files. Multiple
/// handles to the same file refer to the same logical server.
pub struct ArenaServer {
    writer: Connection,
    reader: Arc<Mutex<Connection>>,
    id: ArenaId,
}

impl ArenaServer {
    /// Open an authority, creating its identity on first use.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, RetainError> {
        let path = path.as_ref();
        let mut writer = Connection::open(path)?;
        let mode: String = writer.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        if mode != "wal" {
            return Err(RetainError::WalUnavailable);
        }
        writer.execute_batch("PRAGMA synchronous = FULL; PRAGMA foreign_keys = ON;")?;
        let tx = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
        retention::init(&tx)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS arena_identity (
                 singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                 id BLOB NOT NULL CHECK(length(id) = 32)
             );
             CREATE TABLE IF NOT EXISTS arena_numbers (
                 number INTEGER PRIMARY KEY CHECK(number > 0),
                 object BLOB NOT NULL CHECK(length(object) = 32),
                 retired INTEGER NOT NULL DEFAULT 0 CHECK(retired IN (0, 1))
             );
             CREATE UNIQUE INDEX IF NOT EXISTS arena_live_membership
                 ON arena_numbers(object) WHERE retired = 0;
             CREATE TABLE IF NOT EXISTS arena_released (
                 kind TEXT NOT NULL, name TEXT NOT NULL, PRIMARY KEY (kind, name)
             ) STRICT, WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS arena_heads (
                 name TEXT PRIMARY KEY, root BLOB NOT NULL, generation INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS arena_publications (
                 request TEXT PRIMARY KEY, name TEXT NOT NULL, root BLOB NOT NULL,
                 generation INTEGER NOT NULL
             );",
        )?;
        let id = tx
            .query_row("SELECT id FROM arena_identity", [], |row| {
                row.get::<_, [u8; 32]>(0)
            })
            .optional()?;
        let id = match id {
            Some(id) => id,
            None => {
                let mut id = [0; 32];
                OsRng
                    .try_fill_bytes(&mut id)
                    .map_err(|_| RetainError::Entropy)?;
                tx.execute("INSERT INTO arena_identity VALUES (1, ?1)", [id])?;
                id
            }
        };
        tx.commit()?;
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        Ok(Self {
            writer,
            reader: Arc::new(Mutex::new(db)),
            id: ArenaId(O256::from_array(id)),
        })
    }

    /// Return the identity persisted in this authority's database.
    pub fn id(&self) -> ArenaId {
        self.id
    }

    /// Verify and copy a closure into one local storage location atomically.
    ///
    /// The limits bound blocks and bytes. Use object-index admission separately
    /// when the caller needs semantic validation of untrusted index rows.
    pub fn copy(
        &mut self,
        source: &dyn Cas,
        root: Cid<Bdasl>,
        limits: Limits,
        location: &str,
    ) -> Result<(), RetainError> {
        self.copy_with(source, root, limits, location, || {})
    }

    fn copy_with(
        &mut self,
        source: &dyn Cas,
        root: Cid<Bdasl>,
        limits: Limits,
        location: &str,
        mut checkpoint: impl FnMut(),
    ) -> Result<(), RetainError> {
        let tx = self.write()?;
        retention::copy(&tx, source, root, limits, location, &mut checkpoint)?;
        checkpoint();
        tx.commit()?;
        checkpoint();
        Ok(())
    }

    /// Verify and replicate an existing local closure at another location.
    pub fn replicate(
        &mut self,
        root: Cid<Bdasl>,
        limits: Limits,
        location: &str,
    ) -> Result<(), RetainError> {
        let source = ReadStore {
            db: self.reader.clone(),
            root,
        };
        self.copy(&source, root, limits, location)
    }

    /// Retain a copied closure under a named claim.
    ///
    /// An identical retry succeeds. A name already bound to a different root
    /// within the same kind returns a claim conflict. Released names cannot
    /// be used again within that kind.
    pub fn retain(
        &mut self,
        kind: ClaimKind,
        name: &str,
        root: Cid<Bdasl>,
    ) -> Result<(), RetainError> {
        let tx = self.write()?;
        let released: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM arena_released WHERE kind = ?1 AND name = ?2)",
            params![kind.key(), name],
            |row| row.get(0),
        )?;
        if released {
            return Err(RetainError::ClaimConflict);
        }
        retention::add_claim(&tx, kind.key(), name, root)?;
        tx.commit()?;
        Ok(())
    }

    /// Release one named claim and report whether it was present.
    pub fn release(&mut self, kind: ClaimKind, name: &str) -> Result<bool, RetainError> {
        let tx = self.write()?;
        let released = retention::release(&tx, kind.key(), name)?;
        if released {
            tx.execute(
                "INSERT INTO arena_released VALUES (?1, ?2)",
                params![kind.key(), name],
            )?;
        }
        tx.commit()?;
        Ok(released)
    }

    /// Read the current publication for a name, if any.
    pub fn head(&self, name: &str) -> Result<Option<Published>, RetainError> {
        publication(&self.writer, "arena_heads", "name", name).map(|row| row.map(|(_, p)| p))
    }

    /// Publish a copied closure if the current generation equals `expected`.
    ///
    /// Use zero for a new name. Publication replaces only the head's own
    /// claim. Reusing a request with the same inputs returns its original
    /// result even after a later publication.
    pub fn publish(
        &mut self,
        name: &str,
        expected: i64,
        root: Cid<Bdasl>,
        request: &str,
    ) -> Result<Published, RetainError> {
        self.publish_with(name, expected, root, request, || {})
    }

    fn publish_with(
        &mut self,
        name: &str,
        expected: i64,
        root: Cid<Bdasl>,
        request: &str,
        mut checkpoint: impl FnMut(),
    ) -> Result<Published, RetainError> {
        let tx = self.write()?;
        if let Some((saved_name, published)) =
            publication(&tx, "arena_publications", "request", request)?
        {
            return if saved_name == name
                && published.root == root
                && published.generation.checked_sub(1) == Some(expected)
            {
                Ok(published)
            } else {
                Err(RetainError::RequestConflict)
            };
        }
        let current = publication(&tx, "arena_heads", "name", name)?;
        if current.map_or(0, |(_, head)| head.generation) != expected {
            return Err(RetainError::StaleGeneration);
        }
        let generation = expected.checked_add(1).ok_or(RetainError::Exhausted)?;
        checkpoint();
        retention::release(&tx, HEAD, name)?;
        checkpoint();
        retention::add_claim(&tx, HEAD, name, root)?;
        checkpoint();
        let bytes = root.to_bytes();
        tx.execute(
            "INSERT INTO arena_heads VALUES (?1, ?2, ?3)
             ON CONFLICT(name) DO UPDATE SET root = excluded.root, generation = excluded.generation",
            params![name, bytes, generation],
        )?;
        checkpoint();
        tx.execute(
            "INSERT INTO arena_publications VALUES (?1, ?2, ?3, ?4)",
            params![request, name, bytes, generation],
        )?;
        checkpoint();
        tx.commit()?;
        checkpoint();
        Ok(Published { root, generation })
    }

    /// Assign or recover a live number for an object in a named retained snapshot.
    pub fn assign(&mut self, snapshot: &str, object: ObjectId) -> Result<NonZeroU64, RetainError> {
        let db = self.reader.clone();
        let tx = self.write()?;
        let root = retention::claim_root(&tx, ClaimKind::Snapshot.key(), snapshot)?
            .ok_or(RetainError::UnknownSnapshot)?;
        if ObjectIndex::open(Arc::new(ReadStore { db, root }), root)?
            .get(object)?
            .is_none()
        {
            return Err(crate::Error::UnknownObject { id: object }.into());
        }
        let object = object.0.as_bytes();
        let existing = tx
            .query_row(
                "SELECT number FROM arena_numbers WHERE object = ?1 AND retired = 0",
                [object],
                |row| row.get::<_, i64>(0),
            )
            .optional()?;
        let assigned = match existing {
            Some(number) => number,
            None => {
                let high: i64 = tx.query_row(
                    "SELECT coalesce(max(number), 0) FROM arena_numbers",
                    [],
                    |row| row.get(0),
                )?;
                let number = high.checked_add(1).ok_or(RetainError::Exhausted)?;
                tx.execute(
                    "INSERT INTO arena_numbers(number, object) VALUES (?1, ?2)",
                    params![number, object],
                )?;
                number
            }
        };
        tx.commit()?;
        Ok(NonZeroU64::new(assigned as u64).expect("positive arena number"))
    }

    /// Retire a live number permanently, leaving the former row as a tombstone.
    pub fn retire(&mut self, number: NonZeroU64) -> Result<bool, RetainError> {
        let Ok(number) = i64::try_from(number.get()) else {
            return Ok(false);
        };
        Ok(self.writer.execute(
            "UPDATE arena_numbers SET retired = 1 WHERE number = ?1 AND retired = 0",
            [number],
        )? == 1)
    }

    /// Read the object and its value at a named retained snapshot.
    ///
    /// Unknown or retired numbers and objects absent from the selected
    /// snapshot return `None`. An absent snapshot claim is an error.
    pub fn resolve(
        &mut self,
        snapshot: &str,
        number: NonZeroU64,
    ) -> Result<Option<(ObjectId, Value)>, RetainError> {
        let db = self.reader.clone();
        let tx = self.write()?;
        let root = retention::claim_root(&tx, ClaimKind::Snapshot.key(), snapshot)?
            .ok_or(RetainError::UnknownSnapshot)?;
        let Ok(number) = i64::try_from(number.get()) else {
            return Ok(None);
        };
        let object = tx
            .query_row(
                "SELECT object FROM arena_numbers WHERE number = ?1 AND retired = 0",
                [number],
                |row| row.get::<_, [u8; 32]>(0),
            )
            .optional()?;
        let Some(object) = object else {
            return Ok(None);
        };
        let object = ObjectId(O256::from_array(object));
        let value = ObjectIndex::open(Arc::new(ReadStore { db, root }), root)?.get(object)?;
        Ok(value.map(|value| (object, value)))
    }

    /// Read a verified block reachable from a live claim.
    ///
    /// An absent claim or a block outside its closure returns `None`.
    pub fn read(
        &mut self,
        kind: ClaimKind,
        name: &str,
        cid: Cid<Bdasl>,
    ) -> Result<Option<Bytes>, RetainError> {
        let tx = self.write()?;
        let Some(root) = retention::claim_root(&tx, kind.key(), name)? else {
            return Ok(None);
        };
        retention::read_retained(&tx, root, &cid.into())
    }

    /// Check whether a given location has a verified copy of a block.
    pub fn has_copy(&self, cid: Cid<Bdasl>, location: &str) -> Result<bool, RetainError> {
        retention::has_copy(&self.writer, cid, location)
    }

    /// Collect one physical copy after checking the retained closures.
    ///
    /// Returns false if the copy is absent or is the last copy reachable from
    /// a live claim. A retained block can move once another copy is verified.
    pub fn collect(&mut self, cid: Cid<Bdasl>, location: &str) -> Result<bool, RetainError> {
        self.collect_with(cid, location, || {})
    }

    fn collect_with(
        &mut self,
        cid: Cid<Bdasl>,
        location: &str,
        mut checkpoint: impl FnMut(),
    ) -> Result<bool, RetainError> {
        let tx = self.write()?;
        let deleted = retention::collect(&tx, cid, location, &mut checkpoint)?;
        checkpoint();
        tx.commit()?;
        checkpoint();
        Ok(deleted)
    }

    fn write(&mut self) -> Result<Transaction<'_>, RetainError> {
        Ok(self
            .writer
            .transaction_with_behavior(TransactionBehavior::Immediate)?)
    }
}

fn publication(
    db: &Connection,
    table: &str,
    key: &str,
    value: &str,
) -> Result<Option<(String, Published)>, RetainError> {
    let row = db
        .query_row(
            &format!("SELECT name, root, generation FROM {table} WHERE {key} = ?1"),
            [value],
            |row| Ok((row.get(0)?, row.get::<_, Vec<u8>>(1)?, row.get(2)?)),
        )
        .optional()?;
    row.map(|(name, bytes, generation)| {
        let root = Cid::from_bytes(&bytes).map_err(|_| crate::Error::InvalidRecord)?;
        Ok((name, Published { root, generation }))
    })
    .transpose()
}

struct ReadStore {
    db: Arc<Mutex<Connection>>,
    root: Cid<Bdasl>,
}

impl Get for ReadStore {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
        let db = self
            .db
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        retention::read_retained(&db, self.root, key).map_err(|error| {
            covalence_cas_trait::Error::Backend {
                source: Box::new(error),
            }
        })
    }
}

impl AsyncGet for ReadStore {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for ReadStore {
    fn put(&self, _: Bytes) -> Result<Cid, covalence_cas_trait::Error> {
        Err(Op::Put.unsupported())
    }
}

impl AsyncPut for ReadStore {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for ReadStore {}

#[cfg(test)]
mod tests;
