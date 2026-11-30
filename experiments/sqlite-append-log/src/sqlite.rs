//! Raw BLAKE3 block storage for the SQLite side of the comparison.

use std::{
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

use anyhow::{Context as _, Result, ensure};
use covalence_lib_cid::Blake3;
use covalence_lib_data::Bytes;
use covalence_lib_sqlite::{Connection, Statement};

use crate::bench::Timing;

static NEXT_READER: AtomicUsize = AtomicUsize::new(0);
thread_local! { static READER: usize = NEXT_READER.fetch_add(1, Ordering::Relaxed); }

/// A WAL-backed control with configurable sync and checkpoint settings.
pub(super) struct Sqlite {
    writer: Mutex<Writer>,
    readers: Vec<Mutex<Reader>>,
}

struct Writer {
    db: Connection,
    insert: Statement,
}

struct Reader {
    db: Connection,
    select_data: Statement,
    select_present: Statement,
}

impl Sqlite {
    pub(super) fn open(path: &Path, full: bool, retain_wal: bool) -> Result<Self> {
        let writer = Connection::open(path)?;
        writer.execute_batch("PRAGMA auto_vacuum = INCREMENTAL; PRAGMA journal_mode = WAL;")?;
        writer.execute_batch(if full {
            "PRAGMA synchronous = FULL"
        } else {
            "PRAGMA synchronous = NORMAL"
        })?;
        if retain_wal {
            writer.execute_batch("PRAGMA wal_autocheckpoint = 0")?;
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
            let reader = Connection::open_read_only(path)?;
            reader.execute_batch("PRAGMA cache_size = -512")?;
            readers.push(Mutex::new(Reader {
                select_data: reader.prepare("SELECT data FROM blocks WHERE digest = ?1")?,
                select_present: reader.prepare("SELECT 1 FROM blocks WHERE digest = ?1")?,
                db: reader,
            }));
        }
        Ok(Self {
            writer: Mutex::new(Writer {
                insert: writer.prepare("INSERT OR IGNORE INTO blocks VALUES (?1, ?2)")?,
                db: writer,
            }),
            readers,
        })
    }

    pub(super) fn put(&self, keys: &[Blake3], bodies: &[Bytes]) -> Result<Timing> {
        let proposed: Vec<_> = bodies.iter().map(|bytes| Blake3::of(bytes)).collect();
        ensure!(proposed == keys, "SQLite put fixture has inconsistent keys");
        let queued = Instant::now();
        let mut writer = self.writer.lock().unwrap();
        let writer_wait_ns = queued.elapsed().as_nanos();
        let Writer { db, insert } = &mut *writer;
        let commit_ns = transaction(db, "BEGIN IMMEDIATE", || {
            for (key, body) in proposed.iter().zip(bodies) {
                insert.execute((key.digest(), body.as_ref()))?;
            }
            Ok(())
        })?;
        Ok(Timing {
            writer_wait_ns,
            commit_ns: Some(commit_ns),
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
        let mut reader = READER.with(|i| self.readers[i % self.readers.len()].lock().unwrap());
        let reader_wait_ns = start.elapsed().as_nanos();
        let Reader {
            db,
            select_data,
            select_present,
        } = &mut *reader;
        transaction(db, "BEGIN", || {
            if payload {
                for (key, expected) in keys.iter().zip(bodies) {
                    let data: Vec<u8> = select_data
                        .query_row_with((key.digest(),), |row| row.column(0))?
                        .context("SQLite block is missing")?;
                    ensure!(
                        Blake3::of(&data) == *key && &data[..] == expected.as_ref(),
                        "SQLite returned different bytes"
                    );
                }
            } else {
                for (i, key) in keys.iter().enumerate() {
                    let found = select_present.query_row_with((key.digest(),), |_| Ok(()))?;
                    ensure!(found.is_some() == (i < present), "SQLite presence mismatch");
                }
            }
            Ok(())
        })?;
        Ok(Timing {
            reader_wait_ns,
            ..Timing::default()
        })
    }

    pub(super) fn checkpoint(&self) -> Result<()> {
        let busy: i64 = self
            .writer
            .lock()
            .unwrap()
            .db
            .query_row_with("PRAGMA wal_checkpoint(TRUNCATE)", (), |row| row.column(0))?
            .context("SQLite checkpoint returned no result")?;
        ensure!(busy == 0, "SQLite checkpoint is busy");
        Ok(())
    }
}

fn transaction(db: &Connection, begin: &str, work: impl FnOnce() -> Result<()>) -> Result<u128> {
    db.execute_batch(begin)?;
    let result = work().and_then(|()| {
        let start = Instant::now();
        db.execute_batch("COMMIT")?;
        Ok(start.elapsed().as_nanos())
    });
    if result.is_err() {
        let _ = db.execute_batch("ROLLBACK");
    }
    result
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
            let sync: Option<i64> = writer
                .db
                .query_row_with("PRAGMA synchronous", (), |row| row.column(0))?;
            let auto: Option<i64> =
                writer
                    .db
                    .query_row_with("PRAGMA wal_autocheckpoint", (), |row| row.column(0))?;
            assert_eq!((sync, auto), (Some(2), Some(0)));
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
