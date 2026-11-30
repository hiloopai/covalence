use covalence_lib_sqlite::{Connection, Result, Value, ValueRef};

#[test]
fn owned_statement_moves_to_another_thread_after_connection_drop() -> Result<()> {
    let mut statement = Connection::open_in_memory()?.prepare("SELECT ?1, ?2, ?3, ?4")?;
    let text = String::from("copied text");
    let blob = vec![1, 2, 3];
    statement.bind((&text, &blob, None::<i64>, b""))?;
    drop((text, blob));
    let (text, blob, null, empty) = std::thread::spawn(move || {
        let values = {
            let mut row = statement.step()?.unwrap();
            (
                row.column::<String>(0)?,
                row.column::<Vec<u8>>(1)?,
                row.column::<Value>(2)?,
                row.column::<Vec<u8>>(3)?,
            )
        };
        statement.finalize()?;
        Ok::<_, covalence_lib_sqlite::Error>(values)
    })
    .join()
    .unwrap()?;
    assert_eq!(text, "copied text");
    assert_eq!(blob, [1, 2, 3]);
    assert_eq!(null, Value::Null);
    assert_eq!(empty, Vec::<u8>::new());
    Ok(())
}

#[test]
fn copied_columns_survive_reset_and_preserve_invalid_text() -> Result<()> {
    let db = Connection::open_in_memory()?;
    let mut statement = db.prepare("SELECT CAST(x'FF' AS TEXT), ?1")?;
    statement.bind(&[ValueRef::Blob(b"first")])?;
    let first = {
        let mut row = statement.step()?.unwrap();
        assert!(row.column::<String>(0).is_err());
        assert!(row.column::<i64>(1).is_err());
        assert!(row.column::<Value>(9).is_err());
        (row.column::<Value>(0)?, row.column::<Vec<u8>>(1)?)
    };
    statement.bind(&[ValueRef::Blob(b"second")])?;
    let second = statement.step()?.unwrap().column::<Vec<u8>>(1)?;
    assert_eq!(first.0, Value::Text(vec![255]));
    assert_eq!(first.1, b"first");
    assert_eq!(second, b"second");
    Ok(())
}

#[test]
fn concurrent_statements_copy_results_and_preserve_error_codes() -> Result<()> {
    let db = Connection::open_in_memory()?;
    std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for n in 0..12 {
            let db = &db;
            workers.push(scope.spawn(move || -> Result<()> {
                let mut query = db.prepare("SELECT ?1, ?2")?;
                for _ in 0..200 {
                    let (number, bytes) = query
                        .query_row_with(
                            &[ValueRef::Integer(n), ValueRef::Blob(&vec![n as u8; 1024])],
                            |row| Ok((row.column::<i64>(0)?, row.column::<Vec<u8>>(1)?)),
                        )?
                        .unwrap();
                    assert_eq!(number, n);
                    assert_eq!(bytes, vec![n as u8; 1024]);
                    let error = db
                        .prepare(&format!("SELECT missing_{n}"))
                        .err()
                        .expect("invalid query");
                    assert_eq!(error.code().get(), 1);
                    assert_eq!(error.message(), None);
                }
                Ok(())
            }));
        }
        for worker in workers {
            worker.join().unwrap()?;
        }
        Ok::<_, covalence_lib_sqlite::Error>(())
    })
}

#[test]
fn concurrent_execute_preserves_inserted_rows() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch("CREATE TABLE changed(n INTEGER)")?;
    std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for n in 0..8 {
            let db = &db;
            workers.push(scope.spawn(move || -> Result<()> {
                for _ in 0..200 {
                    db.execute(
                        "INSERT INTO changed SELECT ?1 WHERE ?2",
                        &[ValueRef::Integer(n), ValueRef::Integer(n % 2)],
                    )?;
                }
                Ok(())
            }));
        }
        for worker in workers {
            worker.join().unwrap()?;
        }
        Ok::<_, covalence_lib_sqlite::Error>(())
    })?;
    let mut counts = db.prepare("SELECT n, COUNT(*) FROM changed GROUP BY n ORDER BY n")?;
    for n in [1, 3, 5, 7] {
        let mut row = counts.step()?.unwrap();
        assert_eq!(row.column::<i64>(0)?, n);
        assert_eq!(row.column::<i64>(1)?, 200);
    }
    assert!(counts.step()?.is_none());
    Ok(())
}

#[test]
fn statements_in_tls_finalize_at_thread_exit() -> Result<()> {
    thread_local! {
        static STATEMENT: std::cell::RefCell<Option<covalence_lib_sqlite::Statement>> =
            const { std::cell::RefCell::new(None) };
    }
    let db = Connection::open_in_memory()?;
    db.execute_batch("CREATE TABLE payload(n); INSERT INTO payload VALUES(1)")?;
    let mut drop_table = db.prepare("DROP TABLE payload")?;
    std::thread::scope(|scope| {
        scope
            .spawn(|| -> Result<()> {
                let mut statement = db.prepare("SELECT n FROM payload")?;
                assert!(statement.step()?.is_some());
                STATEMENT.with(|slot| *slot.borrow_mut() = Some(statement));
                Ok(())
            })
            .join()
            .unwrap()
    })?;
    // A leaked active cursor would make this already-prepared DROP fail with
    // SQLITE_LOCKED before any deferred-cleanup scope could drain it.
    drop_table.execute(&[])?;
    Ok(())
}

#[test]
fn statement_validation_and_binding_errors_do_not_run_trailing_sql() -> Result<()> {
    let db = Connection::open_in_memory()?;
    assert!(db.prepare("SELECT 1; CREATE TABLE surprise(n)").is_err());
    assert!(db.prepare("SELECT char(0)\0; SELECT 2").is_err());
    assert!(db.prepare("-- comment").is_err());
    assert!(db.prepare("SELECT * FROM surprise").is_err());
    db.execute_batch("PRAGMA foreign_keys=OFF")?;
    assert!(db.prepare("SELECT 1; PRAGMA foreign_keys=ON").is_err());
    assert_eq!(
        db.query_row_with("PRAGMA foreign_keys", &[], |row| row.column::<i64>(0))?
            .unwrap(),
        0
    );
    assert!(
        db.prepare("SELECT 1; /* comment */ ; -- final comment")
            .is_ok()
    );
    assert!(
        db.prepare("SELECT 1; /* comment */ PRAGMA foreign_keys=ON")
            .is_err()
    );
    let mut statement = db.prepare("SELECT ?1; -- trailing comment")?;
    assert!(statement.bind(&[]).is_err());
    assert!(statement.bind(&[ValueRef::Null, ValueRef::Null]).is_err());
    assert!(statement.execute(&[ValueRef::Null]).is_err());
    assert_eq!(
        statement.query_row_with((3_i64,), |row| row.column::<i64>(0))?,
        Some(3)
    );
    Ok(())
}

#[test]
fn incremental_blob_borrows_connection_and_checks_bounds() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch("CREATE TABLE payload(data BLOB); INSERT INTO payload VALUES(x'01020304');")?;
    let mut blob = db.blob_open("payload", "data", 1)?;
    assert_eq!(blob.len(), 4);
    let mut bytes = [0; 2];
    blob.read_at_exact(&mut bytes, 1)?;
    assert_eq!(bytes, [2, 3]);
    assert!(blob.read_at_exact(&mut bytes, 3).is_err());
    assert!(blob.read_at_exact(&mut bytes, usize::MAX).is_err());
    Ok(())
}

#[test]
fn explicit_rollback_and_constraint_errors_allow_statement_reuse() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch("CREATE TABLE unique_value(n INTEGER UNIQUE); BEGIN IMMEDIATE;")?;
    let mut insert = db.prepare("INSERT INTO unique_value VALUES(?1)")?;
    insert.execute((1_i64,))?;
    assert!(insert.execute((1_i64,)).is_err());
    assert!(insert.reset().is_err());
    insert.execute((2_i64,))?;
    db.execute_batch("ROLLBACK")?;
    assert_eq!(
        db.query_row_with("SELECT COUNT(*) FROM unique_value", &[], |row| {
            row.column::<i64>(0)
        })?
        .unwrap(),
        0
    );
    Ok(())
}
