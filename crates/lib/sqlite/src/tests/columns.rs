use crate::{ColumnType, Connection, Result, ResultCode, Statement, StepResult, ValueRef};

#[test]
fn private_columns_remain_valid_after_connection_drop() -> Result<()> {
    let mut statement = Connection::open_in_memory()?
        .prepare("SELECT 17, 2.5, 'snow', x'00ff', NULL, '', x'', CAST(x'ff' AS TEXT)")?;
    assert_eq!(statement.data_count(), 0);
    assert!(statement.step_raw()?);
    for (index, kind) in [
        ColumnType::Integer,
        ColumnType::Real,
        ColumnType::Text,
        ColumnType::Blob,
        ColumnType::Null,
        ColumnType::Text,
        ColumnType::Blob,
        ColumnType::Text,
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(statement.column_type(index)?, kind);
    }
    assert_eq!(statement.column_int64(0)?, 17);
    assert_eq!(statement.column_double(1)?, 2.5);
    assert_eq!(statement.column_text(2)?, Some(b"snow".as_slice()));
    assert_eq!(statement.column_blob(3)?, Some([0, 255].as_slice()));
    assert_eq!(statement.column_blob(4)?, None);
    assert_eq!(statement.column_text(4)?, None);
    assert_eq!(statement.column_text(5)?, Some([].as_slice()));
    assert_eq!(statement.column_blob(6)?, Some([].as_slice()));
    assert_eq!(statement.column_text(7)?, Some([255].as_slice()));
    assert!(!statement.step_raw()?);
    assert_eq!(statement.data_count(), 0);
    Ok(())
}

fn assert_invalid_column(statement: &mut Statement, index: usize) {
    for result in [
        statement.column_type(index).map(|_| ()),
        statement.column_int64(index).map(|_| ()),
        statement.column_double(index).map(|_| ()),
        statement.column_blob(index).map(|_| ()),
        statement.column_text(index).map(|_| ()),
    ] {
        assert_eq!(result.unwrap_err().code(), ResultCode::MISUSE);
    }
}

#[test]
fn private_columns_reject_inactive_rows_and_invalid_indices() -> Result<()> {
    let mut statement = Connection::open_in_memory()?.prepare("SELECT 1")?;
    assert_invalid_column(&mut statement, 0);
    assert!(statement.step_raw()?);
    assert_invalid_column(&mut statement, 1);
    assert_invalid_column(&mut statement, usize::MAX);
    assert_eq!(statement.column_int64(0)?, 1);
    assert!(!statement.step_raw()?);
    assert_invalid_column(&mut statement, 0);
    statement.reset()?;
    assert_invalid_column(&mut statement, 0);
    Ok(())
}

#[test]
fn releasing_a_result_handle_leaves_the_cursor_on_its_row() -> Result<()> {
    let mut statement = Connection::open_in_memory()?.prepare("SELECT 1 UNION ALL SELECT 2")?;
    {
        let mut row = statement.step()?.expect("first row");
        assert_eq!(row.column_count(), 1);
        assert_eq!(row.column::<i64>(0)?, 1);
        assert_eq!(row.column::<i64>(1).unwrap_err().code(), ResultCode::MISUSE);
    }
    assert_eq!(statement.data_count(), 1);
    assert_eq!(statement.column_int64(0)?, 1);
    assert_eq!(statement.step()?.unwrap().column::<i64>(0)?, 2);
    assert!(statement.step()?.is_none());
    statement.reset()?;
    assert_eq!(statement.step()?.unwrap().column::<i64>(0)?, 1);
    Ok(())
}

#[test]
fn native_coercion_does_not_weaken_typed_column_checks() -> Result<()> {
    let mut statement = Connection::open_in_memory()?.prepare("SELECT '42', 2.75, 19, NULL")?;
    assert!(statement.step_raw()?);
    assert_eq!(
        StepResult {
            statement: &mut statement
        }
        .column::<i64>(0)
        .unwrap_err()
        .code(),
        ResultCode::MISMATCH
    );
    assert_eq!(statement.column_int64(0)?, 42);
    assert_eq!(statement.column_double(0)?, 42.0);
    assert_eq!(statement.column_int64(1)?, 2);
    assert_eq!(statement.column_text(2)?, Some(b"19".as_slice()));
    assert_eq!(statement.column_int64(3)?, 0);
    assert_eq!(statement.column_double(3)?, 0.0);
    assert_eq!(statement.column_blob(3)?, None);
    Ok(())
}

#[test]
fn native_columns_decode_utf16_and_expand_zeroblobs() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch("PRAGMA encoding='UTF-16le'; CREATE TABLE payload(text TEXT)")?;
    let text = "Aé雪🦀\0z";
    db.execute("INSERT INTO payload VALUES(?1)", (text,))?;
    let mut statement = db.prepare("SELECT text, zeroblob(4096), zeroblob(0) FROM payload")?;
    drop(db);
    let mut row = statement.step()?.expect("inserted row");
    assert_eq!(row.column::<String>(0)?, text);
    assert_eq!(row.column::<Vec<u8>>(1)?, vec![0; 4096]);
    assert_eq!(row.column::<Vec<u8>>(2)?, Vec::<u8>::new());
    Ok(())
}

#[test]
fn lazy_zeroblob_allocation_failure_is_reported_in_an_isolated_process() -> Result<()> {
    const CHILD: &str = "COVALENCE_SQLITE_ZEROBLOB_OOM_TEST";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "column_tests::lazy_zeroblob_allocation_failure_is_reported_in_an_isolated_process",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return Ok(());
    }

    // SAFETY: this isolated test process has made no SQLite call. Memory
    // accounting must be enabled for SQLite's global heap limit to work.
    assert_eq!(
        unsafe { crate::ffi::sqlite3_config(crate::ffi::SQLITE_CONFIG_MEMSTATUS, 1_i32) },
        crate::ffi::SQLITE_OK
    );

    struct HeapLimits {
        hard: i64,
        soft: i64,
    }

    impl Drop for HeapLimits {
        fn drop(&mut self) {
            // SAFETY: only this isolated test uses SQLite. Disable the hard
            // limit before restoring the soft limit so it cannot be clamped.
            unsafe {
                crate::ffi::sqlite3_hard_heap_limit64(0);
                crate::ffi::sqlite3_soft_heap_limit64(self.soft);
                crate::ffi::sqlite3_hard_heap_limit64(self.hard);
            }
        }
    }

    fn reject_expansion<T: crate::FromColumn>(db: &Connection) -> Result<()> {
        const BLOB_SIZE: i64 = 1_048_576;
        // A volatile argument prevents SQLite hoisting the constant function
        // and deep-copying its result, which would eagerly expand the blob.
        let mut statement = db.prepare("SELECT zeroblob(1048576 + (random() & 0))")?;
        let mut row = statement.step()?.expect("lazy blob row");
        // SAFETY: SQLite is initialized; these functions only inspect its
        // global memory accounting and limits in this isolated process.
        let (used, limits) = unsafe {
            (
                crate::ffi::sqlite3_memory_used(),
                HeapLimits {
                    hard: crate::ffi::sqlite3_hard_heap_limit64(-1),
                    soft: crate::ffi::sqlite3_soft_heap_limit64(-1),
                },
            )
        };
        let limit = used + 65_536;
        // Even freeing every other allocation cannot fit the expanded blob.
        assert!(used > 0 && limit < BLOB_SIZE, "used={used}, limit={limit}");
        // SAFETY: this process has no competing SQLite calls. The guard
        // restores both global limits before the statement is finalized.
        unsafe { crate::ffi::sqlite3_hard_heap_limit64(limit) };
        let result = row.column::<T>(0);
        drop(limits);
        let failure = result.err().expect("blob expansion must fail");
        assert_eq!(failure.code(), ResultCode::NOMEM);
        Ok(())
    }

    let db = Connection::open_in_memory()?;
    reject_expansion::<Vec<u8>>(&db)?;
    reject_expansion::<covalence_lib_data::Bytes>(&db)?;
    Ok(())
}

#[test]
fn native_rebinding_rejects_an_active_row_and_bulk_binding_resets_it() -> Result<()> {
    let mut statement = Connection::open_in_memory()?.prepare("SELECT ?1")?;
    let bytes = vec![42; 8192];
    statement.bind((bytes.as_slice(),))?;
    assert!(statement.step_raw()?);
    for result in [
        statement.bind_null(1),
        statement.bind_int64(1, 9),
        statement.bind_double(1, 9.0),
        statement.bind_text(1, "replacement"),
        statement.bind_blob(1, b"replacement"),
    ] {
        assert_eq!(result.unwrap_err().code(), ResultCode::MISUSE);
    }
    assert_eq!(statement.column_blob(0)?, Some(bytes.as_slice()));
    statement.reset_and_clear_bindings()?;
    assert_eq!(statement.data_count(), 0);
    assert!(statement.step_raw()?);
    assert_eq!(statement.column_type(0)?, ColumnType::Null);
    statement.bind((b"replacement",))?;
    assert_eq!(
        statement.step()?.unwrap().column::<Vec<u8>>(0)?,
        b"replacement"
    );
    Ok(())
}

#[test]
fn selected_column_queries_reset_after_success_and_errors() -> Result<()> {
    let mut statement = Connection::open_in_memory()?.prepare("SELECT ?1")?;
    assert_eq!(
        statement.query_row_with((17_i64,), |row| row.column::<i64>(0))?,
        Some(17)
    );
    assert_eq!(statement.data_count(), 0);
    assert_eq!(
        statement
            .query_row_with(("17",), |row| row.column::<i64>(0))
            .unwrap_err()
            .code(),
        ResultCode::MISMATCH
    );
    assert_eq!(statement.data_count(), 0);
    assert!(
        statement
            .query_row_with::<i64>(&[], |row| row.column(0))
            .is_err()
    );
    assert_eq!(statement.data_count(), 0);
    assert_eq!(
        statement.query_row_with(&[ValueRef::Integer(23)], |row| row.column::<i64>(0))?,
        Some(23)
    );
    Ok(())
}
