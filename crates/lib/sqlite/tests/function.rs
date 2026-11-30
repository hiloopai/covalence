use covalence_lib_sqlite::{Connection, Result, ResultCode, Value};

#[test]
fn function_distinguishes_null_and_empty_bytes() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.register_deterministic_function("repeat_byte", 2, |args| {
        let count = args.integer(0)? as usize;
        Ok(match args.bytes(1)? {
            Some(bytes) => Value::Blob(bytes.repeat(count)),
            None => Value::Null,
        })
    })?;
    let result = db.query_row_with(
        "SELECT repeat_byte(2, NULL), repeat_byte(2, X''), repeat_byte(2, 'x')",
        (),
        |row| Ok((row.column(0)?, row.column(1)?, row.column(2)?)),
    )?;
    assert_eq!(
        result,
        Some((None::<Vec<u8>>, Vec::<u8>::new(), b"xx".to_vec()))
    );
    let error = db
        .query_row_with("SELECT repeat_byte('2', X'01')", (), |row| {
            row.column::<Value>(0)
        })
        .unwrap_err();
    assert_eq!(error.code().primary(), ResultCode::MISMATCH);
    Ok(())
}

#[test]
fn panic_returns_an_error_and_the_connection_stays_usable() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.register_deterministic_function("rust_panic", 0, |_| panic!("test panic"))?;
    assert!(db.execute_batch("SELECT rust_panic()").is_err());
    assert_eq!(
        db.query_row_with("SELECT 1", (), |row| row.column::<i64>(0))?,
        Some(1)
    );
    Ok(())
}
