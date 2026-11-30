#![forbid(unsafe_code)]
//! Borrowed cursors and iterators over copied query results.

use std::iter::FusedIterator;

use crate::{Params, Result, Statement, StepResult};

/// A query cursor that borrows its statement until closed or dropped.
///
/// Completion and stepping errors reset execution and end this cursor. Dropping
/// an unfinished cursor also resets execution, discarding cleanup errors; use
/// [`Self::finish`] to check them. Resetting retains parameter bindings.
///
/// ```compile_fail
/// use covalence_lib_sqlite::Connection;
/// let mut statement = Connection::open_in_memory().unwrap().prepare("SELECT 1").unwrap();
/// let mut rows = statement.rows(()).unwrap();
/// let mut first = rows.next().unwrap().unwrap();
/// rows.next().unwrap(); // Cannot advance while the previous result is borrowed.
/// assert_eq!(first.column::<i64>(0).unwrap(), 1);
/// ```
#[must_use = "rows must be advanced to execute the statement"]
pub struct Rows<'statement> {
    statement: &'statement mut Statement,
    done: bool,
}

impl Statement {
    /// Copies parameters and starts a cursor before its first row.
    ///
    /// Binding resets execution and clears previous bindings. The cursor keeps
    /// this statement borrowed until it is finished or dropped.
    pub fn rows(&mut self, params: impl Params) -> Result<Rows<'_>> {
        self.bind(params)?;
        Ok(Rows {
            statement: self,
            done: false,
        })
    }
}

impl<'statement> Rows<'statement> {
    /// Advances to a borrowed result, or `None` after execution finishes.
    ///
    /// The result prevents advancing this cursor while it is in use. Completion
    /// and stepping errors reset the statement; an error is returned once, and
    /// later calls return `None`.
    #[allow(
        clippy::should_implement_trait,
        reason = "the result borrows this cursor; Iterator cannot express that lifetime"
    )]
    pub fn next(&mut self) -> Result<Option<StepResult<'_>>> {
        if self.done {
            return Ok(None);
        }
        match self.statement.step_raw() {
            Ok(true) => Ok(Some(StepResult {
                statement: &mut *self.statement,
            })),
            Ok(false) => {
                self.close()?;
                Ok(None)
            }
            Err(error) => {
                let _ = self.close();
                Err(error)
            }
        }
    }

    /// Maps selected columns into results that do not borrow the SQLite row.
    ///
    /// The returned iterator stops after completion or its first stepping,
    /// conversion or cleanup error. A failure is yielded once as `Err`.
    ///
    /// ```
    /// use covalence_lib_sqlite::{Connection, Result};
    /// let connection = Connection::open_in_memory()?;
    /// let mut statement = connection.prepare("SELECT 1, 'one' UNION ALL SELECT 2, 'two'")?;
    /// let values = statement.rows(())?.map(|row| {
    ///     Ok((row.column::<i64>(0)?, row.column::<String>(1)?))
    /// }).collect::<Result<Vec<_>>>()?;
    /// assert_eq!(values, [(1, "one".into()), (2, "two".into())]);
    /// # Ok::<(), covalence_lib_sqlite::Error>(())
    /// ```
    ///
    /// ```compile_fail
    /// use covalence_lib_sqlite::{Connection, Result};
    /// let mut statement = Connection::open_in_memory().unwrap().prepare("SELECT 1").unwrap();
    /// let borrowed = statement.rows(()).unwrap().map(|row| Ok(row))
    ///     .collect::<Result<Vec<_>>>().unwrap(); // A result handle cannot escape the reader.
    /// assert_eq!(borrowed.len(), 1);
    /// ```
    pub fn map<T, F>(self, read: F) -> MappedRows<'statement, F>
    where
        F: FnMut(&mut StepResult<'_>) -> Result<T>,
    {
        MappedRows { rows: self, read }
    }

    /// Resets unfinished execution and reports cleanup errors.
    ///
    /// This closes the cursor without stepping through remaining rows. A cursor
    /// that already finished or reported an error returns `Ok(())`.
    pub fn finish(mut self) -> Result<()> {
        self.close()
    }

    fn close(&mut self) -> Result<()> {
        if self.done {
            return Ok(());
        }
        self.done = true;
        self.statement.reset()
    }
}

impl Drop for Rows<'_> {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

/// An iterator that copies selected columns through a user-supplied reader.
///
/// Each item is a copied result or an error. The iterator ends after its first
/// error and resets its statement when finished or dropped. Dropping discards
/// cleanup errors; use [`Self::finish`] to check them when stopping early.
#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct MappedRows<'statement, F> {
    rows: Rows<'statement>,
    read: F,
}

impl<F> MappedRows<'_, F> {
    /// Resets unfinished execution and reports cleanup errors.
    ///
    /// This closes the iterator without reading its remaining rows. An iterator
    /// that already finished or reported an error returns `Ok(())`.
    pub fn finish(self) -> Result<()> {
        self.rows.finish()
    }
}

impl<T, F> Iterator for MappedRows<'_, F>
where
    F: FnMut(&mut StepResult<'_>) -> Result<T>,
{
    type Item = Result<T>;

    fn next(&mut self) -> Option<Self::Item> {
        let result = match self.rows.next() {
            Ok(Some(mut row)) => (self.read)(&mut row),
            Ok(None) => return None,
            Err(error) => return Some(Err(error)),
        };
        if result.is_err() {
            let _ = self.rows.close();
        }
        Some(result)
    }
}

impl<T, F> FusedIterator for MappedRows<'_, F> where F: FnMut(&mut StepResult<'_>) -> Result<T> {}
