use std::{
    collections::HashSet,
    sync::{Arc, Barrier},
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_sqlite::{Sha256Policy, SqliteCas};
use covalence_cas_trait::{
    Cas, Error, GetExt, Put, Reclaimed, RetentionPolicy, ScopeError, ScopeOptions, map,
};
use covalence_lib_cid::{Blake3, Cid, Format, Sha256};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_sqlite::Connection;

fn both(run: impl Fn(Arc<dyn Cas>)) {
    run(MemoryCas::default().into_dyn());
    let tmp = tempfile::tempdir().unwrap();
    run(SqliteCas::open(tmp.path().join("cas.db"))
        .unwrap()
        .into_dyn());
}

fn options(policy: RetentionPolicy) -> ScopeOptions {
    ScopeOptions {
        policy,
        ..ScopeOptions::default()
    }
}

fn link(store: &dyn Cas, children: &[Cid]) -> Cid {
    let value = Value::List(
        children
            .iter()
            .map(|cid| Value::Link(cid.cast().unwrap()))
            .collect(),
    );
    let bytes = value.encode().unwrap();
    let cid = value.cid().unwrap().into();
    assert!(store.put(bytes.into()).unwrap().same_multihash(&cid));
    cid
}

fn check(store: &dyn Cas, keys: &[Cid]) {
    for key in keys {
        assert!(store.get_fact(key).unwrap().is_some(), "missing {key}");
    }
}

fn counted(blocks: u64, bytes: u64) -> Reclaimed {
    Reclaimed { blocks, bytes }
}

#[test]
fn shared_claims_delete_and_unscoped_put() {
    both(|root| {
        let a = root.scope(ScopeOptions::default()).unwrap();
        let b = root.scope(ScopeOptions::default()).unwrap();
        assert!(a.collects_scopes());
        assert!(Arc::ptr_eq(&a.parent().unwrap(), &root));
        assert_ne!(a.scope_id(), b.scope_id());

        let shared = a.put("shared".into()).unwrap();
        assert_eq!(b.put("shared".into()).unwrap(), shared);
        let exclusive = a.put("a".into()).unwrap();
        let deleted = a.put("deleted".into()).unwrap();
        assert!(a.delete(&deleted).unwrap());
        assert!(!b.delete(&deleted).unwrap());
        let durable = a.put("durable".into()).unwrap();
        assert_eq!(root.put("durable".into()).unwrap(), durable);

        assert_eq!(
            root.stats().unwrap(),
            map([("blocks", Value::Integer(4)), ("bytes", Value::Integer(21))])
        );
        assert_eq!(root.gc().unwrap(), counted(1, 7));
        assert_eq!(a.close().unwrap(), counted(1, 1));
        assert_eq!(a.close().unwrap(), counted(0, 0));
        assert!(b.get(&exclusive).unwrap().is_none());
        check(&a, &[shared, durable]);
        assert_eq!(b.close().unwrap(), counted(1, 6));
        assert!(a.get(&shared).unwrap().is_none());
        check(&root, &[durable]);
        assert!(
            matches!(a.put("late".into()), Err(Error::Scope { source }) if matches!(*source, ScopeError::Closed { .. }))
        );
    });
}

#[test]
fn memory_retain_respects_scope_claims() {
    let store = std::sync::Arc::new(MemoryCas::default());
    let root: Arc<dyn Cas> = store.clone();
    let scope = root.scope(ScopeOptions::default()).unwrap();
    let kept = scope.put("scoped".into()).unwrap();
    assert!(scope.get_retained_fact(&kept, 5).unwrap().is_none());
    assert_eq!(
        scope.get_retained_fact(&kept, 6).unwrap().unwrap().bytes(),
        "scoped"
    );
    let old = root.put("unscoped".into()).unwrap();
    assert_eq!(store.retain(&HashSet::new()), 1);
    assert!(!root.has(&old).unwrap());
    check(&root, &[kept]);
    assert_eq!(scope.close().unwrap(), counted(1, 6));
}

#[test]
fn policy_sweeps_preserve_checked_pins_and_report_exact_payload() {
    let leaf = Blake3::of(b"four");
    let node_len = Value::List(vec![Value::Link(leaf.cast().unwrap())])
        .encode()
        .unwrap()
        .len() as u64;
    let policies = [
        (RetentionPolicy::RetainAll, counted(0, 0), counted(2, 5)),
        (RetentionPolicy::PinOnly, counted(2, 5), counted(0, 0)),
        (
            RetentionPolicy::Ttl { milliseconds: 0 },
            counted(2, 5),
            counted(0, 0),
        ),
        (
            RetentionPolicy::Ttl {
                milliseconds: u64::MAX,
            },
            counted(0, 0),
            counted(2, 5),
        ),
        (
            RetentionPolicy::Quota {
                bytes: 7 + node_len,
            },
            counted(1, 2),
            counted(1, 3),
        ),
        (RetentionPolicy::ExplicitSweep, counted(0, 0), counted(0, 0)),
    ];
    for (policy, sweep, close) in policies {
        both(|root| {
            let scope = root.scope(options(policy)).unwrap();
            let old = scope.put("aa".into()).unwrap();
            let new = scope.put("bbb".into()).unwrap();
            let leaf = scope.put("four".into()).unwrap();
            let node = link(&*scope, &[leaf]);
            let node_len = scope.size(&node).unwrap().unwrap();
            scope.pin(&node).unwrap();
            scope.pin(&node).unwrap();
            // A repeat write refreshes TTL, while preserving quota order.
            assert_eq!(scope.put("aa".into()).unwrap(), old);
            assert_eq!(scope.gc().unwrap(), sweep, "{policy:?}");
            assert_eq!(scope.close().unwrap(), close, "{policy:?}");
            check(&scope, &[node, leaf]);
            let expected = if policy == RetentionPolicy::ExplicitSweep {
                counted(2, 5)
            } else {
                counted(0, 0)
            };
            assert_eq!(root.gc().unwrap(), expected);
            assert!(!root.has(&old).unwrap());
            assert!(!root.has(&new).unwrap());
            assert!(scope.unpin(&node).unwrap());
            assert!(!scope.unpin(&node).unwrap());
            assert_eq!(root.gc().unwrap(), counted(2, node_len + 4));
        });
    }
}

#[test]
fn nesting_and_handoff_are_atomic() {
    both(|root| {
        let parent = root.scope(options(RetentionPolicy::PinOnly)).unwrap();
        let child = parent
            .scope(options(RetentionPolicy::PromoteOnClose))
            .unwrap();
        assert!(root.open_scope(child.scope_id().unwrap()).is_err());
        assert!(parent.close().is_err());
        let ephemeral = child
            .scope(options(RetentionPolicy::Ttl { milliseconds: 0 }))
            .unwrap();
        let shared = ephemeral.put("shared".into()).unwrap();
        let left = link(&*ephemeral, &[shared]);
        // Visit the same block first as a raw leaf and then as DRISL.
        let raw = Cid::new(Format::BLAKE3, left.digest()).unwrap();
        let dag = link(&*ephemeral, &[raw, left]);
        let outside = ephemeral.put("discard".into()).unwrap();
        ephemeral.promote(&dag).unwrap();
        assert_eq!(ephemeral.close().unwrap(), counted(1, 7));
        assert_eq!(child.gc().unwrap(), counted(0, 0));
        assert!(!root.has(&outside).unwrap());
        check(&root, &[dag, left, shared]);

        // Promotion pins are owned by the destination even if it closes.
        child.promote(&dag).unwrap();
        child.unpin(&dag).unwrap();
        let young = child.put("young".into()).unwrap();
        assert_eq!(pollster::block_on(child.aclose()).unwrap(), counted(0, 0));
        check(&root, &[young, dag, left, shared]);
        assert_eq!(parent.gc().unwrap(), counted(1, 5));
        parent.promote(&dag).unwrap();
        parent.unpin(&dag).unwrap();
        parent.close().unwrap();
        check(&root, &[dag, left, shared]);
        assert!(root.unpin(&dag).unwrap());
        assert_eq!(root.gc().unwrap().blocks, 3);

        let generation = root
            .scope(options(RetentionPolicy::PromoteOnClose))
            .unwrap();
        let durable = generation.put("old generation".into()).unwrap();
        assert_eq!(generation.close().unwrap(), counted(0, 0));
        assert_eq!(root.gc().unwrap(), counted(0, 0));
        check(&root, &[durable]);
    });
}

#[test]
fn invalid_handoff_preserves_neither_partial_pins_nor_partial_claims() {
    both(|root| {
        let scope = root.scope(ScopeOptions::default()).unwrap();
        let a = scope.put("a".into()).unwrap();
        let missing: Cid = Blake3::of(b"missing").into();
        let dag = link(&*scope, &[a, missing]);
        assert!(
            matches!(scope.promote(&dag), Err(Error::Scope { source }) if matches!(*source, ScopeError::Missing { key } if key == missing))
        );
        let invalid = scope.put(vec![0xff].into()).unwrap();
        let invalid = Cid::new(Format::DRISL_BLAKE3, invalid.digest()).unwrap();
        assert!(scope.pin(&invalid).is_err());
        assert_eq!(scope.close().unwrap().blocks, 3);
        assert!(!root.unpin(&dag).unwrap());
    });
}

#[test]
fn async_facts_and_streamed_puts_claim_blocks() {
    both(|root| {
        let scope = root.scope(ScopeOptions::default()).unwrap();
        let a = pollster::block_on(scope.aput("async".into())).unwrap();
        let fact = root.get_fact(&a).unwrap().unwrap();
        assert_eq!(pollster::block_on(scope.aput_fact(fact)).unwrap(), a);
        let bytes = b"stream";
        let b = scope
            .put_from(Blake3::of(bytes), &mut &bytes[..], bytes.len() as u64)
            .unwrap();
        assert_eq!(
            pollster::block_on(scope.aget(&b)).unwrap().unwrap(),
            &bytes[..]
        );
        assert_eq!(scope.close().unwrap(), counted(2, 11));
    });
}

#[test]
fn reopen_restores_scope_hierarchy_policy_and_pin_closure() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("cas.db");
    let policy = ScopeOptions {
        policy: RetentionPolicy::Ttl { milliseconds: 0 },
        meta: map([("hint", Value::String("scratch".into()))]),
    };
    let (outer_id, id, pinned, leaf, scratch) = {
        let root = SqliteCas::open(&path).unwrap().into_dyn();
        let outer = root.scope(ScopeOptions::default()).unwrap();
        let scope = outer.scope(policy.clone()).unwrap();
        let leaf = scope.put("leaf".into()).unwrap();
        let pinned = link(&*scope, &[leaf]);
        scope.pin(&pinned).unwrap();
        let scratch = scope.put("scratch".into()).unwrap();
        (
            outer.scope_id().unwrap(),
            scope.scope_id().unwrap(),
            pinned,
            leaf,
            scratch,
        )
    };
    let root = SqliteCas::open(&path).unwrap().into_dyn();
    let outer = root.open_scope(outer_id).unwrap();
    let scope = outer.open_scope(id).unwrap();
    let info = scope.scope_info().unwrap();
    assert_eq!(info.options, policy);
    assert_eq!(info.parent, Some(outer_id));
    assert!(!info.closed);
    assert_eq!(scope.gc().unwrap(), counted(1, 7));
    assert_eq!(scope.close().unwrap(), counted(0, 0));
    assert!(!root.has(&scratch).unwrap());
    drop((scope, outer, root));
    let root = SqliteCas::open(&path).unwrap().into_dyn();
    let scope = root.open_scope(outer_id).unwrap().open_scope(id).unwrap();
    assert!(scope.scope_info().unwrap().closed);
    check(&scope, &[pinned, leaf]);
    assert!(scope.unpin(&pinned).unwrap());
    assert_eq!(root.gc().unwrap().blocks, 2);
    assert_eq!(root.gc().unwrap(), counted(0, 0));
}

#[test]
fn reopen_migrated_database_while_another_connection_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("cas.db");
    let root = SqliteCas::open(&path).unwrap().into_dyn();
    let scope = root.scope(ScopeOptions::default()).unwrap();
    let key = scope.put("scope payload".into()).unwrap();
    let id = scope.scope_id().unwrap();

    let writer = Connection::open(&path).unwrap();
    writer
        .execute_batch("BEGIN IMMEDIATE; INSERT INTO meta VALUES ('test-writer', X'01')")
        .unwrap();

    let reopened = SqliteCas::open(&path).unwrap().into_dyn();
    let reopened_scope = reopened.open_scope(id).unwrap();
    check(&reopened_scope, &[key]);
    writer.execute_batch("ROLLBACK").unwrap();
    assert_eq!(reopened_scope.close().unwrap(), counted(1, 13));
}

#[test]
fn sqlite_legacy_data_and_hash_aliases() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("cas.db");
    let old = Blake3::of(b"old");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE blobs (blobid INTEGER PRIMARY KEY, storage TEXT NOT NULL DEFAULT '', data BLOB);
         CREATE TABLE hashes (digest BLOB, hashfn INTEGER, blobid INTEGER, PRIMARY KEY (digest, hashfn));
         INSERT INTO blobs (blobid, data) VALUES (1, X'6f6c64');",
    ).unwrap();
    db.execute("INSERT INTO hashes VALUES (?1, 30, 1)", (old.digest(),))
        .unwrap();
    drop(db);
    let root = SqliteCas::open_with(&path, Sha256Policy::Always)
        .unwrap()
        .into_dyn();
    let scope = root.scope(ScopeOptions::default()).unwrap();
    let key = scope.put("alias".into()).unwrap();
    let sha = Sha256::of(b"alias").into();
    check(&root, &[old.into(), key, sha]);
    assert!(scope.delete(&sha).unwrap());
    assert_eq!(scope.gc().unwrap(), counted(1, 5));
    assert!(!root.has(&sha).unwrap());
    assert!(!root.has(&key).unwrap());
    check(&root, &[old.into()]);
}

#[test]
fn concurrent_readers_writers_and_close_across_handles() {
    fn race(root: Arc<dyn Cas>, second: Arc<dyn Cas>) {
        let a = root.scope(ScopeOptions::default()).unwrap();
        let b = root.scope(ScopeOptions::default()).unwrap();
        let peer_b = second.open_scope(b.scope_id().unwrap()).unwrap();
        let bytes = Bytes::from(vec![0x42; 8192]);
        let leaf = b.put(bytes.clone()).unwrap();
        let node = link(&*b, &[leaf]);
        a.pin(&node).unwrap();
        let held = b.hold(&node).unwrap();
        let start = Barrier::new(3);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                for _ in 0..100 {
                    assert_eq!(
                        second.get_range(&leaf, 4093, 13).unwrap().unwrap(),
                        bytes.slice(4093..4106)
                    );
                    check(&a, &[node, leaf]);
                }
            });
            scope.spawn(|| {
                start.wait();
                peer_b.close().unwrap();
                for _ in 0..100 {
                    second.gc().unwrap();
                }
            });
            start.wait();
            for i in 0_u64..100 {
                let key = a.put(i.to_le_bytes().to_vec().into()).unwrap();
                check(&a, &[key]);
            }
            a.unpin(&node).unwrap();
        });
        assert_eq!(second.gc().unwrap(), counted(0, 0));
        check(&second, &[node, leaf]);
        held.release().unwrap();
        assert_eq!(second.gc().unwrap().blocks, 2);
        assert!(!root.has(&leaf).unwrap());
        assert_eq!(a.close().unwrap(), counted(100, 800));
    }

    let memory = MemoryCas::default().into_dyn();
    race(memory.clone(), memory);
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("cas.db");
    race(
        SqliteCas::open(&path).unwrap().into_dyn(),
        SqliteCas::open(&path).unwrap().into_dyn(),
    );
}

#[test]
fn selective_collection_agrees_with_a_claim_set_model() {
    both(|root| {
        let scopes: Vec<_> = (0..4)
            .map(|_| root.scope(ScopeOptions::default()).unwrap())
            .collect();
        let mut claims: [HashSet<usize>; 4] = std::array::from_fn(|_| HashSet::new());
        let payloads: Vec<_> = (1..=37).map(|n| vec![n as u8; n]).collect();
        let keys: Vec<Cid> = payloads.iter().map(|b| Blake3::of(b).into()).collect();
        let mut stored = HashSet::new();
        let mut state = 0xded0_cafe_u64;
        for step in 0..512 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let scope = (state >> 32) as usize % 4;
            let index = (state >> 40) as usize % keys.len();
            if state >> 63 == 0 {
                let key = scopes[scope].put(payloads[index].clone().into()).unwrap();
                assert_eq!(key, keys[index]);
                claims[scope].insert(index);
                stored.insert(index);
            } else {
                assert_eq!(
                    scopes[scope].delete(&keys[index]).unwrap(),
                    claims[scope].remove(&index)
                );
            }
            if step % 11 == 0 {
                let live: HashSet<_> = claims.iter().flatten().copied().collect();
                let removed: Vec<_> = stored.difference(&live).copied().collect();
                assert_eq!(
                    root.gc().unwrap(),
                    counted(
                        removed.len() as u64,
                        removed.iter().map(|&i| payloads[i].len() as u64).sum()
                    )
                );
                for (i, key) in keys.iter().enumerate() {
                    assert_eq!(root.has(key).unwrap(), live.contains(&i));
                }
                stored = live;
            }
        }
    });
}

#[test]
fn aborted_sqlite_close_and_gc_roll_back_every_change() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("cas.db");
    let root = SqliteCas::open(&path).unwrap().into_dyn();
    let scope = root.scope(options(RetentionPolicy::PinOnly)).unwrap();
    let id = scope.scope_id().unwrap();
    let loose = scope.put("loose".into()).unwrap();
    let kept = scope.put("kept".into()).unwrap();
    scope.pin(&kept).unwrap();
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_delete BEFORE DELETE ON blobs
         BEGIN SELECT RAISE(ABORT, 'forced GC failure'); END;",
    )
    .unwrap();
    assert!(scope.gc().is_err());
    assert!(scope.close().is_err());
    drop((scope, root));
    let root = SqliteCas::open(&path).unwrap().into_dyn();
    let scope = root.open_scope(id).unwrap();
    assert!(!scope.scope_info().unwrap().closed);
    check(&root, &[loose, kept]);
    db.execute_batch("DROP TRIGGER fail_delete").unwrap();
    assert_eq!(scope.close().unwrap(), counted(1, 5));
    check(&root, &[kept]);
    assert_eq!(
        db.query_row_with("SELECT COUNT(*) FROM pragma_foreign_key_check", (), |row| {
            row.column::<i64>(0)
        })
        .unwrap()
        .unwrap(),
        0
    );
}

#[test]
fn erase_removes_a_block_from_every_holder_unless_guarded() {
    both(|root| {
        let bytes = Value::String("private".into()).encode().unwrap();
        let key = Blake3::of(&bytes);
        let other = Blake3::of(b"other");
        root.put("other".into()).unwrap();
        let drisl = Cid::new(Format::DRISL_BLAKE3, key.digest()).unwrap();
        let parent = {
            root.put(bytes.clone().into()).unwrap();
            link(&root, &[drisl])
        };
        let held = |error| {
            matches!(error, Err(Error::Scope { source })
                if matches!(*source, ScopeError::Held { key: held } if held == key.into()))
        };

        // Each kind of cover blocks it, and only while it lasts.
        let scope = root.scope(ScopeOptions::default()).unwrap();
        scope.put(bytes.clone().into()).unwrap();
        assert!(held(root.erase(&[other, key])));
        assert!(scope.delete(&key.into()).unwrap());
        root.pin(&parent).unwrap();
        assert!(held(root.erase(&[other, key])));
        assert!(root.unpin(&parent).unwrap());
        let reader = root.hold(&parent).unwrap();
        assert!(held(root.erase(&[other, key])));
        // A refused call erases none of its blocks.
        check(&root, &[key.into(), drisl, other.into()]);
        reader.release().unwrap();
        // A scope controls only its own claims.
        assert!(matches!(
            scope.erase(&[key]),
            Err(Error::Unsupported { .. })
        ));

        root.erase(&[other, key]).unwrap();
        assert_eq!(root.missing(&[key.into(), other.into()]).unwrap().len(), 2);
        assert!(root.get(&drisl).unwrap().is_none());
        check(&root, &[parent]);
        root.erase(&[other, key]).unwrap();
        // The bytes may be stored again.
        root.put(bytes.into()).unwrap();
        check(&root, &[drisl]);
    });
}

/// The `erase` outcomes of the Lean model `ArenaRetention`.
#[test]
fn erase_replays_the_lean_vectors() {
    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../prototypes/cas-provider-laws/vectors/arena-retention.json"
    ))
    .unwrap();
    for case in vectors["cases"].as_array().unwrap() {
        both(|root| {
            let shared: Cid = root.put("shared".into()).unwrap();
            let key = Blake3::of(b"shared");
            let kinds = case["guards"].as_array().unwrap().iter().enumerate();
            let mut guards: Vec<_> = kinds
                .map(|(n, kind)| -> Option<Box<dyn FnOnce() + '_>> {
                    let root = &root;
                    // A block of its own that links to the shared one.
                    let links = [shared, root.put(format!("{n}").into()).unwrap()];
                    let parent = link(root, &links);
                    Some(match kind.as_str().unwrap() {
                        "job" => {
                            let scope = root.scope(ScopeOptions::default()).unwrap();
                            scope.put("shared".into()).unwrap();
                            Box::new(move || assert!(scope.delete(&shared).unwrap()))
                        }
                        "snapshot" | "backup" => {
                            root.pin(&parent).unwrap();
                            Box::new(move || assert!(root.unpin(&parent).unwrap()))
                        }
                        "reader" => {
                            let reader = root.hold(&parent).unwrap();
                            Box::new(move || reader.release().unwrap())
                        }
                        kind => panic!("unknown Lean claim kind: {kind}"),
                    })
                })
                .collect();
            let order = case["release"].as_array().unwrap();
            for (release, erased) in order.iter().zip(case["erase"].as_array().unwrap()) {
                let index = usize::try_from(release.as_u64().unwrap()).unwrap();
                guards[index].take().unwrap()();
                let erased = erased.as_bool().unwrap();
                assert_eq!(root.erase(&[key]).is_ok(), erased, "{case}");
                assert_eq!(root.has(&shared).unwrap(), !erased, "{case}");
            }
        });
    }
}

/// Whether any file in `dir` holds `needle`.
fn on_disk(dir: &std::path::Path, needle: &[u8]) -> bool {
    std::fs::read_dir(dir).unwrap().any(|entry| {
        let bytes = std::fs::read(entry.unwrap().path()).unwrap();
        bytes.windows(needle.len()).any(|window| window == needle)
    })
}

#[test]
fn erase_leaves_no_bytes_in_the_database_or_its_log() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("cas.db");
    let store = SqliteCas::open_with(&path, Sha256Policy::Always).unwrap();
    // Small blocks move between pages as the table grows. Long ones have
    // pages of their own.
    let block = |n: usize| format!("PRIVATE-{n:04}-").repeat(1 + n % 5 * 60 * (n % 7 / 5));
    let blocks: Vec<_> = (0..200).map(block).collect();
    for bytes in &blocks {
        let _: Cid = store.put(bytes.clone().into()).unwrap();
        let _: Cid = store.put(bytes.repeat(9).into()).unwrap();
    }
    let kept: Cid = Blake3::of(blocks[0].repeat(9).as_bytes()).into();
    let keys: Vec<_> = blocks
        .iter()
        .flat_map(|bytes| [bytes.clone(), bytes.repeat(9)])
        .map(|bytes| Blake3::of(bytes.as_bytes()))
        .filter(|key| Cid::from(*key) != kept)
        .collect();
    let left = || (0..200).filter(|n| on_disk(tmp.path(), format!("PRIVATE-{n:04}-").as_bytes()));
    assert_eq!(left().count(), 200);

    // A reader that still uses the log makes the first try incomplete.
    let reader = Connection::open_existing(&path).unwrap();
    reader
        .execute_batch("BEGIN; SELECT COUNT(*) FROM blobs;")
        .unwrap();
    let error = store.erase(&keys).unwrap_err();
    assert!(error.to_string().contains("write-ahead log"), "{error}");
    reader.execute_batch("COMMIT").unwrap();

    store.erase(&keys).unwrap();
    assert_eq!(left().collect::<Vec<_>>(), [0]);
    check(&store, &[kept]);
    let sha256: Cid = Sha256::of(blocks[1].as_bytes()).into();
    assert!(!store.has(&sha256).unwrap());
    assert!(store.verify().unwrap().is_empty());
    let read_only = SqliteCas::open_read_only(&path).unwrap();
    let error = read_only.erase(&keys).unwrap_err();
    assert!(matches!(error, Error::Unsupported { .. }));
}
