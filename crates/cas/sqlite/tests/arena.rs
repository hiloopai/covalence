use std::{
    collections::HashSet,
    sync::{Arc, Barrier},
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_sqlite::{Sha256Policy, SqliteCas};
use covalence_cas_trait::{
    ArenaError, ArenaOptions, Cas, Error, GetExt, Reclaimed, RetentionPolicy, map,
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

fn options(policy: RetentionPolicy) -> ArenaOptions {
    ArenaOptions {
        policy,
        ..ArenaOptions::default()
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
        let a = root.arena(ArenaOptions::default()).unwrap();
        let b = root.arena(ArenaOptions::default()).unwrap();
        assert!(a.collects_arenas());
        assert!(Arc::ptr_eq(&a.parent().unwrap(), &root));
        assert_ne!(a.arena_id(), b.arena_id());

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
            matches!(a.put("late".into()), Err(Error::Arena { source }) if matches!(*source, ArenaError::Closed { .. }))
        );
    });
}

#[test]
fn memory_retain_respects_scope_claims() {
    let store = std::sync::Arc::new(MemoryCas::default());
    let root: Arc<dyn Cas> = store.clone();
    let arena = root.arena(ArenaOptions::default()).unwrap();
    let kept = arena.put("scoped".into()).unwrap();
    assert!(arena.get_retained_fact(&kept, 5).unwrap().is_none());
    assert_eq!(
        arena.get_retained_fact(&kept, 6).unwrap().unwrap().bytes(),
        "scoped"
    );
    let old = root.put("unscoped".into()).unwrap();
    assert_eq!(store.retain(&HashSet::new()), 1);
    assert!(!root.has(&old).unwrap());
    check(&root, &[kept]);
    assert_eq!(arena.close().unwrap(), counted(1, 6));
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
            let arena = root.arena(options(policy)).unwrap();
            let old = arena.put("aa".into()).unwrap();
            let new = arena.put("bbb".into()).unwrap();
            let leaf = arena.put("four".into()).unwrap();
            let node = link(&*arena, &[leaf]);
            let node_len = arena.size(&node).unwrap().unwrap();
            arena.pin(&node).unwrap();
            arena.pin(&node).unwrap();
            // A repeat write refreshes TTL, while preserving quota order.
            assert_eq!(arena.put("aa".into()).unwrap(), old);
            assert_eq!(arena.gc().unwrap(), sweep, "{policy:?}");
            assert_eq!(arena.close().unwrap(), close, "{policy:?}");
            check(&arena, &[node, leaf]);
            let expected = if policy == RetentionPolicy::ExplicitSweep {
                counted(2, 5)
            } else {
                counted(0, 0)
            };
            assert_eq!(root.gc().unwrap(), expected);
            assert!(!root.has(&old).unwrap());
            assert!(!root.has(&new).unwrap());
            assert!(arena.unpin(&node).unwrap());
            assert!(!arena.unpin(&node).unwrap());
            assert_eq!(root.gc().unwrap(), counted(2, node_len + 4));
        });
    }
}

#[test]
fn nesting_and_handoff_are_atomic() {
    both(|root| {
        let parent = root.arena(options(RetentionPolicy::PinOnly)).unwrap();
        let child = parent
            .arena(options(RetentionPolicy::PromoteOnClose))
            .unwrap();
        assert!(root.open_arena(child.arena_id().unwrap()).is_err());
        assert!(parent.close().is_err());
        let ephemeral = child
            .arena(options(RetentionPolicy::Ttl { milliseconds: 0 }))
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
            .arena(options(RetentionPolicy::PromoteOnClose))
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
        let arena = root.arena(ArenaOptions::default()).unwrap();
        let a = arena.put("a".into()).unwrap();
        let missing: Cid = Blake3::of(b"missing").into();
        let dag = link(&*arena, &[a, missing]);
        assert!(
            matches!(arena.promote(&dag), Err(Error::Arena { source }) if matches!(*source, ArenaError::Missing { key } if key == missing))
        );
        let invalid = arena.put(vec![0xff].into()).unwrap();
        let invalid = Cid::new(Format::DRISL_BLAKE3, invalid.digest()).unwrap();
        assert!(arena.pin(&invalid).is_err());
        assert_eq!(arena.close().unwrap().blocks, 3);
        assert!(!root.unpin(&dag).unwrap());
    });
}

#[test]
fn async_facts_and_streamed_puts_claim_blocks() {
    both(|root| {
        let arena = root.arena(ArenaOptions::default()).unwrap();
        let a = pollster::block_on(arena.aput("async".into())).unwrap();
        let fact = root.get_fact(&a).unwrap().unwrap();
        assert_eq!(pollster::block_on(arena.aput_fact(fact)).unwrap(), a);
        let bytes = b"stream";
        let b = arena
            .put_from(Blake3::of(bytes), &mut &bytes[..], bytes.len() as u64)
            .unwrap();
        assert_eq!(
            pollster::block_on(arena.aget(&b)).unwrap().unwrap(),
            &bytes[..]
        );
        assert_eq!(arena.close().unwrap(), counted(2, 11));
    });
}

#[test]
fn reopen_restores_scope_hierarchy_policy_and_pin_closure() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("cas.db");
    let policy = ArenaOptions {
        policy: RetentionPolicy::Ttl { milliseconds: 0 },
        meta: map([("hint", Value::String("scratch".into()))]),
    };
    let (outer_id, id, pinned, leaf, scratch) = {
        let root = SqliteCas::open(&path).unwrap().into_dyn();
        let outer = root.arena(ArenaOptions::default()).unwrap();
        let arena = outer.arena(policy.clone()).unwrap();
        let leaf = arena.put("leaf".into()).unwrap();
        let pinned = link(&*arena, &[leaf]);
        arena.pin(&pinned).unwrap();
        let scratch = arena.put("scratch".into()).unwrap();
        (
            outer.arena_id().unwrap(),
            arena.arena_id().unwrap(),
            pinned,
            leaf,
            scratch,
        )
    };
    let root = SqliteCas::open(&path).unwrap().into_dyn();
    let outer = root.open_arena(outer_id).unwrap();
    let arena = outer.open_arena(id).unwrap();
    let info = arena.arena_info().unwrap();
    assert_eq!(info.options, policy);
    assert_eq!(info.parent, Some(outer_id));
    assert!(!info.closed);
    assert_eq!(arena.gc().unwrap(), counted(1, 7));
    assert_eq!(arena.close().unwrap(), counted(0, 0));
    assert!(!root.has(&scratch).unwrap());
    drop((arena, outer, root));
    let root = SqliteCas::open(&path).unwrap().into_dyn();
    let arena = root.open_arena(outer_id).unwrap().open_arena(id).unwrap();
    assert!(arena.arena_info().unwrap().closed);
    check(&arena, &[pinned, leaf]);
    assert!(arena.unpin(&pinned).unwrap());
    assert_eq!(root.gc().unwrap().blocks, 2);
    assert_eq!(root.gc().unwrap(), counted(0, 0));
}

#[test]
fn reopen_migrated_database_while_another_connection_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("cas.db");
    let root = SqliteCas::open(&path).unwrap().into_dyn();
    let arena = root.arena(ArenaOptions::default()).unwrap();
    let key = arena.put("scope payload".into()).unwrap();
    let id = arena.arena_id().unwrap();

    let mut writer = Connection::open(&path).unwrap();
    let tx = writer
        .transaction_with_behavior(covalence_lib_sqlite::rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    tx.execute("INSERT INTO meta VALUES ('test-writer', X'01')", [])
        .unwrap();

    let reopened = SqliteCas::open(&path).unwrap().into_dyn();
    let reopened_arena = reopened.open_arena(id).unwrap();
    check(&reopened_arena, &[key]);
    tx.rollback().unwrap();
    assert_eq!(reopened_arena.close().unwrap(), counted(1, 13));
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
    db.execute(
        "INSERT INTO hashes VALUES (?1, 30, 1)",
        [old.digest().as_slice()],
    )
    .unwrap();
    drop(db);
    let root = SqliteCas::open_with(&path, Sha256Policy::Always)
        .unwrap()
        .into_dyn();
    let arena = root.arena(ArenaOptions::default()).unwrap();
    let key = arena.put("alias".into()).unwrap();
    let sha = Sha256::of(b"alias").into();
    check(&root, &[old.into(), key, sha]);
    assert!(arena.delete(&sha).unwrap());
    assert_eq!(arena.gc().unwrap(), counted(1, 5));
    assert!(!root.has(&sha).unwrap());
    assert!(!root.has(&key).unwrap());
    check(&root, &[old.into()]);
}

#[test]
fn concurrent_readers_writers_and_close_across_handles() {
    fn race(root: Arc<dyn Cas>, second: Arc<dyn Cas>) {
        let a = root.arena(ArenaOptions::default()).unwrap();
        let b = root.arena(ArenaOptions::default()).unwrap();
        let peer_b = second.open_arena(b.arena_id().unwrap()).unwrap();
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
        let arenas: Vec<_> = (0..4)
            .map(|_| root.arena(ArenaOptions::default()).unwrap())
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
                let key = arenas[scope].put(payloads[index].clone().into()).unwrap();
                assert_eq!(key, keys[index]);
                claims[scope].insert(index);
                stored.insert(index);
            } else {
                assert_eq!(
                    arenas[scope].delete(&keys[index]).unwrap(),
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
    let arena = root.arena(options(RetentionPolicy::PinOnly)).unwrap();
    let id = arena.arena_id().unwrap();
    let loose = arena.put("loose".into()).unwrap();
    let kept = arena.put("kept".into()).unwrap();
    arena.pin(&kept).unwrap();
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_delete BEFORE DELETE ON blobs
         BEGIN SELECT RAISE(ABORT, 'forced GC failure'); END;",
    )
    .unwrap();
    assert!(arena.gc().is_err());
    assert!(arena.close().is_err());
    drop((arena, root));
    let root = SqliteCas::open(&path).unwrap().into_dyn();
    let arena = root.open_arena(id).unwrap();
    assert!(!arena.arena_info().unwrap().closed);
    check(&root, &[loose, kept]);
    db.execute_batch("DROP TRIGGER fail_delete").unwrap();
    assert_eq!(arena.close().unwrap(), counted(1, 5));
    check(&root, &[kept]);
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap(),
        0
    );
}
