#![forbid(unsafe_code)]

use crate::{Connection, Result};

/// An explicit SQLite transaction that rolls back on drop.
///
/// The transaction applies to the entire connection. Hold exclusive access
/// to the connection and its statements for the transaction’s lifetime.
pub struct Transaction<'a> {
    connection: &'a Connection,
    active: bool,
}

impl<'a> Transaction<'a> {
    /// Starts a deferred read or write transaction.
    pub fn deferred(connection: &'a Connection) -> Result<Self> {
        Self::begin(connection, "BEGIN DEFERRED")
    }

    /// Starts a transaction and acquires the write lock immediately.
    pub fn immediate(connection: &'a Connection) -> Result<Self> {
        Self::begin(connection, "BEGIN IMMEDIATE")
    }

    fn begin(connection: &'a Connection, sql: &str) -> Result<Self> {
        connection.execute_batch(sql)?;
        Ok(Self {
            connection,
            active: true,
        })
    }

    /// Commits changes, rolling back on drop if the commit fails.
    pub fn commit(mut self) -> Result<()> {
        self.connection.execute_batch("COMMIT")?;
        self.active = false;
        Ok(())
    }

    /// Rolls back the transaction and reports any SQLite error.
    pub fn rollback(mut self) -> Result<()> {
        self.connection.execute_batch("ROLLBACK")?;
        self.active = false;
        Ok(())
    }
}

impl std::ops::Deref for Transaction<'_> {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        self.connection
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        if self.active && !self.connection.is_autocommit() {
            let _ = self.connection.execute_batch("ROLLBACK");
        }
    }
}
