//! Raw BLAKE3 block storage for the SQLite side of the comparison.

use std::{
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

use anyhow::{Result, ensure};
use covalence_lib_cid::Blake3;
use covalence_lib_data::Bytes;
use covalence_lib_sqlite::rusqlite::{
    Connection, OpenFlags, OptionalExtension, TransactionBehavior, params,
};

use crate::bench::Timing;

static NEXT_READER: AtomicUsize = AtomicUsize::new(0);
thread_local! { static READER: usize = NEXT_READER.fetch_add(1, Ordering::Relaxed); }

/// A WAL-backed control with configurable sync and checkpoint settings.
pub(super) struct Sqlite {
    writer: Mutex<Connection>,
    readers: Vec<Mutex<Connection>>,
}

impl Sqlite {
    pub(super) fn open(path: &Path, full: bool, retain_wal: bool) -> Result<Self> {
        let writer = Connection::open(path)?;
        writer.execute_batch("PRAGMA auto_vacuum = INCREMENTAL; PRAGMA journal_mode = WAL;")?;
        writer.pragma_update(None, "synchronous", if full { "FULL" } else { "NORMAL" })?;
        if retain_wal {
            writer.pragma_update(None, "wal_autocheckpoint", 0)?;
        }
        writer.execute_batch(
            "CREATE TABLE IF NOT EXISTS blocks (
                digest BLOB PRIMARY KEY,
                data BLOB NOT NULL
            );",
        )?;
        let count = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
        let mut readers = Vec::with_capacity(count);
        for _ in 0..count {
            let reader = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            reader.pragma_update(None, "cache_size", -512)?;
            readers.push(Mutex::new(reader));
        }
        Ok(Self {
            writer: Mutex::new(writer),
            readers,
        })
    }

    pub(super) fn put(&self, keys: &[Blake3], bodies: &[Bytes]) -> Result<Timing> {
        let proposed: Vec<_> = bodies.iter().map(|bytes| Blake3::of(bytes)).collect();
        ensure!(proposed == keys, "SQLite put fixture has inconsistent keys");
        let queued = Instant::now();
        let mut writer = self.writer.lock().unwrap();
        let writer_wait_ns = queued.elapsed().as_nanos();
        let tx = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut insert = tx.prepare_cached("INSERT OR IGNORE INTO blocks VALUES (?1, ?2)")?;
            for (key, body) in proposed.iter().zip(bodies) {
                insert.execute(params![key.digest(), body.as_ref()])?;
            }
        }
        let start = Instant::now();
        tx.commit()?;
        Ok(Timing {
            writer_wait_ns,
            commit_ns: Some(start.elapsed().as_nanos()),
            ..Timing::default()
        })
    }

    pub(super) fn read(
        &self,
        keys: &[Blake3],
        bodies: &[Bytes],
        present: usize,
        payload: bool,
    ) -> Result<Timing> {
        let start = Instant::now();
        let mut db = READER.with(|i| self.readers[i % self.readers.len()].lock().unwrap());
        let reader_wait_ns = start.elapsed().as_nanos();
        let tx = db.transaction()?;
        if payload {
            let mut select = tx.prepare_cached("SELECT data FROM blocks WHERE digest = ?1")?;
            for (key, expected) in keys.iter().zip(bodies) {
                let data: Vec<u8> = select.query_row([key.digest().as_slice()], |r| r.get(0))?;
                ensure!(
                    Blake3::of(&data) == *key && &data[..] == expected.as_ref(),
                    "SQLite returned different bytes"
                );
            }
        } else {
            let mut select = tx.prepare_cached("SELECT 1 FROM blocks WHERE digest = ?1")?;
            for (i, key) in keys.iter().enumerate() {
                let found = select
                    .query_row([key.digest().as_slice()], |_| Ok(()))
                    .optional()?;
                ensure!(found.is_some() == (i < present), "SQLite presence mismatch");
            }
        }
        tx.commit()?;
        Ok(Timing {
            reader_wait_ns,
            ..Timing::default()
        })
    }

    pub(super) fn checkpoint(&self) -> Result<()> {
        let busy: i64 = self.writer.lock().unwrap().query_row(
            "PRAGMA wal_checkpoint(TRUNCATE)",
            [],
            |row| row.get(0),
        )?;
        ensure!(busy == 0, "SQLite checkpoint is busy");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wal_controls_commit_and_read_verified_blocks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Sqlite::open(&dir.path().join("blocks.sqlite"), true, true)?;
        {
            let writer = store.writer.lock().unwrap();
            let sync: i64 = writer.pragma_query_value(None, "synchronous", |row| row.get(0))?;
            let auto: i64 =
                writer.pragma_query_value(None, "wal_autocheckpoint", |row| row.get(0))?;
            assert_eq!((sync, auto), (2, 0));
        }

        let first = Bytes::from_static(b"first");
        let next = Bytes::from_static(b"next");
        let keys = [Blake3::of(&first), Blake3::of(&next)];
        let bodies = [first, next];
        store.put(&keys, &bodies)?;
        store.read(&keys, &bodies, 2, true)?;
        store.read(&[keys[0], Blake3::of(b"absent")], &[], 1, false)?;
        store.checkpoint()
    }
}
