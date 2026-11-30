use super::*;
use covalence_cas_trait::{AsyncGetExt, GetExt};
use covalence_lib_cid::{Format, Sha256};
use std::io::{Cursor, Write};
use std::process::Command;
use std::sync::Barrier;
use std::thread;

fn raw(bytes: &[u8]) -> Cid {
    Blake3::of(bytes).into()
}

fn drisl(key: &Cid) -> Cid {
    Cid::new(Format::DRISL_BLAKE3, key.digest()).unwrap()
}

#[test]
fn cas_contract() -> Result<(), Error> {
    let cache = RedbCas::in_memory()?;
    let store: &dyn Cas = &cache;
    let bytes = Bytes::from_static(b"abcdef");
    let key = raw(&bytes);
    let alias = drisl(&key);
    let missing = raw(b"missing");
    let sha: Cid = Sha256::of(&bytes).into();
    let empty = raw(b"");
    let large = Bytes::from(vec![7; (1 << 20) + 3]);
    let large_key = raw(&large);

    assert_eq!(store.put_fact(Fact::new(alias, bytes.clone())?)?, key);
    assert_eq!(
        store.put_many(vec![
            Bytes::new(),
            large.clone(),
            bytes.clone(),
            large.clone()
        ])?,
        [empty, large_key, key, large_key]
    );
    assert_eq!(store.put_many(Vec::new())?, []);
    assert_eq!(store.get_unchecked(&key)?, Some(bytes.clone()));
    assert_eq!(store.get(&alias)?, Some(bytes.clone()));
    let fact = store.get_fact(&alias)?.unwrap();
    assert_eq!(fact.claim(), &alias);
    assert_eq!(fact.bytes(), &bytes);
    assert_eq!(store.get_fact_unchecked(&alias)?.unwrap().claim(), &alias);
    assert_eq!(store.get_fact(&empty)?.unwrap().bytes(), &Bytes::new());
    assert_eq!(store.get(&large_key)?, Some(large.clone()));
    assert_eq!(store.size_unchecked(&large_key)?, Some(large.len() as u64));
    assert_eq!(store.size(&empty)?, Some(0));
    assert_eq!(store.size(&alias)?, Some(6));
    assert_eq!(store.size(&missing)?, None);
    assert_eq!(store.get(&sha)?, None);
    assert!(!store.has(&sha)?);
    assert!(store.has(&empty)?);
    assert!(store.has(&alias)?);
    assert_eq!(
        store.missing(&[missing, key, sha, missing, alias])?,
        [missing, sha, missing]
    );

    for (start, len, expected) in [
        (1, 2, &b"bc"[..]),
        (4, 4, &b"ef"[..]),
        (6, 3, &b""[..]),
        (10, 3, &b""[..]),
        (2, 0, &b""[..]),
        (2, u64::MAX, &b"cdef"[..]),
        (u64::MAX, u64::MAX, &b""[..]),
    ] {
        assert_eq!(store.get_range(&alias, start, len)?.unwrap(), expected);
        assert_eq!(
            store.get_range_unchecked(&key, start, len)?.unwrap(),
            expected
        );
    }
    assert_eq!(store.get_range(&missing, 0, 0)?, None);

    let expected = Blake3::of(b"stream");
    let mut input = Cursor::new(b"stream-tail");
    assert_eq!(store.put_from(expected, &mut input, 6)?, expected.into());
    assert_eq!(input.position(), 6);
    assert!(matches!(
        store.put_from(expected, &mut &b"str"[..], 6),
        Err(Error::Io { source }) if source.kind() == io::ErrorKind::UnexpectedEof
    ));
    assert!(matches!(
        store.put_from(expected, &mut &b"wrong!"[..], 6),
        Err(Error::Check { .. })
    ));
    let mut output = Vec::new();
    assert_eq!(store.get_to(&alias, &mut output)?, Some(6));
    assert_eq!(store.get_to(&missing, &mut output)?, None);
    assert_eq!(output, bytes);

    assert_eq!(
        store.info()?,
        map([
            ("name", Value::String("redb".into())),
            ("backend", Value::String("memory".into())),
            ("path", Value::Null),
        ])
    );
    assert_eq!(cache.block_count()?, 4);
    assert_eq!(cache.total_bytes()?, large.len() as u64 + 12);
    assert_eq!(
        store.stats()?,
        map([
            ("blocks", Value::Integer(4)),
            ("bytes", Value::Integer(large.len() as i64 + 12))
        ])
    );
    assert!(cache.remove(&alias)?);
    assert!(!cache.remove(&key)?);
    assert!(!cache.remove(&sha)?);
    assert!(!store.has(&key)?);
    assert_eq!(cache.block_count()?, 3);
    assert_eq!(cache.total_bytes()?, large.len() as u64 + 6);
    cache.compact()?;
    assert!(cache.check_integrity()?);
    assert_eq!(store.get(&large_key)?, Some(large));
    Ok(())
}

#[test]
fn async_contract() -> Result<(), Error> {
    futures::executor::block_on(async {
        let cache = RedbCas::in_memory()?;
        let store: &dyn Cas = &cache;
        let bytes = Bytes::from_static(b"async");
        let key = store.aput(bytes.clone()).await?;
        let alias = drisl(&key);
        assert_eq!(
            store.aput_fact(Fact::new(alias, bytes.clone())?).await?,
            key
        );
        assert_eq!(store.aget_unchecked(&key).await?, Some(bytes.clone()));
        assert_eq!(store.aget(&alias).await?, Some(bytes));
        assert_eq!(store.asize_unchecked(&key).await?, Some(5));
        assert_eq!(store.asize(&alias).await?, Some(5));
        assert_eq!(
            store.aget_range_unchecked(&key, 0, 2).await?.unwrap(),
            &b"as"[..]
        );
        assert_eq!(
            store.aget_range(&alias, 4, u64::MAX).await?.unwrap(),
            &b"c"[..]
        );
        assert_eq!(
            store.aget_fact_unchecked(&alias).await?.unwrap().claim(),
            &alias
        );
        assert_eq!(store.aget_fact(&alias).await?.unwrap().claim(), &alias);
        assert_eq!(store.aget(&raw(b"missing")).await?, None);
        Ok(())
    })
}

#[test]
fn reopen_existing_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache.redb");
    assert!(RedbCas::open(&path).is_err());
    let key = {
        let cache = RedbCas::create(&path).unwrap();
        assert!(RedbCas::create(&path).is_err());
        assert_eq!(
            cache.info().unwrap(),
            map([
                ("name", Value::String("redb".into())),
                ("backend", Value::String("file".into())),
                ("path", Value::String(path.to_string_lossy().into_owned())),
            ])
        );
        cache.put("persisted".into()).unwrap()
    };
    let cache = RedbCas::open(&path).unwrap();
    assert_eq!(
        cache.get_fact(&key).unwrap().unwrap().bytes(),
        &Bytes::from_static(b"persisted")
    );
    assert_eq!(cache.block_count().unwrap(), 1);
    assert_eq!(cache.total_bytes().unwrap(), 9);
}

#[test]
fn preserves_first_value_for_a_digest() -> Result<(), Error> {
    let cache = RedbCas::in_memory()?;
    let key = Blake3::of(b"first");
    cache.insert([(key, "first".into()), (key, "collision".into())])?;
    cache.insert([(key, "another collision".into())])?;
    assert_eq!(cache.get(&key.into())?.unwrap(), &b"first"[..]);
    assert_eq!(cache.block_count()?, 1);
    assert_eq!(cache.total_bytes()?, 5);
    Ok(())
}

#[test]
fn failed_batch_rolls_back_insertions() -> Result<(), Error> {
    let cache = RedbCas::in_memory()?;
    {
        let db = cache.database()?;
        let tx = db.begin_write().unwrap();
        tx.open_table(COUNTS)
            .unwrap()
            .insert((), (0, u64::MAX - 1))
            .unwrap();
        tx.commit().unwrap();
    }
    assert!(matches!(
        cache.put_many(vec!["a".into(), "b".into()]),
        Err(Error::Backend { .. })
    ));
    assert_eq!(
        cache.missing(&[raw(b"a"), raw(b"b")])?,
        [raw(b"a"), raw(b"b")]
    );
    assert_eq!(cache.block_count()?, 0);
    assert_eq!(cache.total_bytes()?, u64::MAX - 1);
    Ok(())
}

#[test]
fn checked_read_rejects_a_payload_under_the_wrong_digest() -> Result<(), Error> {
    let cache = RedbCas::in_memory()?;
    let key = Blake3::of(b"expected");
    cache.insert([(key, "wrong bytes".into())])?;
    assert_eq!(
        cache.get_unchecked(&key.into())?.unwrap(),
        &b"wrong bytes"[..]
    );
    assert!(matches!(cache.get(&key.into()), Err(Error::Check { .. })));
    assert!(matches!(
        cache.get_fact(&key.into()),
        Err(Error::Check { .. })
    ));
    let mut output = Vec::new();
    assert!(matches!(
        cache.get_to(&key.into(), &mut output),
        Err(Error::Check { .. })
    ));
    assert!(output.is_empty());
    Ok(())
}

const CHILD_PATH: &str = "COVALENCE_REDB_TEST_PATH";
const CHILD_DEFERRED: &str = "COVALENCE_REDB_TEST_DEFERRED";

#[test]
#[ignore = "run by the crash recovery tests in a child process"]
fn crash_child() {
    let Some(path) = std::env::var_os(CHILD_PATH) else {
        return;
    };
    let deferred = std::env::var_os(CHILD_DEFERRED).is_some();
    let cache = RedbCas::create(&path).unwrap();
    let cache = if deferred {
        drop(cache);
        RedbCas::open_with_options(
            path,
            RedbOptions {
                durability: Durability::None,
            },
        )
        .unwrap()
    } else {
        cache
    };

    cache
        .put_many(vec!["first".into(), "second".into(), "third".into()])
        .unwrap();
    if deferred {
        cache.sync().unwrap();
        cache.put("unsynced".into()).unwrap();
        assert!(cache.has(&raw(b"unsynced")).unwrap());
    }
    println!("committed blocks ready");

    let db = cache.database().unwrap();
    let write = db.begin_write().unwrap();
    let mut table = write.open_table(BLOCKS).unwrap();
    let sentinel = Blake3::of(b"uncommitted");
    table
        .insert(sentinel.digest(), &b"uncommitted"[..])
        .unwrap();
    println!("uncommitted write ready");
    io::stdout().flush().unwrap();
    std::process::exit(137);
}

fn run_crash_recovery(deferred: bool) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache.redb");
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "tests::crash_child", "--ignored", "--nocapture"]);
    command.env(CHILD_PATH, &path).env_remove(CHILD_DEFERRED);
    if deferred {
        command.env(CHILD_DEFERRED, "1");
    }
    let child = command.output().unwrap();
    assert_eq!(child.status.code(), Some(137), "{child:?}");
    let stdout = String::from_utf8_lossy(&child.stdout);
    assert!(stdout.contains("committed blocks ready"), "{stdout}");
    assert!(stdout.contains("uncommitted write ready"), "{stdout}");

    let cache = RedbCas::open(&path).unwrap();
    assert!(cache.check_integrity().unwrap());
    for bytes in [&b"first"[..], &b"second"[..], &b"third"[..]] {
        assert_eq!(cache.get_fact(&raw(bytes)).unwrap().unwrap().bytes(), bytes);
    }
    assert!(!cache.has(&raw(b"uncommitted")).unwrap());
    assert!(!cache.has(&raw(b"unsynced")).unwrap());
    assert_eq!(cache.block_count().unwrap(), 3);
    assert_eq!(cache.total_bytes().unwrap(), 16);
}

#[test]
fn recovers_after_abrupt_exit() {
    run_crash_recovery(false);
}

#[test]
fn sync_makes_deferred_writes_survive_abrupt_exit() {
    run_crash_recovery(true);
}

#[test]
fn readers_observe_whole_batches_from_concurrent_writers() -> Result<(), Error> {
    const BATCHES: usize = 40;
    let dir = tempfile::tempdir().unwrap();
    let cache = RedbCas::create(dir.path().join("cache.redb")).unwrap();
    let start = Barrier::new(4);
    let batches: Vec<_> = (0..BATCHES)
        .map(|i| {
            [
                Bytes::from(format!("left {i}")),
                Bytes::from(format!("right {i}")),
            ]
        })
        .collect();
    let keys: Vec<_> = batches.iter().map(|[a, b]| [raw(a), raw(b)]).collect();
    thread::scope(|scope| {
        for lane in 0..2 {
            let writer = cache.clone();
            let (start, batches) = (&start, &batches);
            scope.spawn(move || {
                start.wait();
                for batch in batches.iter().skip(lane).step_by(2) {
                    writer.put_many(batch.to_vec()).unwrap();
                }
            });
            let reader = cache.clone();
            let keys = &keys;

            scope.spawn(move || {
                start.wait();
                for _ in 0..4 {
                    for pair in keys {
                        match reader.missing(pair).unwrap().len() {
                            0 => assert!(
                                pair.iter()
                                    .all(|key| reader.get_fact(key).unwrap().is_some())
                            ),
                            2 => (),
                            count => panic!("batch had {count} missing entries"),
                        }
                    }
                }
            });
        }
    });
    assert_eq!(cache.block_count()?, 2 * BATCHES as u64);
    assert!(
        cache
            .missing(&keys.into_iter().flatten().collect::<Vec<_>>())?
            .is_empty()
    );
    Ok(())
}
