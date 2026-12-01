use std::{io::Write, sync::Arc};

use covalence_cas_sqlite::{FossilCas, SimpleSqliteCas};
use covalence_cas_trait::{AsyncGet, AsyncGetExt, AsyncPut, Cas, Error, Get, GetExt, Put};
use covalence_lib_cid::{Blake3, Cid, Format, Multicodec};
use covalence_lib_sqlite::{Connection, ValueRef as SqlValue};
use flate2::{Compression, write::ZlibEncoder};
use pollster::block_on;

fn compressed(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = ZlibEncoder::new(
        (bytes.len() as u32).to_be_bytes().to_vec(),
        Compression::default(),
    );
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

#[test]
fn multihash_aliases_share_one_compressed_payload_and_persist() -> Result<(), Error> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cas.db");
    let store = FossilCas::open(&path)?;
    let bytes = vec![b'x'; 10000];
    let cid: Cid = store.put(bytes.clone().into())?;
    for hash in [
        Multicodec::BLAKE3,
        Multicodec::SHA1,
        Multicodec::SHA2_256,
        Multicodec::SHA3_256,
    ] {
        let alias = store.put_as(bytes.clone().into(), hash)?;
        assert_eq!(alias.digest(), hash.digest(&bytes).unwrap());
        assert_eq!(store.get(&alias)?.unwrap(), bytes);
        let relabelled: Cid = Cid::new(
            Format {
                codec: Multicodec::DAG_CBOR,
                hash,
            },
            alias.digest(),
        )?;
        assert_eq!(store.get_fact(&relabelled)?.unwrap().claim(), &relabelled);
    }
    assert!(store.has(&cid)?);
    assert_eq!(store.index_hash(Multicodec::BLAKE3)?, 0);
    let db = Connection::open(&path).unwrap();
    let (count, stored) = db
        .query_row_with(
            "SELECT count(*), sum(length(content)) FROM blob",
            (),
            |row| Ok((row.column::<i64>(0)?, row.column::<i64>(1)?)),
        )
        .unwrap()
        .unwrap();
    assert_eq!(count, 1);
    assert!(stored < 1000);
    drop(store);
    let store = FossilCas::open(&path)?;
    assert_eq!(store.get(&cid)?.unwrap(), bytes);
    assert_eq!(store.index_hash(Multicodec::SHA1)?, 0);
    Ok(())
}

#[test]
fn raw_sha1_and_git_sha1_keep_their_preimages() -> Result<(), Error> {
    let store = FossilCas::open_in_memory()?;
    let raw = store.put_as("hello\n".into(), Multicodec::SHA1)?;
    let git = store.put_as("blob 6\0hello\n".into(), Multicodec::SHA1)?;
    assert_ne!(raw.digest(), git.digest());
    let git_cid: Cid = Cid::new(Format::GIT_SHA1, git.digest())?;
    assert_eq!(store.get(&git_cid)?.unwrap(), "blob 6\0hello\n");
    assert_eq!(store.get(&raw)?.unwrap(), "hello\n");
    Ok(())
}

#[test]
fn sync_async_ranges_empty_and_unsupported_keys() -> Result<(), Error> {
    let store: Arc<dyn Cas> = FossilCas::open_in_memory()?.into_dyn();
    let cid = block_on(store.aput("hello".into()))?;
    assert_eq!(store.size(&cid)?, Some(5));
    assert_eq!(block_on(store.asize(&cid))?, Some(5));
    assert_eq!(block_on(store.aget(&cid))?.unwrap(), "hello");
    assert_eq!(store.get_range(&cid, 1, 3)?.unwrap(), "ell");
    assert_eq!(block_on(store.aget_range(&cid, 4, u64::MAX))?.unwrap(), "o");
    assert!(store.get_range(&cid, u64::MAX, 20)?.unwrap().is_empty());
    assert_eq!(block_on(store.aget_fact(&cid))?.unwrap().claim(), &cid);
    let empty: Cid = store.put("".into())?;
    assert_eq!(store.size(&empty)?, Some(0));
    assert!(store.get(&empty)?.unwrap().is_empty());
    let wrong_length = Cid::new(Format::BLAKE3, &[0; 20])?;
    let unsupported = Cid::new(
        Format {
            codec: Multicodec::RAW,
            hash: Multicodec(0x99),
        },
        &[0; 32],
    )?;
    for key in [wrong_length, unsupported, Blake3::of(b"missing").into()] {
        assert_eq!(store.get(&key)?, None);
        assert_eq!(store.size(&key)?, None);
        assert!(!store.has(&key)?);
    }
    Ok(())
}

#[test]
fn corrupt_content_is_checked_even_when_alias_is_present() -> Result<(), Error> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cas.db");
    let store = FossilCas::open(&path)?;
    let cid: Cid = store.put("hello".into())?;
    let db = Connection::open(&path).unwrap();
    db.execute(
        "UPDATE blob SET content = ?1",
        &[SqlValue::Blob(&compressed(b"jello"))],
    )
    .unwrap();
    assert_eq!(store.get_unchecked(&cid)?.unwrap(), "jello");
    assert!(matches!(store.get(&cid), Err(Error::Check { .. })));
    assert!(matches!(
        block_on(store.aget(&cid)),
        Err(Error::Check { .. })
    ));
    assert_eq!(store.size(&cid)?, Some(5));
    assert!(store.has(&cid)?);
    Ok(())
}

#[test]
fn delta_limits_cycles_bad_checksums_and_missing_bases() -> Result<(), Error> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cas.db");
    let store = FossilCas::open(&path)?;
    let cid: Cid = store.put("abc".into())?;
    let db = Connection::open(&path).unwrap();
    db.execute(
        "INSERT INTO blob (rid,size,content) VALUES (2,3,?1)",
        &[SqlValue::Blob(&compressed(b"abc"))],
    )
    .unwrap();
    db.execute(
        "UPDATE blob SET content = ?1 WHERE rid = 1",
        &[SqlValue::Blob(&compressed(b"3\n3@0,1XObC0;"))],
    )
    .unwrap();
    db.execute("INSERT INTO delta VALUES (1,2)", &[]).unwrap();
    assert_eq!(store.get(&cid)?.unwrap(), "abc");
    let limited = FossilCas::open(&path)?.with_limits(64, 0);
    assert!(limited.get(&cid).is_err());
    let unlimited = FossilCas::open(&path)?.with_limits(usize::MAX, usize::MAX);
    assert_eq!(unlimited.get(&cid)?.unwrap(), "abc");
    db.execute(
        "UPDATE blob SET content = ?1 WHERE rid = 1",
        &[SqlValue::Blob(&compressed(b"3\n3@0,0;"))],
    )
    .unwrap();
    assert!(store.get_unchecked(&cid).is_err());
    db.execute("INSERT INTO delta VALUES (2,1)", &[]).unwrap();
    assert!(store.get_unchecked(&cid).is_err());
    db.execute("DELETE FROM delta WHERE rid = 2", &[]).unwrap();
    db.execute("DELETE FROM blob WHERE rid = 2", &[]).unwrap();
    assert_eq!(store.get(&cid)?, None);
    Ok(())
}

#[test]
fn sizes_are_metadata_and_decoding_is_bounded() -> Result<(), Error> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cas.db");
    let store = FossilCas::open(&path)?.with_limits(4, 4);
    let cid: Cid = store.put("abcd".into())?;
    assert!(store.put_as("abcde".into(), Multicodec::BLAKE3).is_err());
    let db = Connection::open(&path).unwrap();
    let mut payload = compressed(b"abcd");
    payload[..4].copy_from_slice(&u32::MAX.to_be_bytes());
    db.execute("UPDATE blob SET content = ?1", &[SqlValue::Blob(&payload)])
        .unwrap();
    assert_eq!(store.size(&cid)?, Some(4));
    assert!(store.has(&cid)?);
    assert!(store.get_unchecked(&cid).is_err());
    Ok(())
}

#[test]
fn index_failure_rolls_back_and_hash_aliases_persist() -> Result<(), Error> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cas.db");
    let store = FossilCas::open(&path)?;
    let first: Cid = store.put("first".into())?;
    let _: Cid = store.put("second".into())?;
    let db = Connection::open(&path).unwrap();
    db.execute("UPDATE blob SET content = X'00000000' WHERE rid = 2", &[])
        .unwrap();
    assert!(store.index_hash(Multicodec::SHA2_256).is_err());
    let count: i64 = db
        .query_row_with(
            "SELECT count(*) FROM covalence_hash WHERE hashfn = ?1",
            (Multicodec::SHA2_256.0 as i64,),
            |row| row.column::<i64>(0),
        )
        .unwrap()
        .unwrap();
    assert_eq!(count, 0);
    db.execute(
        "UPDATE blob SET content = ?1 WHERE rid = 2",
        &[SqlValue::Blob(&compressed(b"second"))],
    )
    .unwrap();
    assert_eq!(store.index_hash(Multicodec::SHA2_256)?, 2);
    assert_eq!(store.index_hash(Multicodec::SHA2_256)?, 0);
    let sha: Cid = Cid::new(
        Format::SHA2_256,
        &Multicodec::SHA2_256.digest(b"first").unwrap(),
    )?;
    assert_eq!(store.get(&sha)?.unwrap(), "first");
    assert_eq!(store.get(&first)?.unwrap(), "first");
    Ok(())
}

#[test]
fn foreign_database_is_rejected_without_schema_or_journal_changes() -> Result<(), Error> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("simple.db");
    let simple = SimpleSqliteCas::open(&path)?;
    let cid: Cid = simple.put("original".into())?;
    drop(simple);
    let before = std::fs::read(&path).unwrap();
    assert!(FossilCas::open(&path).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(
        SimpleSqliteCas::open(&path)?.get(&cid)?.unwrap(),
        "original"
    );
    let bad = dir.path().join("future.db");
    drop(FossilCas::open(&bad)?);
    Connection::open(&bad)
        .unwrap()
        .execute_batch("PRAGMA user_version = 99")
        .unwrap();
    assert!(FossilCas::open(&bad).is_err());
    assert!(!dir.path().join("missing.db").exists());
    assert!(FossilCas::open_repository(dir.path().join("missing.db")).is_err());
    assert!(!dir.path().join("missing.db").exists());
    Ok(())
}

#[test]
fn concurrent_handles_deduplicate_in_one_write_transaction() -> Result<(), Error> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cas.db");
    let stores: Vec<_> = (0..4).map(|_| FossilCas::open(&path).unwrap()).collect();
    std::thread::scope(|scope| {
        for store in stores {
            scope.spawn(move || {
                for _ in 0..10 {
                    store
                        .put_as("same bytes".into(), Multicodec::SHA3_256)
                        .unwrap();
                }
            });
        }
    });
    let db = Connection::open(&path).unwrap();
    let count: i64 = db
        .query_row_with("SELECT count(*) FROM blob", (), |row| row.column::<i64>(0))
        .unwrap()
        .unwrap();
    assert_eq!(count, 1);
    let count: i64 = db
        .query_row_with(
            "SELECT count(*) FROM covalence_hash WHERE hashfn IN (?1,?2)",
            (Multicodec::BLAKE3.0 as i64, Multicodec::SHA3_256.0 as i64),
            |row| row.column::<i64>(0),
        )
        .unwrap()
        .unwrap();
    assert_eq!(count, 2);
    Ok(())
}
