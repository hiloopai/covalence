use std::{env, path::Path, process::Command};

use covalence_cas_memory::MemoryCas;
use tempfile::TempDir;

use super::*;

const LIMITS: Limits = Limits {
    blocks: 64,
    bytes: 65536,
    rows: 64,
};
const HALTED: i32 = 73;

fn closure(source: &dyn Cas) -> (Cid<Bdasl>, Cid<Bdasl>) {
    let leaf = crate::store(source, &Value::Null).unwrap();
    let root = crate::store(source, &Value::Link(leaf)).unwrap();
    (root, leaf)
}

fn object_fixture() -> (Arc<dyn Cas>, ObjectId, Cid<Bdasl>, Cid<Bdasl>) {
    let source = MemoryCas::default().into_dyn();
    let object = ObjectId(O256::from_array([7; 32]));
    let old = ObjectIndex::empty(source.clone())
        .unwrap()
        .put(object, &Value::Null)
        .unwrap();
    let new = old.put(object, &Value::Bool(true)).unwrap();
    (source, object, old.root(), new.root())
}

#[test]
fn worker() {
    let Some(path) = env::var_os("COV_G5_WORKER_DB") else {
        return;
    };
    let operation = env::var("COV_G5_WORKER_OP").unwrap();
    let stop: usize = env::var("COV_G5_WORKER_STOP").unwrap().parse().unwrap();
    let mut steps = 0;
    let mut checkpoint = || {
        steps += 1;
        if steps == stop {
            std::process::exit(HALTED);
        }
    };
    let mut server = DomainServer::open(path).unwrap();
    if operation == "restart" {
        let (_, object, _, _) = object_fixture();
        let number = NonZeroU64::new(stop as u64).unwrap();
        assert_eq!(
            server.resolve("old", number).unwrap(),
            Some((object, Value::Null))
        );
        assert_eq!(
            server.resolve("new", number).unwrap(),
            Some((object, Value::Bool(true)))
        );
        println!("COV_G5_ID={:?}", server.id());
        return;
    }
    let source = MemoryCas::default();
    let (root, leaf) = closure(&source);
    match operation.as_str() {
        "copy" => server
            .copy_with(&source, root, LIMITS, "one", &mut checkpoint)
            .unwrap(),
        "publish" => {
            server
                .publish_with("ref", 1, root, "candidate", &mut checkpoint)
                .unwrap();
        }
        "collect" => {
            assert!(server.collect_with(leaf, "one", &mut checkpoint).unwrap());
        }
        _ => panic!("unexpected worker operation"),
    }
    println!("COV_G5_STEPS={steps}");
}

fn run_worker(path: &Path, operation: &str, stop: usize) -> std::process::Output {
    Command::new(env::current_exe().unwrap())
        .args(["--exact", "domain::tests::worker", "--nocapture"])
        .env("COV_G5_WORKER_DB", path)
        .env("COV_G5_WORKER_OP", operation)
        .env("COV_G5_WORKER_STOP", stop.to_string())
        .output()
        .unwrap()
}

fn output_line(output: std::process::Output, prefix: &str) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix(prefix))
        .unwrap()
        .to_owned()
}

#[test]
fn every_durable_checkpoint_recovers() {
    let source = MemoryCas::default();
    let (root, leaf) = closure(&source);
    let old_root = crate::store(&source, &Value::Bool(false)).unwrap();
    for operation in ["copy", "publish", "collect"] {
        let prepare = |db: &Path| {
            let mut server = DomainServer::open(db).unwrap();
            if operation != "copy" {
                server.copy(&source, root, LIMITS, "one").unwrap();
            }
            if operation == "publish" {
                server.copy(&source, old_root, LIMITS, "one").unwrap();
                server.publish("ref", 0, old_root, "initial").unwrap();
            }
        };
        let dir = TempDir::new().unwrap();
        let baseline = dir.path().join("baseline.db");
        prepare(&baseline);
        let steps: usize = output_line(run_worker(&baseline, operation, 0), "COV_G5_STEPS=")
            .parse()
            .unwrap();
        assert!(steps >= 5);
        for stop in 1..=steps {
            let db = dir.path().join(format!("{stop}.db"));
            prepare(&db);
            let output = run_worker(&db, operation, stop);
            assert_eq!(
                output.status.code(),
                Some(HALTED),
                "{operation} {stop}: {output:?}"
            );
            let committed = stop == steps;
            let mut server = DomainServer::open(&db).unwrap();
            match operation {
                "copy" => {
                    assert_eq!(server.has_copy(root, "one").unwrap(), committed);
                    assert_eq!(server.has_copy(leaf, "one").unwrap(), committed);
                    assert_eq!(server.retain(ClaimKind::Job, "p", root).is_ok(), committed);
                    server.copy(&source, root, LIMITS, "one").unwrap();
                    server.retain(ClaimKind::Job, "p", root).unwrap();
                }
                "publish" => {
                    let head = server.head("ref").unwrap().unwrap();
                    assert_eq!(head.root, if committed { root } else { old_root });
                    assert_eq!(head.generation, if committed { 2 } else { 1 });
                    let protected = if committed { leaf } else { old_root };
                    assert!(!server.collect(protected, "one").unwrap());
                    let retry = server.publish("ref", 1, root, "candidate").unwrap();
                    assert_eq!(retry.generation, 2);
                    assert_eq!(server.publish("ref", 1, root, "candidate").unwrap(), retry);
                }
                "collect" => {
                    assert_eq!(server.has_copy(leaf, "one").unwrap(), !committed);
                    assert_eq!(server.retain(ClaimKind::Job, "p", root).is_ok(), !committed);
                    if !committed {
                        server.release(ClaimKind::Job, "p").unwrap();
                    }
                    assert_eq!(server.collect(leaf, "one").unwrap(), !committed);
                    assert!(server.retain(ClaimKind::Job, "late", root).is_err());
                }
                _ => unreachable!(),
            }
        }
        println!("{operation}: {steps} interruption checkpoints recovered");
    }
}

#[test]
fn independent_processes_reopen_after_moving_retained_versions() {
    let (source, object, old, new) = object_fixture();
    let dir = TempDir::new().unwrap();
    let mut ids = Vec::new();
    for suffix in ["a", "b"] {
        let db = dir.path().join(suffix);
        let mut server = DomainServer::open(&db).unwrap();
        ids.push(server.id());
        for (name, root) in [("old", old), ("new", new)] {
            server.copy(source.as_ref(), root, LIMITS, "one").unwrap();
            server.retain(ClaimKind::Snapshot, name, root).unwrap();
        }
        if suffix == "b" {
            let other = ObjectId(O256::from_array([8; 32]));
            let extra = ObjectIndex::open(source.clone(), old)
                .unwrap()
                .put(other, &Value::Null)
                .unwrap()
                .root();
            server.copy(source.as_ref(), extra, LIMITS, "one").unwrap();
            server.retain(ClaimKind::Snapshot, "extra", extra).unwrap();
            server.assign("extra", other).unwrap();
        }
        let number = server.assign("old", object).unwrap();
        assert_eq!(number.get(), if suffix == "a" { 1 } else { 2 });
        server.publish("ref", 0, old, "initial").unwrap();
        server.publish("ref", 1, new, "edit").unwrap();

        let expected_id = format!("{:?}", server.id());
        drop(server);
        let actual = output_line(
            run_worker(&db, "restart", number.get() as usize),
            "COV_G5_ID=",
        );
        assert_eq!(actual, expected_id);
        let mut server = DomainServer::open(&db).unwrap();
        for root in [old, new] {
            server.replicate(root, LIMITS, "two").unwrap();
        }
        let blocks = {
            let mut select = server
                .writer
                .prepare("SELECT DISTINCT block FROM arena_closure WHERE root = ?1 OR root = ?2")
                .unwrap();
            select
                .rows((old.to_bytes(), new.to_bytes()))
                .unwrap()
                .map(|row| row.column::<Vec<u8>>(0))
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        for block in blocks {
            let cid = Cid::from_bytes(&block).unwrap();
            assert!(server.collect(cid, "one").unwrap());
            assert!(!server.has_copy(cid, "one").unwrap());
            assert!(server.has_copy(cid, "two").unwrap());
        }
        drop(server);
        {
            let actual = output_line(
                run_worker(&db, "restart", number.get() as usize),
                "COV_G5_ID=",
            );
            assert_eq!(actual, expected_id);
        }
        let mut server = DomainServer::open(&db).unwrap();
        assert!(server.retire(number).unwrap());
        assert!(!server.retire(number).unwrap());
        assert!(server.resolve("old", number).unwrap().is_none());
        assert!(
            server
                .read(ClaimKind::Snapshot, "old", old)
                .unwrap()
                .is_some()
        );
        assert!(server.assign("old", object).unwrap() > number);
    }
    assert_ne!(ids[0], ids[1]);
    let fresh = DomainServer::open(dir.path().join("fresh")).unwrap();
    assert!(!ids.contains(&fresh.id()));
}

fn strace_worker(db: &Path, operation: &str, syscall: &str, when: usize) -> std::process::Output {
    let mut wal = db.as_os_str().to_owned();
    wal.push("-wal");
    // Writes and syncs to the WAL and, at checkpoints, to the database file.
    Command::new("strace")
        .args(["-f", "-qq", "-o", "/dev/null", "-P"])
        .arg(&wal)
        .arg("-P")
        .arg(db)
        .arg(format!("--trace={syscall}"))
        .arg(format!("--inject={syscall}:signal=KILL:when={when}"))
        .arg(env::current_exe().unwrap())
        .args(["--exact", "domain::tests::worker", "--nocapture"])
        .env("COV_G5_WORKER_DB", db)
        .env("COV_G5_WORKER_OP", operation)
        .env("COV_G5_WORKER_STOP", "0")
        .output()
        .unwrap()
}

/// SIGKILL the worker at each write and sync of its WAL or database file,
/// then check that the database holds the complete state from before or
/// after the operation and that a retry succeeds. Needs `strace`; run it
/// with `--ignored`.
#[test]
#[ignore = "needs strace"]
fn sigkill_at_each_wal_write_or_sync_recovers() {
    use std::os::unix::process::ExitStatusExt;
    let source = MemoryCas::default();
    let (root, leaf) = closure(&source);
    let old_root = crate::store(&source, &Value::Bool(false)).unwrap();
    let mut total = 0;
    for operation in ["copy", "publish", "collect"] {
        let prepare = |db: &Path| {
            let mut server = DomainServer::open(db).unwrap();
            if operation != "copy" {
                server.copy(&source, root, LIMITS, "one").unwrap();
            }
            if operation == "publish" {
                server.copy(&source, old_root, LIMITS, "one").unwrap();
                server.publish("ref", 0, old_root, "initial").unwrap();
            }
        };
        let dir = TempDir::new().unwrap();
        let (mut kills, mut after) = (0, 0);
        for syscall in ["pwrite64", "write", "fsync", "fdatasync"] {
            for when in 1.. {
                let db = dir.path().join(format!("{syscall}-{when}.db"));
                prepare(&db);
                let output = strace_worker(&db, operation, syscall, when);
                if output.status.signal() != Some(9) {
                    assert!(
                        output.status.success(),
                        "{operation} {syscall} {when}: {output:?}"
                    );
                    break;
                }
                kills += 1;
                let mut server = DomainServer::open(&db).unwrap();
                let committed = match operation {
                    "copy" => {
                        let copied = server.has_copy(root, "one").unwrap();
                        assert_eq!(server.has_copy(leaf, "one").unwrap(), copied);
                        assert_eq!(server.retain(ClaimKind::Job, "p", root).is_ok(), copied);
                        server.copy(&source, root, LIMITS, "one").unwrap();
                        server.retain(ClaimKind::Job, "p", root).unwrap();
                        copied
                    }
                    "publish" => {
                        let head = server.head("ref").unwrap().unwrap();
                        let published = head.root == root;
                        assert!(published || head.root == old_root);
                        assert_eq!(head.generation, if published { 2 } else { 1 });
                        let protected = if published { leaf } else { old_root };
                        assert!(!server.collect(protected, "one").unwrap());
                        let retry = server.publish("ref", 1, root, "candidate").unwrap();
                        assert_eq!(retry.generation, 2);
                        assert_eq!(server.publish("ref", 1, root, "candidate").unwrap(), retry);
                        published
                    }
                    "collect" => {
                        let collected = !server.has_copy(leaf, "one").unwrap();
                        assert_eq!(server.retain(ClaimKind::Job, "p", root).is_ok(), !collected);
                        if !collected {
                            server.release(ClaimKind::Job, "p").unwrap();
                        }
                        assert_eq!(server.collect(leaf, "one").unwrap(), !collected);
                        assert!(server.retain(ClaimKind::Job, "late", root).is_err());
                        collected
                    }
                    _ => unreachable!(),
                };
                after += usize::from(committed);
            }
        }
        assert!(kills > 0);
        println!(
            "{operation}: {kills} SIGKILLs at SQLite writes and syncs recovered ({after} after commit)"
        );
        total += kills;
    }
    println!("total: {total} SIGKILLs recovered");
}

/// The table that earlier versions created does not allow a missing root.
#[test]
fn heads_of_an_earlier_version_can_be_read_and_moved() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("server.db");
    let source = MemoryCas::default();
    let (root, leaf) = closure(&source);
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE arena_heads (
             name TEXT PRIMARY KEY, root BLOB NOT NULL, generation INTEGER NOT NULL
         );",
    )
    .unwrap();
    db.execute(
        "INSERT INTO arena_heads VALUES ('ref', ?1, 3)",
        (leaf.to_bytes(),),
    )
    .unwrap();
    drop(db);
    let mut server = DomainServer::open(&path).unwrap();
    let head = |root, generation| Published { root, generation };
    assert_eq!(server.head("ref").unwrap(), Some(head(leaf, 3)));
    server.copy(&source, root, LIMITS, "one").unwrap();
    for stale in [i64::MIN, -1, 0, 2, 4] {
        let refused = server.publish("ref", stale, root, "edit").unwrap_err();
        assert!(matches!(refused, RetainError::StaleGeneration));
    }
    let moved = server.publish("ref", 3, root, "edit").unwrap();
    assert_eq!(moved, head(root, 4));
    assert_eq!(server.head("ref").unwrap(), Some(moved));
}
