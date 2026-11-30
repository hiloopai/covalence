use std::fs::{File, OpenOptions};
use std::io;
use std::ops::Range;
use std::path::Path;
use std::sync::{Arc, Mutex};

use covalence_lib_cid::{Cid, Fact};
use covalence_lib_sqlite::rusqlite::{ErrorCode, OpenFlags, params};
use covalence_lib_sqlite::{Connection, OptionalExtension};

use crate::{Error, Evidence, IrohProof, Operation, Provider, Query, Scope, View};

const PAGE: u64 = 4096;
const MIN_PAGES: u64 = 8;
const APPLICATION_ID: i32 = 0x43564331; // "CVC1"

pub(crate) fn sqlite(error: covalence_lib_sqlite::rusqlite::Error) -> Error {
    io::Error::other(error).into()
}

impl View {
    /// Add a private persistent whole-block cache with least-recently-used eviction.
    ///
    /// `max_bytes` caps the SQLite file, including metadata, rounded down to
    /// 4 KiB pages (minimum 32 KiB). No on-disk journal or write sync is used.
    /// Filesystem overhead and SQLite's in-memory journal are not part of this
    /// limit. An unclean shutdown can make this disposable file unreadable.
    /// Hits refresh recency when SQLite can update the index; entries too
    /// large to fit are not retained.
    ///
    /// Use a dedicated path in a private, trusted directory for this authority
    /// and scope. Only one cache may open it at a time. Reopening checks the
    /// principal, namespace, grant snapshot and policy version; lease renewal
    /// within that partition reuses it. The caller must not reuse the path for
    /// a different authority or edit, rename or remove an open file.
    ///
    /// Opening can fail for a busy, damaged, oversized or mismatched file.
    /// Discard a damaged file only after closing the cache. During reads, local
    /// cache I/O errors and bad digests fall back to the original provider,
    /// never bypassing live authorization. A row larger than the caller's
    /// read bound returns `Error::Budget` before loading or hashing it.
    /// Proofs and writes still go to the provider.
    pub fn with_disk_cache(
        mut self,
        path: impl AsRef<Path>,
        max_bytes: u64,
    ) -> Result<Self, Error> {
        self.provider = Arc::new(DiskCache::open(
            self.provider,
            &self.scope,
            path.as_ref(),
            max_bytes,
        )?);
        Ok(self)
    }
}

struct DiskCache {
    origin: Arc<dyn Provider>,
    scope: Scope,
    max_bytes: u64,
    db: Mutex<Index>,
    // SQLite closes before this independent process lock is released.
    _lock: CacheLock,
}

struct Index {
    db: Connection,
    age: i64,
}

struct CacheLock(File);

impl CacheLock {
    fn acquire(file: File) -> Result<Self, Error> {
        file.try_lock().map_err(io::Error::from)?;
        Ok(Self(file))
    }
}

impl Drop for CacheLock {
    fn drop(&mut self) {
        // A concurrently forked child can briefly hold a copy of this file
        // description until exec. Closing only our descriptor need not unlock it.
        let _ = self.0.unlock();
    }
}

impl DiskCache {
    fn open(
        origin: Arc<dyn Provider>,
        scope: &Scope,
        path: &Path,
        limit: u64,
    ) -> Result<Self, Error> {
        let pages = limit / PAGE;
        if !(MIN_PAGES..=2_147_483_646).contains(&pages) {
            return Err(Error::Budget);
        }
        let lock = CacheLock::acquire(
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)?,
        )?;
        let len = lock.0.metadata()?.len();
        if len > pages * PAGE {
            return Err(Error::Budget);
        }
        for suffix in ["-journal", "-wal", "-shm"] {
            let mut sidecar = path.as_os_str().to_owned();
            sidecar.push(suffix);
            if Path::new(&sidecar).try_exists()? {
                return Err(Error::Corrupt);
            }
        }
        let mut db =
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE).map_err(sqlite)?;
        db.execute_batch(
            "PRAGMA trusted_schema=OFF; PRAGMA page_size=4096; PRAGMA temp_store=MEMORY;
             PRAGMA foreign_keys=ON;",
        )
        .map_err(sqlite)?;
        let page_size: i64 = db
            .query_row("PRAGMA page_size", [], |r| r.get(0))
            .map_err(sqlite)?;
        // Do not convert other stores or recover a disk journal in this cache path.
        if len != 0 {
            let id: i32 = db
                .query_row("PRAGMA application_id", [], |r| r.get(0))
                .map_err(sqlite)?;
            if id != APPLICATION_ID {
                return Err(Error::Corrupt);
            }
            let partition: (String, String, String, String) = db
                .query_row(
                    "SELECT principal, namespace, snapshot, policy FROM partition WHERE id=1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .map_err(sqlite)?;
            if partition.0 != scope.principal()
                || partition.1 != scope.namespace()
                || partition.2 != scope.snapshot()
                || partition.3 != scope.policy_version().to_string()
            {
                return Err(Error::Denied);
            }
        }
        if page_size != PAGE as i64 {
            return Err(Error::Corrupt);
        }
        let mode: String = db
            .query_row("PRAGMA journal_mode=MEMORY", [], |r| r.get(0))
            .map_err(sqlite)?;
        let applied: i64 = db
            .query_row(&format!("PRAGMA max_page_count={pages}"), [], |r| r.get(0))
            .map_err(sqlite)?;
        if mode != "memory" || applied != pages as i64 {
            return Err(Error::Budget);
        }
        // Recency and fills are disposable. Never spend a durable-store sync on
        // a cache transaction; reopened payloads are still checked by CID.
        db.pragma_update(None, "synchronous", "OFF")
            .map_err(sqlite)?;
        if len == 0 {
            let tx = db.transaction().map_err(sqlite)?;
            tx.pragma_update(None, "application_id", APPLICATION_ID)
                .map_err(sqlite)?;
            tx.execute_batch(
                "CREATE TABLE partition(id INTEGER PRIMARY KEY, principal TEXT NOT NULL,
                namespace TEXT NOT NULL, snapshot TEXT NOT NULL, policy TEXT NOT NULL);
                CREATE TABLE entries(cid TEXT PRIMARY KEY, payload BLOB NOT NULL) WITHOUT ROWID;
                CREATE TABLE recency(cid TEXT PRIMARY KEY REFERENCES entries(cid) ON DELETE CASCADE,
                    age INTEGER NOT NULL) WITHOUT ROWID;
                CREATE INDEX lru ON recency(age, cid);",
            )
            .map_err(sqlite)?;
            tx.execute(
                "INSERT INTO partition VALUES (1, ?, ?, ?, ?)",
                params![
                    scope.principal(),
                    scope.namespace(),
                    scope.snapshot(),
                    scope.policy_version().to_string()
                ],
            )
            .map_err(sqlite)?;
            tx.commit().map_err(sqlite)?;
        }
        let age = db
            .query_row("SELECT COALESCE(MAX(age), 0) FROM recency", [], |r| {
                r.get(0)
            })
            .map_err(sqlite)?;
        Ok(Self {
            origin,
            scope: scope.clone(),
            max_bytes: pages * PAGE,
            db: Mutex::new(Index { db, age }),
            _lock: lock,
        })
    }
}

impl Index {
    fn read(&mut self, key: Cid, limit: usize) -> Result<Option<Fact>, Error> {
        let cid = key.to_string();
        let payload = self
            .db
            .query_row(
                "SELECT CASE WHEN length(payload) <= ? THEN payload END FROM entries WHERE cid=?",
                params![i64::try_from(limit).unwrap_or(i64::MAX), cid],
                |r| r.get::<_, Option<Vec<u8>>>(0),
            )
            .optional()
            .map_err(sqlite)?;
        let Some(payload) = payload else {
            return Ok(None);
        };
        let Some(payload) = payload else {
            return Err(Error::Budget);
        };
        let Ok(fact) = Fact::new(key, payload.into()) else {
            self.db
                .execute("DELETE FROM entries WHERE cid=?", [&cid])
                .map_err(sqlite)?;
            return Ok(None);
        };
        if let Some(age) = self.age.checked_add(1) {
            self.age = age;
            // The already verified hit is useful even if touching metadata fails.
            let _ = self
                .db
                .execute("UPDATE recency SET age=? WHERE cid=?", params![age, cid]);
        }
        Ok(Some(fact))
    }

    fn insert(&mut self, fact: &Fact) -> Result<(), Error> {
        let Some(age) = self.age.checked_add(1) else {
            return Ok(());
        };
        self.age = age;
        let id = fact.claim().to_string();
        // A failed transaction has no effect. Free the oldest page users and retry.
        loop {
            match self.try_insert(&id, age, fact.bytes()) {
                Ok(()) => return Ok(()),
                Err(err) if err.sqlite_error_code() == Some(ErrorCode::DiskFull) => (),
                Err(err) => return Err(sqlite(err)),
            }
            if self.db.execute("DELETE FROM entries WHERE cid=(SELECT cid FROM recency ORDER BY age, cid LIMIT 1)", []).map_err(sqlite)? == 0 {
                return Ok(());
            }
        }
    }

    fn try_insert(
        &mut self,
        cid: &str,
        age: i64,
        bytes: &[u8],
    ) -> covalence_lib_sqlite::rusqlite::Result<()> {
        let tx = self.db.transaction()?;
        tx.execute(
            "INSERT INTO entries VALUES (?, ?) ON CONFLICT(cid) DO NOTHING",
            params![cid, bytes],
        )?;
        tx.execute(
            "INSERT INTO recency VALUES (?, ?) ON CONFLICT(cid) DO UPDATE SET age=excluded.age",
            params![cid, age],
        )?;
        tx.commit()
    }
}

impl Provider for DiskCache {
    fn read(&self, query: &Query<'_>) -> Result<Option<Evidence>, Error> {
        query.authorize_for(Operation::Read)?;
        if !self.scope.same_partition(query.scope()) {
            return self.origin.read(query);
        }
        let local = self
            .db
            .lock()
            .ok()
            .map(|mut db| db.read(query.key(), query.max_bytes()));
        match local {
            Some(Ok(Some(fact))) => return Ok(Some(Evidence::Fact(fact))),
            Some(Err(Error::Budget)) => return Err(Error::Budget),
            _ => (),
        }
        query.authorize()?;
        let Some(answer) = self.origin.read(query)? else {
            return Ok(None);
        };
        let fact = answer.check(query)?;
        query.authorize()?;
        if fact.bytes().len() as u64 <= self.max_bytes - MIN_PAGES * PAGE / 2
            && let Ok(mut db) = self.db.lock()
        {
            let _ = db.insert(&fact);
        }
        Ok(Some(Evidence::Fact(fact)))
    }

    fn prove(&self, query: &Query<'_>, range: Range<u64>) -> Result<Option<IrohProof>, Error> {
        query.authorize_for(Operation::Read)?;
        self.origin.prove(query, range)
    }

    fn stage(&self, query: &Query<'_>, fact: Fact) -> Result<(), Error> {
        query.authorize_for(Operation::Stage)?;
        self.origin.stage(query, fact)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn closing_cache_unlocks_even_with_an_inherited_descriptor() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let lock = CacheLock::acquire(file.reopen().unwrap()).unwrap();
        // Like a fork before exec, this duplicates the open file description.
        let inherited = lock.0.try_clone().unwrap();
        assert!(CacheLock::acquire(file.reopen().unwrap()).is_err());
        drop(lock);
        let reopened = CacheLock::acquire(file.reopen().unwrap()).unwrap();
        drop(inherited);
        drop(reopened);
    }
}
