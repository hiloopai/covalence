#![doc = include_str!("../README.md")]
#![deny(missing_docs)]
#![allow(
    unsafe_code,
    reason = "this crate contains the audited SQLite FFI boundary"
)]

use std::ffi::{CStr, CString, c_int};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex, OnceLock, atomic::AtomicUsize};
use std::time::Duration;

use libsqlite3_sys as ffi;

mod busy;
mod error;
mod function;
mod group;
mod params;
mod progress;
mod query;
mod readers;
mod rows;
mod step;
mod transaction;
pub mod vfs;
pub use busy::retry_busy;
pub use error::{Error, ResultCode};
pub use function::{FunctionArgs, FunctionSafety};
pub use group::GroupCommit;
pub use params::{Params, ToSql};
pub use query::{FromColumn, Value, ValueRef};
pub use readers::Readers;
pub use rows::{MappedRows, Rows};
pub use step::StepResult;
pub use transaction::Transaction;

unsafe extern "C" {
    // libsqlite3-sys omits this binding, but bundled SQLite exports it.
    // Unlike close(), it defers destruction until statements are finalized.
    fn sqlite3_close_v2(db: *mut ffi::sqlite3) -> c_int;
}

fn error(code: c_int) -> Error {
    Error::new(ResultCode::new(code))
}

fn check(code: c_int) -> Result<()> {
    if code == ffi::SQLITE_OK {
        Ok(())
    } else {
        Err(error(code))
    }
}

/// The result of a SQLite operation.
pub type Result<T> = std::result::Result<T, Error>;

fn misuse(message: impl Into<Box<str>>) -> Error {
    Error::with_message(ResultCode::MISUSE, message)
}

fn cstring(value: impl AsRef<[u8]>) -> Result<CString> {
    CString::new(value.as_ref()).map_err(|_| misuse("string contains a NUL byte"))
}

// Preparing a second statement can itself change PRAGMAs. Accept only empty
// separators and comments without ever asking SQLite to compile the tail.
fn is_empty_sql(sql: &str) -> bool {
    let mut rest = sql.as_bytes();
    loop {
        while rest
            .first()
            .is_some_and(|byte| byte.is_ascii_whitespace() || *byte == b';')
        {
            rest = &rest[1..];
        }
        if rest.starts_with(b"--") {
            rest = rest
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(&[], |end| &rest[end + 1..]);
        } else if rest.starts_with(b"/*") {
            rest = rest[2..]
                .windows(2)
                .position(|pair| pair == b"*/")
                .map_or(&[], |end| &rest[end + 4..]);
        } else {
            return rest.is_empty();
        }
    }
}

/// An open database whose statements can outlive the connection value.
///
/// SQLite serializes calls on this connection; there is no Rust connection
/// mutex around queries.
/// Transactions belong to the whole connection, so callers coordinate related
/// calls when sharing it or its statements between threads.
#[derive(Debug)]
pub struct Connection(NonNull<ffi::sqlite3>, OnceLock<Arc<AtomicUsize>>);

// SAFETY: opening requires FULLMUTEX and a non-null native mutex. SQLite
// serializes individual calls; no unsynchronized connection counters are read.
unsafe impl Send for Connection {}
// SAFETY: the same native serialization protects shared access.
unsafe impl Sync for Connection {}

impl Drop for Connection {
    fn drop(&mut self) {
        if self.1.get().is_some() {
            self.stop_counting_progress();
        }
        // SAFETY: this is the handle's only owner. SQLite defers reclamation
        // while statements remain. Borrowed blobs keep this owner alive.
        let code = unsafe { sqlite3_close_v2(self.0.as_ptr()) };
        debug_assert_eq!(code, ffi::SQLITE_OK);
    }
}

impl Connection {
    /// Sets how long SQLite waits for a database lock before reporting busy.
    pub fn busy_timeout(&self, timeout: Duration) -> Result<()> {
        let millis = c_int::try_from(timeout.as_millis())
            .map_err(|_| misuse("busy timeout exceeds c_int::MAX milliseconds"))?;
        // SAFETY: FULLMUTEX serializes access to the live connection.
        check(unsafe { ffi::sqlite3_busy_timeout(self.0.as_ptr(), millis) })
    }

    /// Reports whether the connection is outside an explicit transaction.
    pub fn is_autocommit(&self) -> bool {
        // SAFETY: FULLMUTEX serializes access to the live connection.
        unsafe { ffi::sqlite3_get_autocommit(self.0.as_ptr()) != 0 }
    }

    /// Returns the number of rows changed by the last completed write.
    ///
    /// Coordinate with other callers on this connection so another write
    /// cannot run between the statement and this call.
    pub fn changes(&self) -> u64 {
        // SAFETY: FULLMUTEX serializes access to the live connection.
        unsafe { ffi::sqlite3_changes64(self.0.as_ptr()) as u64 }
    }

    /// Returns the row ID of the last successful insert on this connection.
    ///
    /// Coordinate inserts on the connection to keep this value associated
    /// with the statement that produced it.
    pub fn last_insert_rowid(&self) -> i64 {
        // SAFETY: FULLMUTEX serializes access to the live connection.
        unsafe { ffi::sqlite3_last_insert_rowid(self.0.as_ptr()) }
    }

    /// Opens a private in-memory database.
    pub fn open_in_memory() -> Result<Self> {
        Self::open_name(
            c":memory:",
            ffi::SQLITE_OPEN_READWRITE | ffi::SQLITE_OPEN_CREATE,
        )
    }

    /// Opens a file for reading and writing, creating it if missing.
    ///
    /// SQLite interprets names beginning with `file:` as URIs.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_name(
            &cstring(path.as_ref().as_os_str().as_encoded_bytes())?,
            ffi::SQLITE_OPEN_READWRITE | ffi::SQLITE_OPEN_CREATE,
        )
    }

    /// Opens an existing database without write access.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_name(
            &cstring(path.as_ref().as_os_str().as_encoded_bytes())?,
            ffi::SQLITE_OPEN_READONLY,
        )
    }

    /// Opens an existing database for reading and writing.
    pub fn open_existing(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_name(
            &cstring(path.as_ref().as_os_str().as_encoded_bytes())?,
            ffi::SQLITE_OPEN_READWRITE,
        )
    }

    /// Sets the maximum number of databases SQL may attach to this connection.
    ///
    /// Zero refuses both `ATTACH` and `VACUUM INTO`.
    pub fn set_attached_limit(&self, limit: u32) -> Result<()> {
        let limit =
            c_int::try_from(limit).map_err(|_| misuse("attachment limit exceeds c_int::MAX"))?;
        // SAFETY: the handle is live and SQLite serializes this call.
        unsafe { ffi::sqlite3_limit(self.0.as_ptr(), ffi::SQLITE_LIMIT_ATTACHED, limit) };
        Ok(())
    }

    /// Disallows use of untrusted application functions from a database schema.
    pub fn disable_trusted_schema(&self) -> Result<()> {
        // SAFETY: SQLITE_DBCONFIG_TRUSTED_SCHEMA takes an int and an optional
        // int output pointer. SQLite serializes the call.
        check(unsafe {
            ffi::sqlite3_db_config(
                self.0.as_ptr(),
                ffi::SQLITE_DBCONFIG_TRUSTED_SCHEMA,
                0_i32,
                ptr::null_mut::<c_int>(),
            )
        })
    }

    /// Returns the filename of the main database, if it has one.
    ///
    /// In-memory and temporary databases have no filename.
    pub fn path(&self) -> Option<PathBuf> {
        // SAFETY: SQLite owns this filename until the main database closes.
        // The main database cannot be detached, and self keeps it open.
        let raw = unsafe { ffi::sqlite3_db_filename(self.0.as_ptr(), c"main".as_ptr()) };
        if raw.is_null() {
            return None;
        }
        let bytes = unsafe { CStr::from_ptr(raw) }.to_bytes();
        if bytes.is_empty() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            Some(std::ffi::OsStr::from_bytes(bytes).into())
        }
        #[cfg(not(unix))]
        {
            std::str::from_utf8(bytes).ok().map(PathBuf::from)
        }
    }

    fn open_name(path: &CStr, flags: c_int) -> Result<Self> {
        // Serialize initialization and failed opens as well. This matters when
        // another library configured SQLite single-threaded before first use.
        static OPEN: Mutex<()> = Mutex::new(());
        let _open = OPEN.lock().unwrap_or_else(|poison| poison.into_inner());
        // SAFETY: this reads a compile-time constant without initializing SQLite.
        if unsafe { ffi::sqlite3_threadsafe() } == 0 {
            return Err(misuse("SQLite must be compiled with thread safety enabled"));
        }
        Self::open_inner(path, flags, None)
    }

    fn open_vfs(path: &CStr, name: &CStr) -> Result<Self> {
        // Keep an initialized, serialized connection alive while xOpen can
        // call back into Rust. That callback may itself open SQLite.
        let _runtime = Self::open_in_memory()?;
        Self::open_inner(path, ffi::SQLITE_OPEN_READONLY, Some(name))
    }

    fn open_inner(path: &CStr, flags: c_int, vfs: Option<&CStr>) -> Result<Self> {
        let mut raw = ptr::null_mut();
        let flags = ffi::SQLITE_OPEN_FULLMUTEX | ffi::SQLITE_OPEN_URI | flags;
        // SAFETY: path and any explicit VFS name are terminated and the output is writable.
        let vfs = vfs.map_or(ptr::null(), CStr::as_ptr);
        let code = unsafe { ffi::sqlite3_open_v2(path.as_ptr(), &mut raw, flags, vfs) };
        let raw = NonNull::new(raw).ok_or_else(|| Error::new(ResultCode::NOMEM))?;
        let connection = Self(raw, OnceLock::new());
        check(code)?;
        // SAFETY: the handle is live and this is the only caller. A null mutex
        // also detects runtime SQLITE_CONFIG_SINGLETHREAD, unlike threadsafe().
        if unsafe { ffi::sqlite3_db_mutex(raw.as_ptr()) }.is_null() {
            return Err(misuse("SQLite serialized connection mutex is unavailable"));
        }
        // SAFETY: the connection is live and exclusively owned here.
        check(unsafe { ffi::sqlite3_extended_result_codes(raw.as_ptr(), 1) })?;
        connection.busy_timeout(busy::LIMIT)?;
        // FTS3's legacy SQL interface treats bound blobs as C module pointers,
        // even with SQLITE_DBCONFIG_ENABLE_FTS3_TOKENIZER disabled. Safe callers
        // may bind arbitrary bytes, so remove both pointer-bearing overloads.
        // Ordinary FTS3/4 tables keep their built-in tokenizer registry.
        for arity in [1, 2] {
            // SAFETY: live, exclusively owned connection and terminated name.
            // Null callbacks delete exactly this function overload; there is
            // no Rust callback state or destructor to retain.
            check(unsafe {
                ffi::sqlite3_create_function_v2(
                    raw.as_ptr(),
                    c"fts3_tokenizer".as_ptr(),
                    arity,
                    ffi::SQLITE_UTF8,
                    ptr::null_mut(),
                    None,
                    None,
                    None,
                    None,
                )
            })?;
        }
        Ok(connection)
    }

    /// Compiles exactly one SQL statement, allowing trailing comments.
    pub fn prepare(&self, sql: &str) -> Result<Statement> {
        let (statement, rest) = self.prepare_prefix(sql)?;
        let statement = statement.ok_or_else(|| misuse("SQL contains no statement"))?;
        if !is_empty_sql(rest) {
            return Err(misuse("SQL contains more than one statement"));
        }
        Ok(statement)
    }

    pub(crate) fn prepare_prefix<'a>(&self, sql: &'a str) -> Result<(Option<Statement>, &'a str)> {
        if sql.as_bytes().contains(&0) {
            return Err(misuse("SQL contains a NUL byte"));
        }
        let len = c_int::try_from(sql.len()).map_err(|_| misuse("SQL exceeds c_int::MAX"))?;
        let mut raw = ptr::null_mut();
        let mut tail = ptr::null();
        // SAFETY: SQL covers len live bytes; outputs are valid. No result
        // borrows the SQL; SQLite copies it for v2 prepared statements.
        check(unsafe {
            ffi::sqlite3_prepare_v2(
                self.0.as_ptr(),
                sql.as_ptr().cast(),
                len,
                &mut raw,
                &mut tail,
            )
        })?;
        let consumed = if tail.is_null() {
            sql.len()
        } else {
            tail as usize - sql.as_ptr() as usize
        };
        let statement = NonNull::new(raw).map(|raw| Statement { raw });
        Ok((statement, &sql[consumed..]))
    }

    /// Opens a blob for incremental read access in the `main` database.
    pub fn blob_open(&self, table: &str, column: &str, rowid: i64) -> Result<Blob<'_>> {
        let table = cstring(table)?;
        let column = cstring(column)?;
        let mut raw = ptr::null_mut();
        // SAFETY: names are terminated, the output is writable, and FULLMUTEX
        // serializes this C call on the live connection.
        check(unsafe {
            ffi::sqlite3_blob_open(
                self.0.as_ptr(),
                c"main".as_ptr(),
                table.as_ptr(),
                column.as_ptr(),
                rowid,
                0,
                &mut raw,
            )
        })?;
        Ok(Blob {
            raw: NonNull::new(raw).expect("successful blob open"),
            _connection: PhantomData,
        })
    }
}

/// The current SQLite storage class of a column.
///
/// SQLite does not specify the class after a converting accessor has run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ColumnType {
    /// SQL NULL.
    Null,
    /// A signed integer.
    Integer,
    /// A floating-point number.
    Real,
    /// Text in SQLite's current encoding.
    Text,
    /// Arbitrary bytes.
    Blob,
}

/// An owned prepared statement that can outlive its connection value.
///
/// SQLite retains the underlying database until finalization. Statements are
/// `Send` and `Sync`; execution and column access require mutable access.
/// After the connection value is dropped, execution that requires SQLite to
/// recompile the statement fails with [`ResultCode::MISUSE`]. Keep the
/// [`Connection`] alive when recompilation must remain available.
pub struct Statement {
    raw: NonNull<ffi::sqlite3_stmt>,
}

// SAFETY: the statement has a unique owner, mutable calls require &mut self,
// and SQLite serializes its C calls. SQLite retains the database until finalize.
unsafe impl Send for Statement {}
// SAFETY: shared native access only reads counts, which cannot change without
// exclusive execution access. Converting column access requires &mut self.
unsafe impl Sync for Statement {}

impl Statement {
    /// Returns the number of parameters, including gaps in numbered parameters.
    pub fn parameter_count(&self) -> usize {
        // SAFETY: this live statement's parameter layout cannot change while
        // it is shared; preparing and execution both require exclusive access.
        unsafe { ffi::sqlite3_bind_parameter_count(self.raw.as_ptr()) as usize }
    }

    /// Returns the name of a one-based parameter index when it has one.
    pub fn parameter_name(&self, index: usize) -> Option<&str> {
        let index = c_int::try_from(index).ok()?;
        // SAFETY: the parameter name belongs to this live statement.
        // Any operation that could recompile it requires mutable access.
        let raw = unsafe { ffi::sqlite3_bind_parameter_name(self.raw.as_ptr(), index) };
        (!raw.is_null())
            .then(|| unsafe { CStr::from_ptr(raw) }.to_str().ok())
            .flatten()
    }

    /// Returns the number of columns this statement can return.
    pub fn column_count(&self) -> usize {
        // SAFETY: the count belongs to this live statement.
        unsafe { ffi::sqlite3_column_count(self.raw.as_ptr()) as usize }
    }

    /// Copies the result column name at a zero-based index, if it exists.
    pub fn column_name(&mut self, index: usize) -> Result<Option<String>> {
        if index >= self.column_count() {
            return Ok(None);
        }
        // SAFETY: the result column exists, and the name belongs to the live
        // statement until it is recompiled or this accessor is called again.
        let raw = unsafe { ffi::sqlite3_column_name(self.raw.as_ptr(), index as c_int) };
        if raw.is_null() {
            return Err(Error::new(ResultCode::NOMEM));
        }
        Ok(Some(
            unsafe { CStr::from_ptr(raw) }
                .to_string_lossy()
                .into_owned(),
        ))
    }

    /// Resets execution and clears bindings, ignoring the previous execution error.
    fn reset_and_clear_bindings(&mut self) -> Result<()> {
        let _ = self.reset();
        // SAFETY: reset released result registers before their bound bytes are
        // freed. Clearing without reset could leave dangling result pointers.
        check(unsafe { ffi::sqlite3_clear_bindings(self.raw.as_ptr()) })
    }

    /// Binds NULL to a one-based parameter index.
    fn bind_null(&mut self, index: usize) -> Result<()> {
        let index = parameter_index(index)?;
        // SAFETY: the statement is live; SQLite checks the parameter index.
        check(unsafe { ffi::sqlite3_bind_null(self.raw.as_ptr(), index) })
    }

    /// Binds an integer to a one-based parameter index.
    fn bind_int64(&mut self, index: usize, value: i64) -> Result<()> {
        let index = parameter_index(index)?;
        // SAFETY: the statement is live; SQLite checks the parameter index.
        check(unsafe { ffi::sqlite3_bind_int64(self.raw.as_ptr(), index, value) })
    }

    /// Binds a floating-point number to a one-based parameter index.
    fn bind_double(&mut self, index: usize, value: f64) -> Result<()> {
        let index = parameter_index(index)?;
        // SAFETY: the statement is live; SQLite checks the parameter index.
        check(unsafe { ffi::sqlite3_bind_double(self.raw.as_ptr(), index, value) })
    }

    /// Copies UTF-8 text into a one-based parameter index.
    fn bind_text(&mut self, index: usize, value: &str) -> Result<()> {
        let index = parameter_index(index)?;
        // SAFETY: TRANSIENT copies all live input bytes before returning.
        check(unsafe {
            ffi::sqlite3_bind_text64(
                self.raw.as_ptr(),
                index,
                value.as_ptr().cast(),
                value.len() as u64,
                ffi::SQLITE_TRANSIENT(),
                ffi::SQLITE_UTF8 as u8,
            )
        })
    }

    /// Copies bytes into a one-based parameter index, preserving empty blobs.
    fn bind_blob(&mut self, index: usize, value: &[u8]) -> Result<()> {
        let index = parameter_index(index)?;
        // SAFETY: TRANSIENT copies all live input bytes before returning. An
        // empty slice still has a non-null pointer, preserving empty vs NULL.
        check(unsafe {
            ffi::sqlite3_bind_blob64(
                self.raw.as_ptr(),
                index,
                value.as_ptr().cast(),
                value.len() as u64,
                ffi::SQLITE_TRANSIENT(),
            )
        })
    }

    /// Advances without copying columns, returning true for a row or false for completion.
    fn step_raw(&mut self) -> Result<bool> {
        // SAFETY: the statement is live and exclusively borrowed.
        match unsafe { ffi::sqlite3_step(self.raw.as_ptr()) } {
            ffi::SQLITE_ROW => Ok(true),
            ffi::SQLITE_DONE => Ok(false),
            code => Err(error(code)),
        }
    }

    /// Returns the number of columns in the active row, or zero without a row.
    fn data_count(&self) -> usize {
        // SAFETY: execution cannot change the live statement while shared.
        unsafe { ffi::sqlite3_data_count(self.raw.as_ptr()) as usize }
    }

    fn column_index(&self, index: usize) -> Result<c_int> {
        if index >= self.data_count() {
            return Err(misuse("no active row or column index out of range"));
        }
        // data_count is a nonnegative c_int, so an in-range index fits.
        Ok(index as c_int)
    }

    /// Returns a column's storage class before conversion by another accessor.
    ///
    /// Fails without an active row or for an out-of-range index. SQLite leaves
    /// the class unspecified after conversion; this method does not cache it.
    fn column_type(&mut self, index: usize) -> Result<ColumnType> {
        let index = self.column_index(index)?;
        // SAFETY: column_index proves an active row and in-range index.
        match unsafe { ffi::sqlite3_column_type(self.raw.as_ptr(), index) } {
            ffi::SQLITE_NULL => Ok(ColumnType::Null),
            ffi::SQLITE_INTEGER => Ok(ColumnType::Integer),
            ffi::SQLITE_FLOAT => Ok(ColumnType::Real),
            ffi::SQLITE_TEXT => Ok(ColumnType::Text),
            ffi::SQLITE_BLOB => Ok(ColumnType::Blob),
            _ => Err(misuse("unknown SQLite storage class")),
        }
    }

    /// Reads an integer using SQLite's conversions, including zero for NULL.
    ///
    /// Fails without an active row or for an out-of-range index.
    fn column_int64(&mut self, index: usize) -> Result<i64> {
        let index = self.column_index(index)?;
        // SAFETY: active row, bounded index, and no borrowed column buffers.
        Ok(unsafe { ffi::sqlite3_column_int64(self.raw.as_ptr(), index) })
    }

    /// Reads a floating-point number using SQLite's conversions.
    ///
    /// NULL converts to zero. Fails without an active row or for an out-of-range index.
    fn column_double(&mut self, index: usize) -> Result<f64> {
        let index = self.column_index(index)?;
        // SAFETY: active row, bounded index, and no borrowed column buffers.
        Ok(unsafe { ffi::sqlite3_column_double(self.raw.as_ptr(), index) })
    }

    /// Borrows a column as UTF-8 bytes using SQLite's conversions.
    ///
    /// NULL returns None; an empty value returns Some of an empty slice.
    /// Bytes may be invalid UTF-8. The mutable borrow prevents conversions,
    /// stepping, resetting or finalizing while the slice is in use.
    fn column_text(&mut self, index: usize) -> Result<Option<&[u8]>> {
        if self.column_type(index)? == ColumnType::Null {
            return Ok(None);
        }
        let index = self.column_index(index)?;
        // SAFETY: active row and bounded index. Obtain the UTF-8 pointer first
        // so bytes() measures that representation. No competing accessor can
        // invalidate the returned buffer during its exclusive Rust borrow.
        unsafe {
            let data = ffi::sqlite3_column_text(self.raw.as_ptr(), index);
            if data.is_null() {
                return Err(Error::new(ResultCode::NOMEM));
            }
            let len = ffi::sqlite3_column_bytes(self.raw.as_ptr(), index) as usize;
            Ok(Some(std::slice::from_raw_parts(data, len)))
        }
    }

    /// Borrows a blob column as bytes, rejecting other non-NULL storage classes.
    ///
    /// NULL returns None; an empty value returns Some of an empty slice.
    /// The mutable borrow prevents other accessors, stepping, resetting or
    /// finalizing while bytes are used.
    fn column_blob(&mut self, index: usize) -> Result<Option<&[u8]>> {
        match self.column_type(index)? {
            ColumnType::Null => return Ok(None),
            ColumnType::Blob => {}
            _ => return Err(Error::new(ResultCode::MISMATCH)),
        }
        let index = self.column_index(index)?;
        // SAFETY: active row, bounded index, and exclusive access for the full
        // returned lifetime. A BLOB's logical length is read before expansion
        // of a lazy zeroblob, so allocation failure cannot look like empty data.
        unsafe {
            let len = ffi::sqlite3_column_bytes(self.raw.as_ptr(), index) as usize;
            if len == 0 {
                return Ok(Some(&[]));
            }
            let data = ffi::sqlite3_column_blob(self.raw.as_ptr(), index).cast::<u8>();
            if data.is_null() {
                return Err(Error::new(ResultCode::NOMEM));
            }
            Ok(Some(std::slice::from_raw_parts(data, len)))
        }
    }

    /// Resets execution, retaining bindings, and reports the last execution error.
    pub fn reset(&mut self) -> Result<()> {
        // SAFETY: live uniquely borrowed statement; FULLMUTEX serializes reset.
        check(unsafe { ffi::sqlite3_reset(self.raw.as_ptr()) })
    }

    /// Finalizes the statement, reporting its last execution error.
    pub fn finalize(self) -> Result<()> {
        let this = std::mem::ManuallyDrop::new(self);
        // SAFETY: this is the only finalize. It may free the retained database;
        // the returned error uses only a static description, never that handle.
        check(unsafe { ffi::sqlite3_finalize(this.raw.as_ptr()) })
    }
}

fn parameter_index(index: usize) -> Result<c_int> {
    c_int::try_from(index).map_err(|_| misuse("parameter index exceeds c_int::MAX"))
}

impl Drop for Statement {
    fn drop(&mut self) {
        // SAFETY: the pointer has one owner, and no borrow can outlive Drop.
        // SQLite also releases a closed connection when its last statement dies.
        unsafe { ffi::sqlite3_finalize(self.raw.as_ptr()) };
    }
}

/// A read-only incremental blob borrowed from an open connection.
///
/// Blob handles can lose their internal statement when aborted, so they borrow
/// the connection rather than relying on deferred statement destruction.
pub struct Blob<'connection> {
    raw: NonNull<ffi::sqlite3_blob>,
    _connection: PhantomData<&'connection Connection>,
}

// SAFETY: the connection is serialized and remains borrowed until blob close.
unsafe impl Send for Blob<'_> {}
// SAFETY: reading can invalidate the native cursor, so it requires &mut self.
// sqlite3_blob_bytes reads the internal statement pointer without locking;
// exclusive reads prevent abort cleanup from racing with that shared getter.
// No reopen API is exposed.
unsafe impl Sync for Blob<'_> {}

impl Blob<'_> {
    /// Returns the blob length in bytes.
    pub fn len(&self) -> usize {
        // SAFETY: the blob is live; no mutable read or close can race with this
        // accessor. SQLite fixes its byte length until invalidation or reopen.
        unsafe { ffi::sqlite3_blob_bytes(self.raw.as_ptr()) as usize }
    }

    /// Reports whether the blob is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Reads exactly `buffer.len()` bytes at `offset` without loading the rest.
    pub fn read_at_exact(&mut self, buffer: &mut [u8], offset: usize) -> Result<()> {
        let len = c_int::try_from(buffer.len()).map_err(|_| misuse("read exceeds c_int::MAX"))?;
        let offset = c_int::try_from(offset).map_err(|_| misuse("offset exceeds c_int::MAX"))?;
        // SAFETY: blob and borrowed connection are live; destination has len
        // writable bytes. SQLite checks offset and length against blob bounds.
        check(unsafe {
            ffi::sqlite3_blob_read(self.raw.as_ptr(), buffer.as_mut_ptr().cast(), len, offset)
        })
    }
}

impl Drop for Blob<'_> {
    fn drop(&mut self) {
        // SAFETY: this is the only close, before the connection borrow ends.
        unsafe { ffi::sqlite3_blob_close(self.raw.as_ptr()) };
    }
}

#[cfg(test)]
#[path = "tests/columns.rs"]
mod column_tests;

#[cfg(test)]
mod threading_tests {
    #[test]
    fn rejects_runtime_singlethread_mode_in_an_isolated_process() {
        const CHILD: &str = "COVALENCE_SQLITE_SINGLETHREAD_TEST";
        if std::env::var_os(CHILD).is_some() {
            // SAFETY: this isolated test process has made no other SQLite call.
            // Configuration happens before opening, never concurrently.
            assert_eq!(
                unsafe { super::ffi::sqlite3_config(super::ffi::SQLITE_CONFIG_SINGLETHREAD) },
                super::ffi::SQLITE_OK
            );
            assert!(super::Connection::open_in_memory().is_err());
            return;
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "threading_tests::rejects_runtime_singlethread_mode_in_an_isolated_process",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
    }
}
