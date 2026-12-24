#![forbid(unsafe_code)]

use std::time::{Duration, Instant};

use crate::{Result, ResultCode};

/// How long a connection waits for a lock, and [`retry_busy`] keeps trying.
pub(crate) const LIMIT: Duration = Duration::from_secs(5);

/// Runs `step` again while it fails with [`ResultCode::BUSY`], for up to five
/// seconds.
///
/// Use it to set up a file that others may open at the same time, such as for
/// `PRAGMA journal_mode = WAL`. Connections opening a new file at once can each
/// hold a shared lock while asking for a write lock. SQLite then fails one at
/// once, whatever its busy timeout, rather than wait for a lock it could never
/// get. That one has released its locks, so trying again after the other
/// finishes succeeds.
pub fn retry_busy<T>(mut step: impl FnMut() -> Result<T>) -> Result<T> {
    let deadline = Instant::now() + LIMIT;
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
