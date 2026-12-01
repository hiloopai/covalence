//! Scalar SQL functions backed by Rust callbacks.

use std::ffi::{c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::slice;

use crate::{Connection, Error, Result, ResultCode, Value, check, cstring, ffi, misuse};

/// The arguments supplied to one call of a scalar SQL function.
pub struct FunctionArgs<'a>(&'a [*mut ffi::sqlite3_value]);

impl FunctionArgs<'_> {
    fn argument(&self, index: usize) -> Result<*mut ffi::sqlite3_value> {
        self.0
            .get(index)
            .copied()
            .ok_or_else(|| misuse("function argument index is out of bounds"))
    }

    /// Reads an integer argument without converting other storage classes.
    pub fn integer(&self, index: usize) -> Result<i64> {
        let raw = self.argument(index)?;
        // SAFETY: SQLite keeps each argument alive throughout the callback.
        unsafe {
            if ffi::sqlite3_value_type(raw) != ffi::SQLITE_INTEGER {
                return Err(Error::new(ResultCode::MISMATCH));
            }
            Ok(ffi::sqlite3_value_int64(raw))
        }
    }

    /// Borrows a blob or the UTF-8 representation of text, or returns `None` for NULL.
    ///
    /// Text from a malformed database can contain invalid UTF-8.
    pub fn bytes(&mut self, index: usize) -> Result<Option<&[u8]>> {
        let raw = self.argument(index)?;
        // SAFETY: the callback owns the argument array's call lifetime.
        // Mutably borrowing the arguments prevents any conversion while the
        // returned bytes are borrowed.
        unsafe {
            let bytes = match ffi::sqlite3_value_type(raw) {
                ffi::SQLITE_NULL => return Ok(None),
                ffi::SQLITE_BLOB => ffi::sqlite3_value_blob(raw).cast::<u8>(),
                ffi::SQLITE_TEXT => {
                    let text = ffi::sqlite3_value_text(raw);
                    if text.is_null() {
                        return Err(Error::new(ResultCode::NOMEM));
                    }
                    text
                }
                _ => return Err(Error::new(ResultCode::MISMATCH)),
            };
            let len = ffi::sqlite3_value_bytes(raw) as usize;
            if len == 0 {
                return Ok(Some(&[]));
            }
            if bytes.is_null() {
                return Err(Error::new(ResultCode::NOMEM));
            }
            Ok(Some(slice::from_raw_parts(bytes, len)))
        }
    }
}

/// Where SQLite may call an application-defined SQL function.
#[derive(Clone, Copy, Debug)]
pub enum FunctionSafety {
    /// Uses SQLite's default rules for application functions.
    Default,
    /// Permits the function only in top-level SQL.
    DirectOnly,
    /// Permits the function in schemas from untrusted sources.
    ///
    /// Select this only for functions without side effects that expose no
    /// information beyond their arguments.
    Innocuous,
}

impl Connection {
    /// Registers a deterministic scalar SQL function with a fixed arity.
    ///
    /// SQLite may reuse the output when arguments repeat and may call this
    /// function from a schema. Return the same result for the same arguments.
    /// A panic becomes an SQLite error.
    pub fn register_deterministic_function<F>(
        &self,
        name: &str,
        arity: u8,
        function: F,
    ) -> Result<()>
    where
        F: Fn(&mut FunctionArgs<'_>) -> Result<Value> + Send + Sync + 'static,
    {
        self.register_function(name, arity, FunctionSafety::Default, function)
    }

    /// Registers a deterministic function with an explicit schema-use policy.
    pub fn register_function<F>(
        &self,
        name: &str,
        arity: u8,
        safety: FunctionSafety,
        function: F,
    ) -> Result<()>
    where
        F: Fn(&mut FunctionArgs<'_>) -> Result<Value> + Send + Sync + 'static,
    {
        let policy = match safety {
            FunctionSafety::Default => 0,
            FunctionSafety::DirectOnly => ffi::SQLITE_DIRECTONLY,
            FunctionSafety::Innocuous => ffi::SQLITE_INNOCUOUS,
        };
        let name = cstring(name)?;
        let data = Box::into_raw(Box::new(function)).cast();
        // SAFETY: the connection and name live through registration and SQLite
        // owns data after this call, including on error. The matching callback
        // and destructor recover the same type stored in data.
        check(unsafe {
            ffi::sqlite3_create_function_v2(
                self.0.as_ptr(),
                name.as_ptr(),
                c_int::from(arity),
                ffi::SQLITE_UTF8 | ffi::SQLITE_DETERMINISTIC | policy,
                data,
                Some(call::<F>),
                None,
                None,
                Some(destroy::<F>),
            )
        })
    }
}

unsafe extern "C" fn call<F>(
    ctx: *mut ffi::sqlite3_context,
    count: c_int,
    args: *mut *mut ffi::sqlite3_value,
) where
    F: Fn(&mut FunctionArgs<'_>) -> Result<Value>,
{
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: SQLite supplied this live context and the same user data
        // pointer that was handed to sqlite3_create_function_v2.
        let function = unsafe { &*ffi::sqlite3_user_data(ctx).cast::<F>() };
        let arguments = if count == 0 {
            &[]
        } else {
            // SAFETY: SQLite supplies count initialized pointers for this call.
            unsafe { slice::from_raw_parts(args, count as usize) }
        };
        function(&mut FunctionArgs(arguments))
    }));
    // SAFETY: ctx is live, and SQLITE_TRANSIENT copies borrowed output bytes.
    unsafe {
        match result {
            Ok(Ok(Value::Null)) => ffi::sqlite3_result_null(ctx),
            Ok(Ok(Value::Integer(value))) => ffi::sqlite3_result_int64(ctx, value),
            Ok(Ok(Value::Real(value))) => ffi::sqlite3_result_double(ctx, value),
            Ok(Ok(Value::Blob(bytes))) => ffi::sqlite3_result_blob64(
                ctx,
                bytes.as_ptr().cast(),
                bytes.len() as u64,
                ffi::SQLITE_TRANSIENT(),
            ),
            Ok(Ok(Value::Text(bytes))) => ffi::sqlite3_result_text64(
                ctx,
                bytes.as_ptr().cast(),
                bytes.len() as u64,
                ffi::SQLITE_TRANSIENT(),
                ffi::SQLITE_UTF8 as u8,
            ),
            Ok(Err(error)) => ffi::sqlite3_result_error_code(ctx, error.code().get()),
            Err(panic) => {
                // A user panic payload may itself panic when dropped.
                std::mem::forget(panic);
                ffi::sqlite3_result_error(ctx, c"Rust SQL function panicked".as_ptr(), -1);
            }
        }
    }
}

unsafe extern "C" fn destroy<F>(data: *mut c_void) {
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: SQLite transfers back the sole boxed callback exactly once.
        drop(unsafe { Box::from_raw(data.cast::<F>()) });
    }));
    if let Err(panic) = result {
        std::mem::forget(panic);
    }
}
