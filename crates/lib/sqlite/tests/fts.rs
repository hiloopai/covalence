use covalence_lib_sqlite::{Connection, Result};

fn assert_no_pointer_bridge(db: &Connection) {
    assert!(db.prepare("SELECT fts3_tokenizer(?1)").is_err());
    assert!(db.prepare("SELECT fts3_tokenizer(?1, ?2)").is_err());
}

#[test]
fn fts_tables_work_without_the_legacy_pointer_interface() -> Result<()> {
    let db = Connection::open_in_memory()?;
    assert_no_pointer_bridge(&db);
    for module in ["fts3", "fts4"] {
        db.execute_batch(&format!(
            "CREATE VIRTUAL TABLE search_{module} USING {module}(body, tokenize=porter);
             INSERT INTO search_{module} VALUES ('hello worlds');"
        ))?;
        assert_eq!(
            db.query_row_with(
                &format!("SELECT count(*) FROM search_{module} WHERE search_{module} MATCH ?1"),
                ("world",),
                |row| row.column::<i64>(0),
            )?,
            Some(1)
        );
        // Creating a virtual table must not reinstall the removed functions.
        assert_no_pointer_bridge(&db);
    }
    Ok(())
}

#[test]
fn file_and_read_only_connections_remove_the_pointer_interface() -> Result<()> {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "covalence-fts-{}-{nonce}.sqlite",
        std::process::id()
    ));
    // Removing the fixture on panic matters on developer machines too.
    struct Fixture(std::path::PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _fixture = Fixture(path.clone());
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    {
        let db = Connection::open(&path)?;
        assert_no_pointer_bridge(&db);
        db.execute_batch(
            "CREATE VIRTUAL TABLE search USING fts4(body);
             INSERT INTO search VALUES ('hello world');",
        )?;
    }
    let db = Connection::open_read_only(&path)?;
    assert_no_pointer_bridge(&db);
    assert_eq!(
        db.query_row_with(
            "SELECT count(*) FROM search WHERE search MATCH ?1",
            ("hello",),
            |row| row.column::<i64>(0),
        )?,
        Some(1)
    );
    assert_no_pointer_bridge(&db);
    Ok(())
}
