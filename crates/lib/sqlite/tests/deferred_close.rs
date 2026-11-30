use std::sync::{Arc, mpsc};

use covalence_lib_sqlite::{Connection, Result, ResultCode, Value};

#[test]
fn sibling_statements_execute_without_reprepare_after_connection_drop() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch("CREATE TABLE payload(n INTEGER PRIMARY KEY, text TEXT)")?;
    let mut insert = db.prepare("INSERT INTO payload VALUES(?1, ?2)")?;
    let mut select = db.prepare("SELECT n, text FROM payload ORDER BY n")?;
    let mut last = db.prepare("SELECT ?1")?;
    drop(db);

    insert.execute((1_i64, "first"))?;
    select.bind(&[])?;
    let first = select.step()?.unwrap().column::<String>(1)?;
    assert!(select.step()?.is_none());
    select.reset()?;
    insert.execute((2_i64, "second"))?;
    insert.finalize()?;

    assert_eq!(select.step()?.unwrap().column::<i64>(0)?, 1);
    let second = select.step()?.unwrap().column::<String>(1)?;
    select.finalize()?;
    assert_eq!(first, "first");
    assert_eq!(second, "second");

    last.bind(("still open",))?;
    assert_eq!(last.step()?.unwrap().column::<String>(0)?, "still open");
    last.reset()?;
    assert_eq!(last.step()?.unwrap().column::<String>(0)?, "still open");
    last.finalize()?;
    Ok(())
}

#[test]
fn expired_statement_after_connection_drop_reports_native_misuse() -> Result<()> {
    let db = Connection::open_in_memory()?;
    let mut live = db.prepare("SELECT 1")?;
    let mut closed = db.prepare("SELECT 1")?;
    // This pragma expires both statements, even when its value is unchanged.
    db.execute_batch("PRAGMA foreign_keys=OFF")?;
    assert_eq!(live.step()?.unwrap().column::<i64>(0)?, 1);
    live.finalize()?;
    drop(db);

    // close_v2 retains the allocation, but reprepare rejects a closed handle.
    let failure = closed
        .step()
        .err()
        .expect("reprepare needs an open connection");
    assert_eq!(failure.code(), ResultCode::MISUSE);
    Ok(())
}

#[test]
fn last_statement_finalization_preserves_its_execution_error() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(
        "CREATE TABLE unique_value(n INTEGER UNIQUE); INSERT INTO unique_value VALUES(1)",
    )?;
    let mut insert = db.prepare("INSERT INTO unique_value VALUES(?1)")?;
    let mut sibling = db.prepare("SELECT COUNT(*) FROM unique_value")?;
    drop(db);

    let execution = insert.execute((1_i64,)).unwrap_err();
    assert_eq!(execution.code(), ResultCode::new(2067));
    assert_eq!(
        sibling
            .query_row_with(&[], |row| row.column::<i64>(0))?
            .unwrap(),
        1
    );
    sibling.finalize()?;

    // Finalizing the last statement can free the database before it reports
    // the saved execution error. Rendering that error must remain valid.
    let finalization = insert.finalize().unwrap_err();
    assert_eq!(finalization.code(), execution.code());
    assert_eq!(finalization.message(), None);
    assert_eq!(finalization.to_string(), execution.to_string());
    Ok(())
}

#[test]
fn shared_statement_can_transfer_ownership_after_connection_drop() -> Result<()> {
    let db = Connection::open_in_memory()?;
    let statement = Arc::new(db.prepare("SELECT ?1")?);
    let worker_statement = Arc::clone(&statement);
    drop(db);
    let (released, wait_for_release) = mpsc::channel();
    let worker = std::thread::spawn(move || -> Result<_> {
        wait_for_release.recv().unwrap();
        // Sending Arc<Statement> requires both Send and Sync. Mutation only
        // starts after all shared aliases have relinquished ownership.
        let mut statement = Arc::try_unwrap(worker_statement)
            .unwrap_or_else(|_| panic!("the other statement owner was not released"));
        let text = statement
            .query_row_with(("worker",), |row| row.column::<String>(0))?
            .unwrap();
        statement.finalize()?;
        Ok(text)
    });
    drop(statement);
    released.send(()).unwrap();
    assert_eq!(worker.join().unwrap()?, "worker");
    Ok(())
}

#[test]
fn copied_utf16_text_and_zeroblobs_keep_their_storage_classes() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch("PRAGMA encoding='UTF-16le'; CREATE TABLE payload(text TEXT)")?;
    assert_eq!(
        db.query_row_with("PRAGMA encoding", &[], |row| row.column::<String>(0))?
            .unwrap(),
        "UTF-16le"
    );
    let text = "Aé雪🦀\0z";
    db.execute("INSERT INTO payload VALUES(?1)", (text,))?;
    let mut statement =
        db.prepare("SELECT text, zeroblob(4096), zeroblob(0), '', NULL FROM payload")?;
    drop(db);
    let (text_value, copied_text, blob, empty_blob, empty_text, null) = statement
        .query_row_with(&[], |row| {
            assert_eq!(
                row.column::<String>(1).unwrap_err().code(),
                ResultCode::MISMATCH
            );
            assert_eq!(
                row.column::<Vec<u8>>(0).unwrap_err().code(),
                ResultCode::MISMATCH
            );
            Ok((
                row.column::<Value>(0)?,
                row.column::<String>(0)?,
                row.column::<Value>(1)?,
                row.column::<Value>(2)?,
                row.column::<Value>(3)?,
                row.column::<Value>(4)?,
            ))
        })?
        .unwrap();
    statement.finalize()?;

    assert_eq!(text_value, Value::Text(text.as_bytes().to_vec()));
    assert_eq!(copied_text, text);
    assert_eq!(blob, Value::Blob(vec![0; 4096]));
    assert_eq!(empty_blob, Value::Blob(Vec::new()));
    assert_eq!(empty_text, Value::Text(Vec::new()));
    assert_eq!(null, Value::Null);
    Ok(())
}

#[test]
fn borrowed_blob_can_move_to_a_scoped_thread_and_survive_aborted_reads() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch("CREATE TABLE payload(data BLOB, revision INTEGER); INSERT INTO payload VALUES(zeroblob(8), 0)")?;
    let mut blob = db.blob_open("payload", "data", 1)?;
    std::thread::scope(|scope| {
        let db = &db;
        scope
            .spawn(move || -> Result<()> {
                let mut bytes = [1; 8];
                blob.read_at_exact(&mut bytes, 0)?;
                assert_eq!(bytes, [0; 8]);
                db.execute("UPDATE payload SET revision=1 WHERE rowid=1", &[])?;
                let error = blob.read_at_exact(&mut bytes, 0).unwrap_err();
                assert_eq!(error.code().primary(), ResultCode::new(4));
                assert_eq!(blob.len(), 0);
                assert_eq!(
                    blob.read_at_exact(&mut bytes, 0).unwrap_err().code(),
                    error.code()
                );
                drop(blob);
                assert_eq!(
                    db.query_row_with("SELECT revision FROM payload", &[], |row| {
                        row.column::<i64>(0)
                    })?
                    .unwrap(),
                    1
                );
                Ok(())
            })
            .join()
            .unwrap()
    })
}
