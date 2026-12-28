#![forbid(unsafe_code)]

use std::{
    path::Path,
    sync::{
        Mutex, MutexGuard, PoisonError, TryLockError,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

use crate::{Connection, Result};

/// Read-only connections to one file, for many threads.
///
/// With a write-ahead log, they read while another connection commits.
/// There is one for each CPU, up to eight. Drop them before the last
/// connection that can write, which then cleans up the log.
pub struct Readers(Vec<Mutex<Connection>>);

// Spread waiters across the connections when all of them are busy.
// The thread holds only a number, so dropping `Readers` closes every file.
static NEXT: AtomicUsize = AtomicUsize::new(0);
thread_local! { static READER: usize = NEXT.fetch_add(1, Ordering::Relaxed); }

impl Readers {
    /// Open the file at `path`, and run `prepare` on each connection.
    pub fn open(
        path: impl AsRef<Path>,
        prepare: impl Fn(&Connection) -> Result<()>,
    ) -> Result<Self> {
        let count = thread::available_parallelism().map_or(1, |n| n.get().min(8));
        (0..count)
            .map(|_| {
                let reader = Connection::open_read_only(&path)?;
                prepare(&reader)?;
                Ok(Mutex::new(reader))
            })
            .collect::<Result<_>>()
            .map(Self)
    }

    /// Take the first idle connection, waiting if the pool is busy.
    ///
    /// Calls on the same thread can use different connections.
    pub fn get(&self) -> MutexGuard<'_, Connection> {
        // When callers take turns, reuse one SQLite page cache even if the
        // next call comes from a different thread. Never hold two locks.
        for reader in &self.0 {
            match reader.try_lock() {
                Ok(guard) => return guard,
                Err(TryLockError::Poisoned(error)) => return error.into_inner(),
                Err(TryLockError::WouldBlock) => continue,
            }
        }
        READER.with(|reader| Self::lock(&self.0[reader % self.0.len()]))
    }

    /// Every connection in turn, such as to change a setting.
    pub fn iter(&self) -> impl Iterator<Item = MutexGuard<'_, Connection>> {
        self.0.iter().map(Self::lock)
    }

    fn lock(reader: &Mutex<Connection>) -> MutexGuard<'_, Connection> {
        // A transaction that a panic interrupted is rolled back when dropped.
        reader.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::mpsc::channel, time::Duration};

    use super::*;
    use crate::Transaction;

    #[test]
    fn serial_callers_reuse_a_reader_but_do_not_wait_for_a_busy_one() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("readers.db");
        let writer = Connection::open(&path)?;
        writer.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE t (n INTEGER)")?;
        // Exercise two slots even on a single CPU.
        let readers = Readers(vec![
            Mutex::new(Connection::open_read_only(&path)?),
            Mutex::new(Connection::open_read_only(&path)?),
        ]);
        let count = |db: &Connection| {
            db.query_row_with("SELECT count(*) FROM t", (), |row| row.column::<i64>(0))
        };
        let (send, recv) = channel();
        thread::scope(|scope| {
            let first = readers.get();
            assert!(readers.0[0].try_lock().is_err());
            let snapshot = Transaction::deferred(&first)?;
            assert_eq!(count(&snapshot)?, Some(0));
            writer.execute_batch("INSERT INTO t VALUES (1)")?;
            scope.spawn(|| send.send(count(&readers.get())).unwrap());
            assert_eq!(recv.recv_timeout(Duration::from_secs(5)).unwrap()?, Some(1));
            assert_eq!(count(&snapshot)?, Some(0));
            snapshot.commit()
        })?;
        // Consecutive threads get the same slot, not its old snapshot.
        for _ in 0..2 {
            thread::scope(|scope| {
                scope.spawn(|| {
                    let reused = readers.get();
                    assert!(readers.0[0].try_lock().is_err());
                    assert_eq!(count(&reused).unwrap(), Some(1));
                });
            });
        }
        Ok(())
    }

    #[test]
    fn a_panicking_reader_releases_its_transaction() -> Result<()> {
        let readers = Readers(vec![Mutex::new(Connection::open_in_memory()?)]);
        thread::scope(|scope| {
            let failed = scope.spawn(|| {
                let reader = readers.get();
                let _transaction = Transaction::deferred(&reader).unwrap();
                panic!("interrupted read");
            });
            assert!(failed.join().is_err());
        });
        assert!(readers.get().is_autocommit());
        Ok(())
    }
}
