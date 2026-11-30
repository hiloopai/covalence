#![forbid(unsafe_code)]
//! Typed access to one step's result columns.

use crate::{FromColumn, Result, Statement};

/// A borrowed result handle that copies selected columns into Rust values.
///
/// This handle prevents advancing, resetting or finalizing the statement while
/// it is in use. Dropping it releases the borrow; it does not reset the cursor.
/// Built-in column conversions check SQLite storage classes without coercion.
/// Returned values own their contents and can outlive the handle.
///
/// ```compile_fail
/// use covalence_lib_sqlite::Connection;
/// let mut statement = Connection::open_in_memory().unwrap().prepare("SELECT 1").unwrap();
/// let mut row = statement.step().unwrap().unwrap();
/// statement.reset().unwrap(); // The result still borrows this statement.
/// assert_eq!(row.column::<i64>(0).unwrap(), 1);
/// ```
pub struct StepResult<'statement> {
    pub(super) statement: &'statement mut Statement,
}

impl Statement {
    /// Advances to a borrowed result, or `None` when execution finishes.
    ///
    /// This method allocates no Rust row or value buffers.
    pub fn step(&mut self) -> Result<Option<StepResult<'_>>> {
        if self.step_raw()? {
            Ok(Some(StepResult { statement: self }))
        } else {
            Ok(None)
        }
    }
}

impl StepResult<'_> {
    /// Returns the number of columns in this row.
    pub fn column_count(&self) -> usize {
        self.statement.data_count()
    }

    /// Copies one column as the requested Rust type.
    ///
    /// Built-in conversions reject out-of-range indices and incompatible
    /// storage classes without SQLite coercion.
    pub fn column<T: FromColumn>(&mut self, index: usize) -> Result<T> {
        T::from_column(self, index)
    }
}
