use std::cell::Cell;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use covalence_lib_data::Bytes;
use covalence_lib_error::BoxError;
use covalence_lib_sqlite::{Connection, Result, ResultCode};

#[test]
fn lending_cursor_stops_at_completion_and_retains_bindings() -> Result<()> {
    let mut statement =
        Connection::open_in_memory()?.prepare("SELECT ?1 UNION ALL SELECT ?1 + 1")?;
    let mut rows = statement.rows((7_i64,))?;
    assert_eq!(rows.next()?.unwrap().column::<i64>(0)?, 7);
    assert_eq!(rows.next()?.unwrap().column::<i64>(0)?, 8);
    assert!(rows.next()?.is_none());
    assert!(rows.next()?.is_none());
    rows.finish()?;
    // Completion resets the statement, but a new execution retains bindings.
    assert_eq!(statement.step()?.unwrap().column::<i64>(0)?, 7);
    Ok(())
}

#[test]
fn mapped_columns_outlive_the_cursor_statement_and_connection() -> Result<()> {
    let connection = Connection::open_in_memory()?;
    let mut statement = connection.prepare(
        "SELECT 1, 'one', x'0001', zeroblob(4096) UNION ALL SELECT 2, 'two', x'FF', zeroblob(4096)",
    )?;
    let copied = statement
        .rows(())?
        .map(|row| {
            Ok((
                row.column::<i64>(0)?,
                row.column::<String>(1)?,
                row.column::<Bytes>(2)?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    statement.finalize()?;
    drop(connection);
    assert_eq!(
        copied,
        [
            (1, String::from("one"), Bytes::from_static(b"\0\x01")),
            (2, String::from("two"), Bytes::from_static(b"\xff")),
        ]
    );
    Ok(())
}

#[test]
fn mapped_null_is_a_value_and_does_not_end_iteration() -> Result<()> {
    let mut statement = Connection::open_in_memory()?.prepare("SELECT NULL UNION ALL SELECT 7")?;
    let mut values = statement.rows(())?.map(|row| row.column::<Option<i64>>(0));
    assert_eq!(values.next().transpose()?, Some(None));
    assert_eq!(values.next().transpose()?, Some(Some(7)));
    assert!(values.next().is_none());
    assert!(values.next().is_none());
    values.finish()?;
    Ok(())
}

#[test]
fn stepping_errors_are_reported_once_and_allow_statement_reuse() -> Result<()> {
    let mut statement = Connection::open_in_memory()?
        .prepare("SELECT 1 UNION ALL SELECT abs(-9223372036854775808)")?;
    let mut rows = statement.rows(())?;
    assert_eq!(rows.next()?.unwrap().column::<i64>(0)?, 1);
    let error = rows.next().err().expect("integer overflow");
    assert_eq!(error.code(), ResultCode::new(1));
    assert!(rows.next()?.is_none());
    assert!(rows.next()?.is_none());
    rows.finish()?;

    let mut values = statement.rows(())?.map(|row| row.column::<i64>(0));
    assert_eq!(values.next().transpose()?, Some(1));
    assert_eq!(values.next().unwrap().unwrap_err(), error);
    assert!(values.next().is_none());
    values.finish()?;
    assert_eq!(
        statement.query_row_with((), |row| row.column::<i64>(0))?,
        Some(1)
    );
    Ok(())
}

#[test]
fn conversion_errors_stop_mapping_and_preserve_the_original_error() -> Result<()> {
    let mut statement = Connection::open_in_memory()?.prepare("SELECT 'bad' UNION ALL SELECT 2")?;
    let reads = Cell::new(0);
    let mut values = statement.rows(())?.map(|row| {
        reads.set(reads.get() + 1);
        row.column::<i64>(0)
    });
    assert_eq!(
        values.next().unwrap().unwrap_err().code(),
        ResultCode::MISMATCH
    );
    assert!(values.next().is_none());
    values.finish()?;
    assert_eq!(reads.get(), 1);
    assert_eq!(
        statement.query_row_with((), |row| row.column::<String>(0))?,
        Some(String::from("bad"))
    );
    Ok(())
}

#[test]
fn stopping_early_releases_active_cursors() -> Result<()> {
    let connection = Connection::open_in_memory()?;
    for cleanup in 0..3 {
        connection.execute_batch("CREATE TABLE payload(n); INSERT INTO payload VALUES(1), (2)")?;
        let mut select = connection.prepare("SELECT n FROM payload")?;
        let mut drop_table = connection.prepare("DROP TABLE payload")?;
        let mut rows = select.rows(())?;
        assert_eq!(rows.next()?.unwrap().column::<i64>(0)?, 1);
        match cleanup {
            0 => drop(rows),
            1 => rows.finish()?,
            _ => {
                let mut values = rows.map(|row| row.column::<i64>(0));
                assert_eq!(values.next().transpose()?, Some(2));
                drop(values);
            }
        }
        // An active cursor would make this already-prepared DROP return LOCKED.
        drop_table.execute(())?;
    }
    Ok(())
}

struct DatabaseFile(PathBuf);

impl DatabaseFile {
    fn new() -> std::result::Result<Self, BoxError> {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path = std::env::temp_dir().join(format!(
            "covalence-sqlite-rows-{}-{nonce}.sqlite",
            std::process::id()
        ));
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        Ok(Self(path))
    }
}

impl Drop for DatabaseFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(self.0.with_extension("sqlite-journal"));
    }
}

#[test]
fn finish_reports_reset_errors_after_successful_returning_rows() -> std::result::Result<(), BoxError>
{
    let file = DatabaseFile::new()?;
    let writer = Connection::open(&file.0)?;
    writer.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA busy_timeout=0; CREATE TABLE payload(n); INSERT INTO payload VALUES(0)")?;
    let reader = Connection::open(&file.0)?;
    reader.execute_batch("PRAGMA busy_timeout=0; BEGIN; SELECT n FROM payload")?;
    let mut insert = writer.prepare("INSERT INTO payload VALUES(?1) RETURNING n")?;

    let mut rows = insert.rows((1_i64,))?;
    assert_eq!(rows.next()?.unwrap().column::<i64>(0)?, 1);
    assert_eq!(rows.finish().unwrap_err().code(), ResultCode::BUSY);

    let mut values = insert.rows((2_i64,))?.map(|row| row.column::<i64>(0));
    assert_eq!(values.next().transpose()?, Some(2));
    assert_eq!(values.finish().unwrap_err().code(), ResultCode::BUSY);

    reader.execute_batch("ROLLBACK")?;
    assert_eq!(
        insert.query_row_with((3_i64,), |row| row.column::<i64>(0))?,
        Some(3)
    );
    Ok(())
}
