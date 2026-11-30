#![forbid(unsafe_code)]

use covalence_lib_data::Bytes;

use crate::{
    ColumnType, Connection, Error, Params, Result, ResultCode, Statement, StepResult, misuse,
};

/// A borrowed input value copied into SQLite when bound.
#[derive(Clone, Copy, Debug)]
pub enum ValueRef<'a> {
    /// SQL NULL.
    Null,
    /// A signed integer.
    Integer(i64),
    /// A floating-point number.
    Real(f64),
    /// UTF-8 text.
    Text(&'a str),
    /// Arbitrary bytes, including an empty blob.
    Blob(&'a [u8]),
}

/// A copied SQLite output value tagged with its storage class when read.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    /// SQL NULL.
    Null,
    /// A signed integer.
    Integer(i64),
    /// A floating-point number.
    Real(f64),
    /// Text bytes, which a corrupt database may encode as invalid UTF-8.
    Text(Vec<u8>),
    /// Arbitrary bytes, including an empty blob.
    Blob(Vec<u8>),
}

/// A Rust value that can be read directly from a result column.
///
/// Built-in implementations check SQLite storage classes without coercion.
/// Text and blob values are copied into Rust ownership before returning.
/// `Option<T>` maps SQL NULL to its outermost `None`. Nested options cannot
/// distinguish additional null states: non-NULL text read as
/// `Option<Option<String>>` is `Some(Some(text))`.
pub trait FromColumn: Sized {
    /// Reads one column from the current result.
    fn from_column(row: &mut StepResult<'_>, index: usize) -> Result<Self>;
}

fn require_type(row: &mut StepResult<'_>, index: usize, kind: ColumnType) -> Result<()> {
    if row.statement.column_type(index)? == kind {
        Ok(())
    } else {
        Err(Error::new(ResultCode::MISMATCH))
    }
}

impl FromColumn for i64 {
    fn from_column(row: &mut StepResult<'_>, index: usize) -> Result<Self> {
        require_type(row, index, ColumnType::Integer)?;
        row.statement.column_int64(index)
    }
}

macro_rules! integer_columns {
    ($($ty:ty),+ $(,)?) => {$(
        impl FromColumn for $ty {
            fn from_column(row: &mut StepResult<'_>, index: usize) -> Result<Self> {
                Self::try_from(i64::from_column(row, index)?)
                    .map_err(|_| Error::new(ResultCode::MISMATCH))
            }
        }
    )+};
}

integer_columns!(i32, u8, u16, u32, u64, usize);

impl FromColumn for bool {
    fn from_column(row: &mut StepResult<'_>, index: usize) -> Result<Self> {
        i64::from_column(row, index).map(|value| value != 0)
    }
}

impl<T: FromColumn> FromColumn for Option<T> {
    fn from_column(row: &mut StepResult<'_>, index: usize) -> Result<Self> {
        if row.statement.column_type(index)? == ColumnType::Null {
            Ok(None)
        } else {
            T::from_column(row, index).map(Some)
        }
    }
}

impl FromColumn for f64 {
    fn from_column(row: &mut StepResult<'_>, index: usize) -> Result<Self> {
        require_type(row, index, ColumnType::Real)?;
        row.statement.column_double(index)
    }
}

impl FromColumn for String {
    fn from_column(row: &mut StepResult<'_>, index: usize) -> Result<Self> {
        require_type(row, index, ColumnType::Text)?;
        let bytes = row
            .statement
            .column_text(index)?
            .ok_or_else(|| Error::new(ResultCode::MISMATCH))?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| Error::new(ResultCode::MISMATCH))
    }
}

impl FromColumn for Vec<u8> {
    fn from_column(row: &mut StepResult<'_>, index: usize) -> Result<Self> {
        require_type(row, index, ColumnType::Blob)?;
        row.statement
            .column_blob(index)?
            .map(<[u8]>::to_vec)
            .ok_or_else(|| Error::new(ResultCode::MISMATCH))
    }
}

impl<const N: usize> FromColumn for [u8; N] {
    fn from_column(row: &mut StepResult<'_>, index: usize) -> Result<Self> {
        require_type(row, index, ColumnType::Blob)?;
        row.statement
            .column_blob(index)?
            .ok_or_else(|| Error::new(ResultCode::MISMATCH))?
            .try_into()
            .map_err(|_| Error::new(ResultCode::MISMATCH))
    }
}

impl FromColumn for Bytes {
    fn from_column(row: &mut StepResult<'_>, index: usize) -> Result<Self> {
        require_type(row, index, ColumnType::Blob)?;
        row.statement
            .column_blob(index)?
            .map(Self::copy_from_slice)
            .ok_or_else(|| Error::new(ResultCode::MISMATCH))
    }
}

impl FromColumn for Value {
    fn from_column(row: &mut StepResult<'_>, index: usize) -> Result<Self> {
        Ok(match row.statement.column_type(index)? {
            ColumnType::Null => Self::Null,
            ColumnType::Integer => Self::Integer(row.statement.column_int64(index)?),
            ColumnType::Real => Self::Real(row.statement.column_double(index)?),
            ColumnType::Text => {
                let bytes = row
                    .statement
                    .column_text(index)?
                    .ok_or_else(|| Error::new(ResultCode::MISMATCH))?;
                Self::Text(bytes.to_vec())
            }
            ColumnType::Blob => {
                let bytes = row
                    .statement
                    .column_blob(index)?
                    .ok_or_else(|| Error::new(ResultCode::MISMATCH))?;
                Self::Blob(bytes.to_vec())
            }
        })
    }
}

impl Connection {
    /// Runs SQL statements in order, discarding returned rows.
    ///
    /// An error stops the batch; this method does not start a transaction.
    pub fn execute_batch(&self, mut sql: &str) -> Result<()> {
        while !sql.is_empty() {
            let (statement, rest) = self.prepare_prefix(sql)?;
            sql = rest;
            if let Some(mut statement) = statement {
                while statement.step_raw()? {}
            }
        }
        Ok(())
    }

    /// Executes a statement that returns no rows.
    pub fn execute(&self, sql: &str, params: impl Params) -> Result<()> {
        self.prepare(sql)?.execute(params)
    }

    /// Executes a write and returns the number of rows changed.
    ///
    /// Hold exclusive access to this connection and its statements so no
    /// concurrent writes can replace the count before it is returned.
    pub fn execute_changed(&self, sql: &str, params: impl Params) -> Result<usize> {
        self.execute(sql, params)?;
        usize::try_from(self.changes()).map_err(|_| misuse("change count exceeds usize::MAX"))
    }

    /// Reads one row or returns an error if no row is available.
    pub fn query_one_with<T>(
        &self,
        sql: &str,
        params: impl Params,
        read: impl FnOnce(&mut StepResult<'_>) -> Result<T>,
    ) -> Result<T> {
        self.prepare(sql)?.query_one_with(params, read)
    }

    /// Reads the first row with `read`, or returns `None` when no row is available.
    pub fn query_row_with<T>(
        &self,
        sql: &str,
        params: impl Params,
        read: impl FnOnce(&mut StepResult<'_>) -> Result<T>,
    ) -> Result<Option<T>> {
        self.prepare(sql)?.query_row_with(params, read)
    }
}

impl Statement {
    /// Resets execution and copies every parameter, clearing previous bindings.
    ///
    /// The number of values must match the highest parameter index.
    pub fn bind(&mut self, params: impl Params) -> Result<()> {
        self.reset_and_clear_bindings()?;
        let params = params.values();
        if params.len() != self.parameter_count() {
            return Err(misuse("parameter count does not match statement"));
        }
        for (index, value) in params.enumerate() {
            let index = index + 1;
            match value {
                ValueRef::Null => self.bind_null(index)?,
                ValueRef::Integer(value) => self.bind_int64(index, value)?,
                ValueRef::Real(value) => self.bind_double(index, value)?,
                ValueRef::Text(value) => self.bind_text(index, value)?,
                ValueRef::Blob(value) => self.bind_blob(index, value)?,
            }
        }
        Ok(())
    }

    /// Executes with copied parameters, rejecting a statement that returns rows.
    pub fn execute(&mut self, params: impl Params) -> Result<()> {
        self.bind(params)?;
        if self.step_raw()? {
            Err(misuse("execute returned a row"))
        } else {
            Ok(())
        }
    }

    /// Reads one row or returns an error if no row is available.
    pub fn query_one_with<T>(
        &mut self,
        params: impl Params,
        read: impl FnOnce(&mut StepResult<'_>) -> Result<T>,
    ) -> Result<T> {
        self.query_row_with(params, read)?
            .ok_or_else(|| Error::with_message(ResultCode::DONE, "query returned no rows"))
    }

    /// Reads the first row with `read`, resetting execution before returning.
    ///
    /// Returns `None` without calling `read` when no row is available. Execution
    /// is reset after binding, stepping or reading errors as well.
    pub fn query_row_with<T>(
        &mut self,
        params: impl Params,
        read: impl FnOnce(&mut StepResult<'_>) -> Result<T>,
    ) -> Result<Option<T>> {
        let result = self.bind(params).and_then(|()| {
            if self.step_raw()? {
                read(&mut StepResult { statement: self }).map(Some)
            } else {
                Ok(None)
            }
        });
        let reset = self.reset();
        result.and_then(|value| reset.map(|()| value))
    }
}
