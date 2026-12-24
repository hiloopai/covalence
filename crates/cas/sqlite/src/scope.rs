// SQLite schema names retain their original spelling for on-disk compatibility.

use covalence_cas_trait::{
    Error, Op, Reclaimed, RetentionPolicy, ScopeError, ScopeId, ScopeInfo, ScopeOptions,
    ScopeStorage,
    scope_storage::{closure, deadline, encode_meta, now},
};
use covalence_lib_cid::{Blake3, Cid, Fact, Hashed, Multicodec, storage};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_sqlite::{self as sqlite, Connection, ResultCode};

use super::{
    BlockWrite, Sha256Policy, SimpleSqliteCas, Transaction, UnknownStorage, backend, require_row,
};

pub(super) fn initialize(db: &Connection) -> Result<(), Error> {
    db.execute_batch("PRAGMA foreign_keys = ON")
        .map_err(backend)?;
    if initialized(db)? {
        return Ok(());
    }
    let tx = Transaction::immediate(db).map_err(backend)?;
    // Another opener may have finished the migration while we waited.
    if initialized(&tx)? {
        return Ok(());
    }
    // Existing payloads predate collection and all have a permanent claim.
    if !has_scope_root(&tx)? {
        tx.execute_batch("ALTER TABLE blobs ADD COLUMN arena_root INTEGER NOT NULL DEFAULT 1")
            .map_err(backend)?;
    }
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS hashes_by_blob ON hashes (blobid);
         CREATE INDEX IF NOT EXISTS arena_gc_candidates ON blobs (blobid) WHERE arena_root = 0;
         CREATE TABLE IF NOT EXISTS arena_scopes (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             parent INTEGER REFERENCES arena_scopes (id),
             policy INTEGER NOT NULL,
             argument BLOB NOT NULL CHECK (length(argument) = 8),
             metadata BLOB NOT NULL,
             closed INTEGER NOT NULL DEFAULT 0
         );
         CREATE INDEX IF NOT EXISTS arena_open_children ON arena_scopes (parent) WHERE closed = 0;
         CREATE TABLE IF NOT EXISTS arena_claims (
             sequence INTEGER PRIMARY KEY AUTOINCREMENT,
             arena INTEGER NOT NULL REFERENCES arena_scopes (id),
             blobid INTEGER NOT NULL REFERENCES blobs (blobid),
             expires INTEGER,
             UNIQUE (arena, blobid)
         );
         CREATE INDEX IF NOT EXISTS arena_claims_by_blob ON arena_claims (blobid);
         CREATE TABLE IF NOT EXISTS arena_guards (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             arena INTEGER REFERENCES arena_scopes (id),
             root BLOB NOT NULL,
             UNIQUE (arena, root)
         );
         CREATE TABLE IF NOT EXISTS arena_guard_blocks (
             guard INTEGER NOT NULL REFERENCES arena_guards (id) ON DELETE CASCADE,
             blobid INTEGER NOT NULL REFERENCES blobs (blobid),
             PRIMARY KEY (guard, blobid)
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS arena_guard_blocks_by_blob ON arena_guard_blocks (blobid);",
    )
    .map_err(backend)?;
    let meta = encode_meta(&Value::Null)?;
    tx.execute(
        "INSERT OR IGNORE INTO arena_scopes (id, policy, argument, metadata) VALUES (0, 0, ?1, ?2)",
        (0_u64.to_be_bytes(), meta),
    )
    .map_err(backend)?;
    tx.commit().map_err(backend)
}

fn has_scope_root(db: &Connection) -> Result<bool, Error> {
    db.query_row_with(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('blobs') WHERE name = 'arena_root')",
        (),
        |row| row.column(0),
    )
    .and_then(require_row)
    .map_err(backend)
}

fn initialized(db: &Connection) -> Result<bool, Error> {
    let complete: bool = db
        .query_row_with(
            "SELECT COUNT(*) = 9 FROM main.sqlite_schema WHERE (type, name) IN (
            ('table', 'arena_scopes'), ('table', 'arena_claims'),
            ('table', 'arena_guards'), ('table', 'arena_guard_blocks'),
            ('index', 'hashes_by_blob'), ('index', 'arena_gc_candidates'),
            ('index', 'arena_open_children'), ('index', 'arena_claims_by_blob'),
            ('index', 'arena_guard_blocks_by_blob')
        )",
            (),
            |row| row.column(0),
        )
        .and_then(require_row)
        .map_err(backend)?;
    if !complete || !has_scope_root(db)? {
        return Ok(false);
    }
    db.query_row_with(
        "SELECT EXISTS (SELECT 1 FROM arena_scopes WHERE id = 0)",
        (),
        |row| row.column(0),
    )
    .and_then(require_row)
    .map_err(backend)
}

fn encode_policy(policy: RetentionPolicy) -> Result<(i64, [u8; 8]), Error> {
    let (kind, value) = match policy {
        RetentionPolicy::RetainAll => (0, 0),
        RetentionPolicy::PinOnly => (1, 0),
        RetentionPolicy::Ttl { milliseconds } => (2, milliseconds),
        RetentionPolicy::Quota { bytes } => (3, bytes),
        RetentionPolicy::ExplicitSweep => (4, 0),
        RetentionPolicy::PromoteOnClose => (5, 0),
        _ => return Err(backend(InvalidScopeMetadata)),
    };
    Ok((kind, value.to_be_bytes()))
}

fn decode_policy(kind: i64, value: [u8; 8]) -> Result<RetentionPolicy, Error> {
    let value = u64::from_be_bytes(value);
    let policy = match kind {
        0 => RetentionPolicy::RetainAll,
        1 => RetentionPolicy::PinOnly,
        2 => RetentionPolicy::Ttl {
            milliseconds: value,
        },
        3 => RetentionPolicy::Quota { bytes: value },
        4 => RetentionPolicy::ExplicitSweep,
        5 => RetentionPolicy::PromoteOnClose,
        _ => return Err(backend(InvalidScopeMetadata)),
    };
    Ok(policy)
}

#[derive(Debug, covalence_lib_error::snafu::Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[snafu(display("invalid SQLite scope metadata"))]
struct InvalidScopeMetadata;

fn decode_id(value: i64) -> Result<ScopeId, Error> {
    ScopeId::new(value).ok_or_else(|| backend(InvalidScopeMetadata))
}

fn describe(db: &Connection, id: ScopeId) -> Result<ScopeInfo, Error> {
    let row = db
        .prepare(
            "SELECT parent, policy, argument, metadata, closed FROM arena_scopes WHERE id = ?1",
        )
        .and_then(|mut query| {
            query.query_row_with((id.number(),), |row| {
                Ok((
                    row.column::<Option<i64>>(0)?,
                    row.column(1)?,
                    row.column(2)?,
                    row.column::<Vec<u8>>(3)?,
                    row.column(4)?,
                ))
            })
        })
        .map_err(backend)?;
    let (parent, kind, argument, meta, closed) = row.ok_or(ScopeError::Unknown { id })?;
    Ok(ScopeInfo {
        id,
        parent: parent.map(decode_id).transpose()?,
        options: ScopeOptions {
            policy: decode_policy(kind, argument)?,
            meta: Value::decode(&meta).map_err(ScopeError::from)?,
        },
        closed,
    })
}

fn require_open(db: &Connection, id: ScopeId) -> Result<(RetentionPolicy, Option<ScopeId>), Error> {
    let row = db
        .prepare("SELECT parent, policy, argument, closed FROM arena_scopes WHERE id = ?1")
        .and_then(|mut query| {
            query.query_row_with((id.number(),), |row| {
                Ok((
                    row.column::<Option<i64>>(0)?,
                    row.column(1)?,
                    row.column(2)?,
                    row.column::<bool>(3)?,
                ))
            })
        })
        .map_err(backend)?;
    let (parent, kind, argument, closed) = row.ok_or(ScopeError::Unknown { id })?;
    if closed {
        return Err(ScopeError::Closed { id }.into());
    }
    Ok((
        decode_policy(kind, argument)?,
        parent.map(decode_id).transpose()?,
    ))
}

impl SimpleSqliteCas {
    fn scope_transaction<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, Error>,
    ) -> Result<T, Error> {
        self.require_write()?;
        let db = self.db();
        let tx = Transaction::immediate(&db).map_err(backend)?;
        let result = f(&tx)?;
        tx.commit().map_err(backend)?;
        Ok(result)
    }
}

impl SimpleSqliteCas {
    pub(super) fn erase_blocks(&self, keys: &[Blake3]) -> Result<(), Error> {
        if self.read_only {
            return Err(Op::Erase.unsupported());
        }
        if keys.is_empty() {
            return Ok(());
        }
        let db = self.db();
        let tx = Transaction::immediate(&db).map_err(backend)?;
        for key in keys {
            erase(&tx, key)?;
        }
        tx.commit().map_err(backend)?;
        // Also when every block was missing: an earlier call may have deleted
        // them and then found the file busy.
        db.execute_batch("VACUUM").map_err(backend)?;
        let busy: bool = db
            .query_row_with("PRAGMA wal_checkpoint(TRUNCATE)", (), |row| row.column(0))
            .and_then(require_row)
            .map_err(backend)?;
        if busy {
            return Err(backend(sqlite::Error::with_message(
                ResultCode::BUSY,
                "erased bytes may remain in the write-ahead log",
            )));
        }
        Ok(())
    }
}

/// Delete the rows of a block unless something holds it.
fn erase(tx: &Connection, key: &Blake3) -> Result<(), Error> {
    let Some(blobid) = SimpleSqliteCas::find_blob(tx, Multicodec::BLAKE3, key.digest())? else {
        return Ok(());
    };
    let held: bool = tx
        .query_row_with(
            "SELECT EXISTS (SELECT 1 FROM arena_claims WHERE blobid = ?1)
                 OR EXISTS (SELECT 1 FROM arena_guard_blocks WHERE blobid = ?1)",
            (blobid,),
            |row| row.column(0),
        )
        .and_then(require_row)
        .map_err(backend)?;
    if held {
        return Err(ScopeError::Held { key: (*key).into() }.into());
    }
    tx.execute("DELETE FROM hashes WHERE blobid = ?1", (blobid,))
        .and_then(|()| tx.execute("DELETE FROM blobs WHERE blobid = ?1", (blobid,)))
        .map_err(backend)
}

// Stage the unclaimed rowids once, use the same set for the counts and both
// deletes, and commit the releases and removals together.
fn collect(tx: &Connection) -> Result<Reclaimed, Error> {
    tx.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS arena_garbage (blobid INTEGER PRIMARY KEY);
         INSERT INTO arena_garbage
         SELECT blobid FROM blobs WHERE arena_root = 0
            AND NOT EXISTS (SELECT 1 FROM arena_claims WHERE arena_claims.blobid = blobs.blobid)
            AND NOT EXISTS (SELECT 1 FROM arena_guard_blocks WHERE arena_guard_blocks.blobid = blobs.blobid);",
    ).map_err(backend)?;
    let reclaimed = tx
        .query_row_with(
            "SELECT COUNT(*), COALESCE(SUM(octet_length(data)), 0)
         FROM arena_garbage CROSS JOIN blobs USING (blobid)",
            (),
            |row| {
                Ok(Reclaimed {
                    blocks: row.column::<i64>(0)? as u64,
                    bytes: row.column::<i64>(1)? as u64,
                })
            },
        )
        .and_then(require_row)
        .map_err(backend)?;
    tx.execute_batch(
        "DELETE FROM hashes WHERE blobid IN (SELECT blobid FROM arena_garbage);
         DELETE FROM blobs WHERE blobid IN (SELECT blobid FROM arena_garbage);
         DELETE FROM arena_garbage;",
    )
    .map_err(backend)?;
    Ok(reclaimed)
}

fn trim(tx: &Connection, id: i64, budget: u64) -> Result<(), Error> {
    let total = tx
        .query_row_with(
            "SELECT COALESCE(SUM(octet_length(data)), 0)
         FROM arena_claims JOIN blobs USING (blobid) WHERE arena = ?1",
            (id,),
            |row| row.column::<i64>(0),
        )
        .and_then(require_row)
        .map_err(backend)?;
    let total = total as u64;
    if total <= budget {
        return Ok(());
    }
    let mut remaining = total - budget;
    let mut query = tx
        .prepare(
            "SELECT sequence, octet_length(data) FROM arena_claims JOIN blobs USING (blobid)
         WHERE arena = ?1 ORDER BY sequence",
        )
        .map_err(backend)?;
    let mut rows = query.rows((id,)).map_err(backend)?;
    while let Some(mut row) = rows.next().map_err(backend)? {
        let seq = row.column::<i64>(0).map_err(backend)?;
        let size =
            u64::from(u32::try_from(row.column::<i64>(1).map_err(backend)?).map_err(backend)?);
        if size >= remaining {
            drop(rows);
            tx.execute(
                "DELETE FROM arena_claims WHERE arena = ?1 AND sequence <= ?2",
                (id, seq),
            )
            .map_err(backend)?;
            break;
        }
        remaining -= size;
    }
    Ok(())
}

fn move_claims(tx: &Connection, id: ScopeId, parent: ScopeId) -> Result<(), Error> {
    let (policy, _) = require_open(tx, parent)?;
    let id = id.number();
    if parent == ScopeId::ROOT {
        tx.execute(
            "UPDATE blobs SET arena_root = 1 WHERE blobid IN
             (SELECT blobid FROM arena_claims WHERE arena = ?1)",
            (id,),
        )
        .map_err(backend)?;
        return Ok(());
    }
    let parent = parent.number();
    let expires = deadline(policy);
    tx.execute(
        "UPDATE arena_claims SET expires = ?3 WHERE arena = ?2 AND blobid IN
         (SELECT blobid FROM arena_claims WHERE arena = ?1)",
        (id, parent, expires),
    )
    .map_err(backend)?;
    tx.execute(
        "DELETE FROM arena_claims WHERE arena = ?1 AND blobid IN
         (SELECT blobid FROM arena_claims WHERE arena = ?2)",
        (id, parent),
    )
    .map_err(backend)?;
    tx.execute(
        "UPDATE arena_claims SET arena = ?2, expires = ?3 WHERE arena = ?1",
        (id, parent, expires),
    )
    .map_err(backend)?;
    Ok(())
}

fn guard(tx: &Connection, scope: Option<ScopeId>, root: &Cid) -> Result<i64, Error> {
    let encoded = root.to_bytes();
    let scope = scope.map(ScopeId::number);
    if let Some(scope) = scope
        && let Some(existing) = tx
            .prepare("SELECT id FROM arena_guards WHERE arena = ?1 AND root = ?2")
            .and_then(|mut query| query.query_row_with((scope, &encoded), |row| row.column(0)))
            .map_err(backend)?
    {
        return Ok(existing);
    }
    let mut query = tx
        .prepare(
            "SELECT blobid, storage, data FROM hashes JOIN blobs USING (blobid)
         WHERE digest = ?1 AND hashfn = ?2",
        )
        .map_err(backend)?;
    let blocks = closure(root, |key| {
        if key.raw_blake3().is_none() && key.raw_sha256().is_none() {
            return Ok(None);
        }
        query
            .query_row_with((key.digest(), key.hash().0 as i64), |row| {
                let id = row.column::<i64>(0)?;
                let storage: String = row.column(1)?;
                Ok(if storage.is_empty() {
                    Ok((id, Bytes::from(row.column::<Vec<u8>>(2)?)))
                } else {
                    Err(backend(UnknownStorage { storage }))
                })
            })
            .map_err(backend)?
            .transpose()
    })?;
    tx.prepare("INSERT INTO arena_guards (arena, root) VALUES (?1, ?2)")
        .and_then(|mut statement| statement.execute((scope, encoded)))
        .map_err(backend)?;
    let id = tx.last_insert_rowid();
    let mut insert = tx
        .prepare("INSERT INTO arena_guard_blocks (guard, blobid) VALUES (?1, ?2)")
        .map_err(backend)?;
    for block in blocks {
        insert.execute((id, block)).map_err(backend)?;
    }
    Ok(id)
}

impl ScopeStorage for SimpleSqliteCas {
    fn create(&self, parent: ScopeId, options: ScopeOptions) -> Result<ScopeId, Error> {
        let (kind, argument) = encode_policy(options.policy)?;
        let meta = encode_meta(&options.meta)?;
        self.scope_transaction(|tx| {
            require_open(tx, parent)?;
            tx.prepare(
                "INSERT INTO arena_scopes (parent, policy, argument, metadata) VALUES (?1, ?2, ?3, ?4)",
            ).and_then(|mut stmt| stmt.execute((parent.number(), kind, argument, meta)))
                .map_err(backend)?;
            decode_id(tx.last_insert_rowid())
        })
    }

    fn describe(&self, id: ScopeId) -> Result<ScopeInfo, Error> {
        describe(&self.reader(), id)
    }

    fn put_in(&self, id: ScopeId, fact: Fact) -> Result<Cid, Error> {
        let fact = match fact.raw_blake3() {
            Some(fact) => fact,
            None => Fact::of(fact.bytes().clone()),
        };
        let write = BlockWrite {
            blake3: *fact.claim(),
            sha256: (self.policy == Sha256Policy::Always)
                .then(|| storage::Sha256::digest_of(fact.bytes())),
            data: fact.bytes().clone(),
        };
        self.scope_transaction(|tx| {
            let (policy, _) = require_open(tx, id)?;
            let block = write
                .store_block(tx, id == ScopeId::ROOT)
                .map_err(backend)?;
            if id != ScopeId::ROOT {
                let expires = deadline(policy);
                tx.prepare(
                    "INSERT INTO arena_claims (arena, blobid, expires) VALUES (?1, ?2, ?3)
                     ON CONFLICT (arena, blobid) DO UPDATE SET expires = excluded.expires
                     WHERE expires IS NOT excluded.expires",
                )
                .and_then(|mut query| query.execute((id.number(), block, expires)))
                .map_err(backend)?;
            }
            Ok(write.blake3.into())
        })
    }

    fn delete_in(&self, id: ScopeId, key: &Cid) -> Result<bool, Error> {
        if id == ScopeId::ROOT || (key.raw_blake3().is_none() && key.raw_sha256().is_none()) {
            return Ok(false);
        }
        self.scope_transaction(|tx| {
            let Some(block) = Self::find_blob(tx, key.hash(), key.digest())? else {
                return Ok(false);
            };
            tx.execute(
                "DELETE FROM arena_claims WHERE arena = ?1 AND blobid = ?2",
                (id.number(), block),
            )
            .map_err(backend)?;
            Ok(tx.changes() != 0)
        })
    }

    fn close_scope(&self, id: ScopeId) -> Result<Reclaimed, Error> {
        if id == ScopeId::ROOT {
            return Ok(Reclaimed::default());
        }
        self.scope_transaction(|tx| {
            let info = describe(tx, id)?;
            if info.closed {
                return Ok(Reclaimed::default());
            }
            let children = tx
                .query_row_with(
                    "SELECT EXISTS (SELECT 1 FROM arena_scopes WHERE parent = ?1 AND closed = 0)",
                    (id.number(),),
                    |row| row.column::<bool>(0),
                )
                .and_then(require_row)
                .map_err(backend)?;
            if children {
                return Err(ScopeError::OpenChildren { id }.into());
            }
            if info.options.policy == RetentionPolicy::PromoteOnClose {
                move_claims(
                    tx,
                    id,
                    info.parent.ok_or_else(|| backend(InvalidScopeMetadata))?,
                )?;
            }
            tx.execute("DELETE FROM arena_claims WHERE arena = ?1", (id.number(),))
                .map_err(backend)?;
            tx.execute(
                "UPDATE arena_scopes SET closed = 1 WHERE id = ?1",
                (id.number(),),
            )
            .map_err(backend)?;
            if info.options.policy == RetentionPolicy::ExplicitSweep {
                return Ok(Reclaimed::default());
            }
            collect(tx)
        })
    }

    fn sweep(&self, id: ScopeId) -> Result<Reclaimed, Error> {
        self.scope_transaction(|tx| {
            let id_number = id.number();
            match describe(tx, id)?.options.policy {
                RetentionPolicy::PinOnly => {
                    tx.execute("DELETE FROM arena_claims WHERE arena = ?1", (id_number,))
                        .map_err(backend)?;
                }
                RetentionPolicy::Ttl { .. } => {
                    tx.execute(
                        "DELETE FROM arena_claims WHERE arena = ?1 AND expires <= ?2",
                        (id_number, now()),
                    )
                    .map_err(backend)?;
                }
                RetentionPolicy::Quota { bytes } => trim(tx, id_number, bytes)?,
                _ => {}
            }
            collect(tx)
        })
    }

    fn pin_root(&self, id: ScopeId, root: &Cid, promote: bool) -> Result<(), Error> {
        self.scope_transaction(|tx| {
            let (_, parent) = require_open(tx, id)?;
            let target = if promote {
                parent.ok_or(ScopeError::Unknown { id })?
            } else {
                id
            };
            guard(tx, Some(target), root)?;
            Ok(())
        })
    }

    fn unpin_root(&self, id: ScopeId, root: &Cid) -> Result<bool, Error> {
        self.scope_transaction(|tx| {
            tx.execute(
                "DELETE FROM arena_guards WHERE arena = ?1 AND root = ?2",
                (id.number(), root.to_bytes()),
            )
            .map_err(backend)?;
            Ok(tx.changes() != 0)
        })
    }

    fn hold(&self, id: ScopeId, root: &Cid) -> Result<i64, Error> {
        self.scope_transaction(|tx| {
            require_open(tx, id)?;
            guard(tx, None, root)
        })
    }

    fn release(&self, reader: i64) -> Result<(), Error> {
        self.scope_transaction(|tx| {
            tx.prepare("DELETE FROM arena_guards WHERE id = ?1 AND arena IS NULL")
                .and_then(|mut query| query.execute((reader,)))
                .map_err(backend)?;
            Ok(())
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        process::Command,
        thread,
        time::{Duration, Instant},
    };

    use covalence_cas_trait::{Cas, Reclaimed, ScopeOptions};
    use covalence_lib_cid::{Blake3, Cid};

    use super::SimpleSqliteCas;

    const CHILD_DB: &str = "COVALENCE_SCOPE_CRASH_DB";
    const CHILD_ID: &str = "COVALENCE_SCOPE_CRASH_ID";

    #[test]
    fn kill_during_close_before_commit() {
        use covalence_cas_trait::ScopeId;

        if let Some(path) = std::env::var_os(CHILD_DB) {
            let marker = PathBuf::from(&path).with_extension("db.committing");
            let store = SimpleSqliteCas::open(path).unwrap();
            {
                let db = store.db();
                db.register_deterministic_function("pause_after_delete", 0, move |_| {
                    fs::write(&marker, []).unwrap();
                    loop {
                        thread::park();
                    }
                })
                .unwrap();
                db.execute_batch(
                    "CREATE TEMP TRIGGER pause_before_commit AFTER DELETE ON blobs
                     BEGIN SELECT pause_after_delete(); END",
                )
                .unwrap();
            }
            let id = std::env::var(CHILD_ID).unwrap().parse().unwrap();
            store
                .into_dyn()
                .open_scope(ScopeId::new(id).unwrap())
                .unwrap()
                .close()
                .unwrap();
            unreachable!("the parent kills the blocked writer");
        }
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("scope.db");
        let marker = tmp.path().join("scope.db.committing");
        let root = SimpleSqliteCas::open(&db).unwrap().into_dyn();
        let scope = root.scope(ScopeOptions::default()).unwrap();
        let pinned = scope.put(vec![1; 4096].into()).unwrap();
        scope.pin(&pinned).unwrap();
        let loose: Cid = Blake3::of(&[2; 4096]).into();
        assert_eq!(scope.put(vec![2; 4096].into()).unwrap(), loose);
        let id = scope.scope_id().unwrap();
        drop((root, scope));

        let mut child = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("simple::scope::tests::kill_during_close_before_commit")
            .env(CHILD_DB, &db)
            .env(CHILD_ID, id.number().to_string())
            .spawn()
            .unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        while !marker.exists() && Instant::now() < until && child.try_wait().unwrap().is_none() {
            thread::sleep(Duration::from_millis(10));
        }
        let reached_commit = marker.exists();
        let _ = child.kill();
        assert!(!child.wait().unwrap().success());
        assert!(
            reached_commit,
            "writer failed to delete a blob before commit"
        );

        let root = SimpleSqliteCas::open(&db).unwrap().into_dyn();
        let scope = root.open_scope(id).unwrap();
        assert!(!scope.scope_info().unwrap().closed);
        assert!(root.has(&loose).unwrap());
        assert!(root.has(&pinned).unwrap());
        assert_eq!(
            scope.close().unwrap(),
            Reclaimed {
                blocks: 1,
                bytes: 4096
            }
        );
        assert!(root.has(&pinned).unwrap());
        assert!(!root.has(&loose).unwrap());
    }
}
