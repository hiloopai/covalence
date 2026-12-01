use std::path::Path;

use covalence_cas_sqlite::{FossilCas, Sha256Policy, SimpleSqliteCas};
use covalence_cas_trait::{AsyncPut, Cas, Error, Get, GetExt, Op, Put, map};
use covalence_lib_cid::{Blake3, Cid, Fact, Multicodec, O256, Sha256};
use covalence_lib_dasl::Value;
use covalence_lib_sqlite::Connection;
use pollster::block_on;

fn unsupported<T>(result: Result<T, Error>) {
    assert!(matches!(result, Err(Error::Unsupported { op: Op::Put })));
}

fn reads_and_rejects_puts(store: &dyn Cas, key: &Cid) -> Result<(), Error> {
    assert_eq!(store.get(key)?.unwrap(), "hello");
    assert_eq!(block_on(store.aget(key))?.unwrap(), "hello");
    assert_eq!(store.get_fact(key)?.unwrap().claim(), key);
    assert_eq!(store.size(key)?, Some(5));
    assert_eq!(store.get_range(key, 1, 3)?.unwrap(), "ell");
    assert!(store.has(key)?);
    assert!(!store.has(&Blake3::of(b"missing").into())?);
    unsupported(store.put("new".into()));
    unsupported(store.put("hello".into()));
    unsupported(store.put_fact(Fact::<Blake3>::of("hello".into()).widen()));
    unsupported(block_on(store.aput("new".into())));
    unsupported(block_on(
        store.aput_fact(Fact::<Blake3>::of("hello".into()).widen()),
    ));
    let mut reader = &b"hello"[..];
    unsupported(store.put_from(Blake3::of(b"hello"), &mut reader, 5));
    Ok(())
}

fn rejects_typed_puts<T>(store: &T)
where
    T: Put<Blake3> + Put<Sha256>,
{
    unsupported(Put::<Blake3>::put(store, "hello".into()));
    unsupported(Put::<Blake3>::put_fact(store, Fact::of("hello".into())));
    unsupported(Put::<Sha256>::put(store, "hello".into()));
    unsupported(Put::<Sha256>::put_fact(store, Fact::of("hello".into())));
}

#[test]
fn simple_reads_preserve_policy_id_and_database_without_building_aliases() -> Result<(), Error> {
    let dir = tempfile::tempdir().unwrap();
    for policy in [
        Sha256Policy::Always,
        Sha256Policy::OnDemand,
        Sha256Policy::Never,
    ] {
        let path = dir.path().join(format!("{policy:?}.db"));
        let writable = SimpleSqliteCas::open_with(&path, policy)?;
        let key: Cid = writable.put("hello".into())?;
        let id = O256::from_array([42; 32]);
        writable.set_id(id)?;
        let stats = writable.stats()?;
        let info = writable.info()?;
        drop(writable);
        let before = std::fs::read(&path).unwrap();
        let store = SimpleSqliteCas::open_read_only(&path)?;
        assert_eq!(store.policy(), policy);
        assert_eq!(store.id()?, Some(id));
        assert_eq!(store.stats()?, stats);
        assert_eq!(store.info()?, info);
        assert!(store.verify()?.is_empty());
        reads_and_rejects_puts(&store, &key)?;
        rejects_typed_puts(&store);
        unsupported(block_on(AsyncPut::<Sha256>::aput(&store, "hello".into())));
        unsupported(store.index_sha256());
        unsupported(store.set_id(O256::from_array([11; 32])));
        let sha = Sha256::of(b"hello");
        let indexed = policy == Sha256Policy::Always;
        assert_eq!(store.get(&sha)?.is_some(), indexed);
        assert_eq!(store.has(&sha.into())?, indexed);
        assert_eq!(store.get(&sha)?.is_some(), indexed);
        drop(store);
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
    Ok(())
}

#[test]
fn simple_read_only_preserves_legacy_missing_policy_metadata() -> Result<(), Error> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    drop(SimpleSqliteCas::open_with(&path, Sha256Policy::Always)?);
    Connection::open(&path)
        .unwrap()
        .execute_batch("DELETE FROM meta WHERE key IN ('hashes', 'on-demand')")
        .unwrap();
    let before = std::fs::read(&path).unwrap();
    let store = SimpleSqliteCas::open_read_only(&path)?;
    assert_eq!(store.policy(), Sha256Policy::default());
    drop(store);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    Ok(())
}

#[test]
fn fossil_native_reads_and_rejects_all_persistent_writes() -> Result<(), Error> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("compressed.db");
    let writable = FossilCas::open(&path)?;
    let key: Cid = writable.put("hello".into())?;
    let sha = writable.put_as("hello".into(), Multicodec::SHA2_256)?;
    let stats = writable.stats()?;
    drop(writable);
    let before = std::fs::read(&path).unwrap();
    let store = FossilCas::open_read_only(&path)?;
    reads_and_rejects_puts(&store, &key)?;
    reads_and_rejects_puts(&store, &sha)?;
    rejects_typed_puts(&store);
    for hash in [
        Multicodec::BLAKE3,
        Multicodec::SHA1,
        Multicodec::SHA2_256,
        Multicodec::SHA3_256,
    ] {
        unsupported(store.put_as("hello".into(), hash));
        unsupported(store.index_hash(hash));
    }
    assert_eq!(store.stats()?, stats);
    assert_eq!(
        store.info()?,
        map([
            ("name", Value::String("fossil-sqlite".into())),
            ("read-only", Value::Bool(true)),
        ])
    );
    drop(store);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    Ok(())
}

fn rejected_unchanged(path: &Path) {
    let before = std::fs::read(path).unwrap();
    assert!(SimpleSqliteCas::open_read_only(path).is_err());
    assert!(FossilCas::open_read_only(path).is_err());
    assert_eq!(std::fs::read(path).unwrap(), before);
}

#[test]
fn missing_empty_foreign_and_incomplete_files_are_not_created_or_repaired() -> Result<(), Error> {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.db");
    assert!(SimpleSqliteCas::open_read_only(&missing).is_err());
    assert!(FossilCas::open_read_only(&missing).is_err());
    assert!(!missing.exists());

    let empty = dir.path().join("empty.db");
    std::fs::write(&empty, []).unwrap();
    rejected_unchanged(&empty);

    let foreign = dir.path().join("foreign.db");
    Connection::open(&foreign)
        .unwrap()
        .execute_batch("CREATE TABLE foreign_data(value); INSERT INTO foreign_data VALUES (42)")
        .unwrap();
    rejected_unchanged(&foreign);

    let simple = dir.path().join("simple.db");
    drop(SimpleSqliteCas::open(&simple)?);
    Connection::open(&simple)
        .unwrap()
        .execute_batch("DROP TABLE meta")
        .unwrap();
    rejected_unchanged(&simple);

    let compressed = dir.path().join("compressed.db");
    drop(FossilCas::open(&compressed)?);
    Connection::open(&compressed)
        .unwrap()
        .execute_batch("DROP TABLE delta")
        .unwrap();
    rejected_unchanged(&compressed);
    Ok(())
}

#[test]
fn read_only_handles_see_later_wal_commits_without_reopening() -> Result<(), Error> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("simple.db");
    let writer = SimpleSqliteCas::open(&path)?;
    let reader = SimpleSqliteCas::open_read_only(&path)?;
    let key: Cid = Blake3::of(b"later").into();
    assert_eq!(reader.get(&key)?, None);
    let _: Cid = writer.put("later".into())?;
    assert_eq!(reader.get(&key)?.unwrap(), "later");

    let path = dir.path().join("fossil.db");
    let writer = FossilCas::open(&path)?;
    let reader = FossilCas::open_read_only(&path)?;
    assert_eq!(reader.get(&key)?, None);
    let _: Cid = writer.put("later".into())?;
    assert_eq!(reader.get(&key)?.unwrap(), "later");
    Ok(())
}
