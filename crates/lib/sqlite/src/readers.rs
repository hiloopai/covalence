#![forbid(unsafe_code)]

use std::{
    path::Path,
    sync::{
        Mutex, MutexGuard, PoisonError,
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

// Keeping a thread on one connection keeps that connection's cache useful.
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

    /// A connection for this thread, once no other thread uses it.
    pub fn get(&self) -> MutexGuard<'_, Connection> {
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
