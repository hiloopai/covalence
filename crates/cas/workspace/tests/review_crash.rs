//! Cross-process recovery checks with deterministic crash boundaries.

#![cfg(target_os = "linux")]

use std::{
    fs,
    os::unix::process::ExitStatusExt,
    path::Path,
    process::{Command, ExitStatus},
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

use covalence_cas_vfs::{Delta, Path as TreePath, Profile, Timestamp, Tree};
use covalence_cas_workspace::{
    Basis, CutState, Durability, DurabilityClass, Error, Kind, Outcome, ROOT, Receipt,
    SnapshotRequest, Store, TimeUpdate, Workspace, WorkspaceId,
    fault::{Action, Faults},
};
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_sqlite::Connection;

const ID: WorkspaceId = WorkspaceId([0x73; 16]);
const PROFILE: Profile = Profile::CANDIDATE;
const SIGABRT: i32 = 6;
const SIGKILL: i32 = 9;
static SERIAL: Mutex<()> = Mutex::new(());

fn explicit(seconds: i64, nanos: u32) -> Option<TimeUpdate> {
    Some(TimeUpdate::Explicit(
        Timestamp::new(seconds, nanos).unwrap(),
    ))
}

fn request(id: u8) -> SnapshotRequest {
    SnapshotRequest {
        request_id: [id; 16],
        basis: Basis::Both,
        durability: Durability::Local,
    }
}

fn snapshot(workspace: &Workspace, id: u8) -> Receipt {
    let outcome = workspace.snapshot(request(id)).unwrap();
    let Outcome::Committed(receipt) = outcome else {
        panic!("expected a local receipt, got {outcome:?}");
    };
    receipt
}

fn origin(store: &Store) -> Cid<Bdasl> {
    Tree::empty(store.cas().clone(), PROFILE).unwrap().root()
}

fn child_command(dir: &Path, mode: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "recovery_child", "--nocapture"])
        .env("WORKSPACE_CRASH_DIR", dir)
        .env("WORKSPACE_CRASH_MODE", mode)
        .current_dir(dir);
    command
}

fn kill_at_ready(dir: &Path, mode: &str) {
    let mut child = child_command(dir, mode).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let ready = dir.join("ready");
    while !ready.exists() {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("{mode}: worker exited before reaching the boundary: {status}");
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{mode}: worker did not reach the boundary in 30 seconds");
        }
        thread::sleep(Duration::from_millis(5));
    }
    child.kill().unwrap();
    assert_eq!(child.wait().unwrap().signal(), Some(SIGKILL));
}

#[test]
fn recovery_child() {
    let Some(dir) = std::env::var_os("WORKSPACE_CRASH_DIR") else {
        return;
    };
    let dir = Path::new(&dir);
    let mode = std::env::var("WORKSPACE_CRASH_MODE").unwrap();
    let faults = Faults::new();
    let store = Store::open_with(dir, None, faults.clone()).unwrap();
    let profile = if mode.starts_with("torn-times") {
        Profile::TIMESTAMPS
    } else {
        PROFILE
    };
    let root = Tree::empty(store.cas().clone(), profile).unwrap().root();
    if mode == "create" {
        store.sync().unwrap();
        faults.set("create.journal", Action::Abort);
    }
    let workspace = store.create(ID, profile, root, true).unwrap();
    let file = workspace
        .create(ROOT, b"file", Kind::File { executable: false }, None, None)
        .unwrap();
    workspace.write(file.ino, 0, b"first").unwrap();
    match mode.as_str() {
        "spool-sync" => {
            workspace.fsync(file.ino).unwrap();
            return;
        }
        "torn-wal" | "rotate-wal" => {
            let journal = workspace.dir().join("journal.sqlite");
            let wal = journal.with_extension("sqlite-wal");
            let db = Connection::open(journal).unwrap();
            if mode == "rotate-wal" {
                workspace.fsync(file.ino).unwrap();
            }
            let busy = db
                .query_one_with("PRAGMA wal_checkpoint(TRUNCATE)", (), |row| {
                    row.column::<i64>(0)
                })
                .unwrap();
            assert_eq!(busy, 0);
            assert_eq!(fs::metadata(&wal).unwrap().len(), 0);
            if mode == "rotate-wal" {
                return;
            }
            workspace
                .rename(ROOT, b"file", ROOT, b"kept", false)
                .unwrap();
            workspace.fsync(ROOT).unwrap();
            let stable_len = fs::metadata(&wal).unwrap().len();
            assert!(stable_len > 0);
            workspace
                .rename(ROOT, b"kept", ROOT, b"torn", false)
                .unwrap();
            assert!(fs::metadata(&wal).unwrap().len() > stable_len);
        }
        "block-sync" => {
            let first = snapshot(&workspace, 1);
            workspace.write(file.ino, 0, b"cut!!").unwrap();
            let captured = workspace.capture(request(2)).unwrap();
            workspace.write(file.ino, 0, b"live!").unwrap();
            faults.set("build.stored", Action::Fail);
            assert!(matches!(
                workspace.build(&request(2).request_id),
                Err(Error::Injected {
                    point: "build.stored",
                    ..
                })
            ));
            assert_eq!(
                workspace.cut(&request(2).request_id).unwrap(),
                Some(captured)
            );
            assert_eq!(workspace.info().unwrap().previous, first.tree);
            assert_eq!(workspace.committed_since(0).unwrap(), [first]);
        }
        "torn-extending-write" => {
            workspace.fsync(file.ino).unwrap();
            workspace.write(file.ino, 5, b"torn!").unwrap();
        }
        "torn-times" | "torn-times-atime" | "torn-times-later-mtime" => {
            let before = workspace
                .set_times(file.ino, explicit(-20, 55), explicit(i64::MAX, 17))
                .unwrap();
            workspace.fsync(file.ino).unwrap();
            workspace.write(file.ino, 5, b"torn!").unwrap();
            let written = workspace.getattr(file.ino).unwrap();
            workspace.write(file.ino, 10, b"also!").unwrap();
            let want = match mode.as_str() {
                "torn-times-atime" => {
                    let mut after = workspace
                        .set_times(file.ino, explicit(-21, 99), None)
                        .unwrap();
                    after.mtime = before.mtime;
                    after
                }
                "torn-times-later-mtime" => {
                    // Reset provenance even when explicitly naming exactly the
                    // time a now-lost write happened to set.
                    let same = workspace.getattr(file.ino).unwrap().mtime;
                    workspace
                        .set_times(
                            file.ino,
                            None,
                            Some(TimeUpdate::Explicit(Timestamp::from_system_time(same))),
                        )
                        .unwrap()
                }
                _ => before,
            };
            assert_ne!(written.mtime, before.mtime);
            for (name, time) in [
                ("atime", want.atime),
                ("mtime", want.mtime),
                ("ctime", want.ctime),
            ] {
                let (s, n) = Timestamp::from_system_time(time).parts();
                fs::write(dir.join(name), format!("{s} {n}")).unwrap();
            }
        }
        _ => panic!("unexpected worker mode: {mode}"),
    }
    fs::File::create(dir.join("ready")).unwrap();
    loop {
        thread::park();
    }
}

fn traced_child(
    dir: &Path,
    mode: &str,
    syscall: &str,
    kill_at: Option<usize>,
) -> (ExitStatus, String) {
    let log = dir.join("syscalls");
    let mut trace = Command::new("strace");
    trace.args(["-f", "-y", "-qq", "-e", &format!("trace={syscall}")]);
    if let Some(ordinal) = kill_at {
        trace.args([
            "-e",
            &format!("inject={syscall}:signal=SIGKILL:when={ordinal}"),
        ]);
    }
    let status = trace
        .arg("-o")
        .arg(&log)
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "recovery_child", "--nocapture"])
        .env("WORKSPACE_CRASH_DIR", dir)
        .env("WORKSPACE_CRASH_MODE", mode)
        .current_dir(dir)
        .status()
        .expect("strace with syscall injection support");
    (status, fs::read_to_string(log).unwrap())
}

fn rotation_ordinal(log: &str) -> usize {
    let frames: Vec<_> = log
        .lines()
        .filter_map(|line| line.split_once("ftruncate("))
        .collect();
    let rotation = frames
        .iter()
        .position(|(_, arguments)| arguments.contains("/journal.sqlite-wal>, 0)"))
        .expect("checkpoint must truncate the journal WAL");
    let tracee = frames[rotation].0;
    frames[..=rotation]
        .iter()
        .filter(|(pid, _)| *pid == tracee)
        .count()
}

#[test]
#[ignore = "requires Linux strace syscall injection and ptrace access"]
fn kill_at_spool_sync_and_sqlite_wal_rotation() {
    let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let control = tempfile::tempdir().unwrap();
    let (status, log) = traced_child(control.path(), "rotate-wal", "ftruncate", None);
    assert!(status.success(), "{log}");
    let rotation = rotation_ordinal(&log);
    for (mode, syscall, ordinal, target) in [
        ("spool-sync", "fdatasync", 1, "/spool/1>"),
        (
            "rotate-wal",
            "ftruncate",
            rotation,
            "/journal.sqlite-wal>, 0)",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (status, log) = traced_child(dir.path(), mode, syscall, Some(ordinal));
        assert!(
            status.signal() == Some(SIGKILL) || status.code() == Some(137),
            "{status}: {log}"
        );
        assert!(
            log.lines()
                .any(|line| line.contains(target) && line.ends_with(" = ?")),
            "{log}"
        );
        assert!(log.contains("SIGKILL"), "{log}");
        eprintln!("{mode}: {log}");

        let store = Store::open_with(dir.path(), None, Faults::new()).unwrap();
        let workspace = store.open_workspace(ID).unwrap();
        assert_eq!(workspace.pending().unwrap(), None);
        assert_eq!(workspace.info().unwrap().version, 0);
        let file = workspace.lookup(ROOT, b"file").unwrap();
        assert_eq!(
            workspace.read(file.ino, 0, 64).unwrap(),
            b"first".as_slice()
        );
        assert_eq!(snapshot(&workspace, 1).version, 1);
    }
}

#[test]
fn create_aborted_before_metadata_can_be_retried() {
    let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let status = child_command(dir.path(), "create").status().unwrap();
    assert_eq!(status.signal(), Some(SIGABRT));
    let journal = dir
        .path()
        .join("workspaces")
        .join(ID.to_hex())
        .join("journal.sqlite");
    assert!(
        journal.is_file(),
        "creation must have reached journal initialization"
    );
    let store = Store::open_with(dir.path(), None, Faults::new()).unwrap();
    assert!(matches!(store.open_workspace(ID), Err(Error::NotFound)));
    let workspace = store.create(ID, PROFILE, origin(&store), true).unwrap();
    let initial = workspace.info().unwrap();
    assert_eq!((initial.id, initial.revision, initial.version), (ID, 0, 0));
    workspace.close_clean().unwrap();
    let reopened = store.open_workspace(ID).unwrap().info().unwrap();
    assert_eq!(reopened.origin, initial.origin);
    assert!(reopened.fence > initial.fence);
}

#[test]
fn torn_wal_tail_after_checkpoint_keeps_synced_rename() {
    let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let dir = tempfile::tempdir().unwrap();
    kill_at_ready(dir.path(), "torn-wal");
    let wal = dir
        .path()
        .join("workspaces")
        .join(ID.to_hex())
        .join("journal.sqlite-wal");
    let tail = fs::OpenOptions::new().write(true).open(wal).unwrap();
    tail.set_len(tail.metadata().unwrap().len() - 1).unwrap();
    tail.sync_all().unwrap();
    let store = Store::open_with(dir.path(), None, Faults::new()).unwrap();
    let (workspace, recovery) = store.open_workspace_reporting(ID).unwrap();
    assert_eq!(recovery.dropped_writes, 0);
    assert_eq!(workspace.info().unwrap().revision, 3);
    assert!(matches!(
        workspace.lookup(ROOT, b"file"),
        Err(Error::NotFound)
    ));
    assert!(matches!(
        workspace.lookup(ROOT, b"torn"),
        Err(Error::NotFound)
    ));
    let kept = workspace.lookup(ROOT, b"kept").unwrap();
    assert_eq!(
        workspace.read(kept.ino, 0, 64).unwrap(),
        b"first".as_slice()
    );
}

#[test]
fn kill_after_block_sync_before_build_record_preserves_both_layers() {
    let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let dir = tempfile::tempdir().unwrap();
    kill_at_ready(dir.path(), "block-sync");
    let store = Store::open_with(dir.path(), None, Faults::new()).unwrap();
    let (workspace, recovery) = store.open_workspace_reporting(ID).unwrap();
    assert_eq!(recovery.dropped_writes, 0);
    let second = recovery.resumed.expect("unfinished local cut must resume");
    assert_eq!(second.durability, DurabilityClass::LocalJournal);
    assert_eq!(second, snapshot(&workspace, 2));
    let history = workspace.committed_since(0).unwrap();
    assert_eq!(history.len(), 2);
    let first = &history[0];
    assert_eq!(&history[1], &second);
    assert_eq!(second.previous.unwrap().basis, first.tree);
    assert_eq!(
        second.origin.unwrap().basis,
        workspace.info().unwrap().origin
    );
    assert_eq!(
        workspace
            .cut(&request(2).request_id)
            .unwrap()
            .unwrap()
            .state,
        CutState::Committed
    );
    let path = TreePath::parse("file").unwrap();
    let tree = Tree::open(store.cas().clone(), PROFILE, second.tree);
    assert_eq!(tree.read(&path).unwrap(), b"cut!!".as_slice());
    for overlay in [second.origin.unwrap(), second.previous.unwrap()] {
        let basis = Tree::open(store.cas().clone(), PROFILE, overlay.basis);
        let delta = Delta::load(&**store.cas(), overlay.delta).unwrap();
        assert_eq!(basis.apply(&delta).unwrap().root(), second.tree);
    }
    let file = workspace.lookup(ROOT, b"file").unwrap();
    assert_eq!(
        workspace.read(file.ino, 0, 64).unwrap(),
        b"live!".as_slice()
    );
    let third = snapshot(&workspace, 3);
    assert_eq!(third.previous.unwrap().basis, second.tree);
    assert_eq!(
        Tree::open(store.cas().clone(), PROFILE, third.tree)
            .read(&path)
            .unwrap(),
        b"live!".as_slice()
    );
    let db = Connection::open(workspace.dir().join("journal.sqlite")).unwrap();
    for receipt in [first, &second, &third] {
        let roots = db
            .query_one_with(
                "SELECT tree, origin_delta, previous_delta FROM ws_pin WHERE name = ?1",
                (&receipt.pin,),
                |row| Ok([row.column::<Vec<u8>>(0)?, row.column(1)?, row.column(2)?]),
            )
            .unwrap();
        assert_eq!(
            roots,
            [
                receipt.tree.to_bytes(),
                receipt.origin.unwrap().delta.to_bytes(),
                receipt.previous.unwrap().delta.to_bytes(),
            ]
        );
    }
}

fn tear_extending_write(dir: &Path) {
    kill_at_ready(dir, "torn-extending-write");
    let spool = dir.join("workspaces").join(ID.to_hex()).join("spool/1");
    let tail = fs::OpenOptions::new().write(true).open(spool).unwrap();
    assert_eq!(tail.metadata().unwrap().len(), 10);
    tail.set_len(9).unwrap();
    tail.sync_all().unwrap();
}

#[test]
fn torn_extending_write_does_not_leave_phantom_eof() {
    let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let dir = tempfile::tempdir().unwrap();
    tear_extending_write(dir.path());
    let store = Store::open_with(dir.path(), None, Faults::new()).unwrap();
    let (workspace, recovery) = store.open_workspace_reporting(ID).unwrap();
    assert_eq!(recovery.dropped_writes, 1);
    let file = workspace.lookup(ROOT, b"file").unwrap();
    assert_eq!(
        workspace.read(file.ino, 0, 64).unwrap(),
        b"first".as_slice()
    );
}

#[test]
fn torn_portable_writes_keep_the_times_of_surviving_edits() {
    let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    for mode in ["torn-times", "torn-times-atime", "torn-times-later-mtime"] {
        let dir = tempfile::tempdir().unwrap();
        kill_at_ready(dir.path(), mode);
        let spool = dir
            .path()
            .join("workspaces")
            .join(ID.to_hex())
            .join("spool/1");
        let tail = fs::OpenOptions::new().write(true).open(spool).unwrap();
        assert_eq!(tail.metadata().unwrap().len(), 15);
        // First lose only the second append. Reopening does not fsync the
        // remaining extent; a second unclean reopen may need to undo it too.
        tail.set_len(10).unwrap();
        tail.sync_all().unwrap();
        let store = Store::open(dir.path(), None).unwrap();
        let (workspace, recovery) = store.open_workspace_reporting(ID).unwrap();
        assert_eq!(recovery.dropped_writes, 1);
        assert_eq!(workspace.lookup(ROOT, b"file").unwrap().size, 10);
        drop(workspace);
        tail.set_len(5).unwrap();
        tail.sync_all().unwrap();
        let (workspace, recovery) = store.open_workspace_reporting(ID).unwrap();
        assert_eq!(recovery.dropped_writes, 1);
        let found = workspace.lookup(ROOT, b"file").unwrap();
        assert_eq!(found.size, 5);
        assert_eq!(workspace.read(found.ino, 0, 20).unwrap().as_ref(), b"first");
        let check = |name: &str, time: Timestamp| {
            let (s, n) = time.parts();
            assert_eq!(
                fs::read_to_string(dir.path().join(name)).unwrap(),
                format!("{s} {n}"),
                "{mode} {name}"
            );
        };
        check("atime", Timestamp::from_system_time(found.atime));
        check("mtime", Timestamp::from_system_time(found.mtime));
        check("ctime", Timestamp::from_system_time(found.ctime));
        let cut = snapshot(&workspace, 9);
        let tree = Tree::open(store.cas().clone(), Profile::TIMESTAMPS, cut.tree);
        let (_, times) = tree
            .lookup_with_times(&TreePath::parse("file").unwrap())
            .unwrap()
            .unwrap();
        check("atime", times.atime);
        check("mtime", times.mtime);
        check("ctime", times.ctime);
    }
}

#[test]
fn interrupted_eof_repair_retries_the_torn_write() {
    let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let dir = tempfile::tempdir().unwrap();
    tear_extending_write(dir.path());
    let journal = dir
        .path()
        .join("workspaces")
        .join(ID.to_hex())
        .join("journal.sqlite");
    let db = Connection::open(journal).unwrap();
    db.execute_batch(
        "CREATE TRIGGER interrupt_eof_repair BEFORE INSERT ON ws_node
         WHEN NEW.name = CAST('file' AS BLOB) AND NEW.size = 5
         BEGIN SELECT RAISE(ABORT, 'interrupted EOF repair'); END;",
    )
    .unwrap();
    let store = Store::open_with(dir.path(), None, Faults::new()).unwrap();
    let error = store
        .open_workspace_reporting(ID)
        .err()
        .expect("EOF repair must fail");
    assert!(
        matches!(&error, Error::Journal { source }
            if source.code().primary() == covalence_lib_sqlite::ResultCode::CONSTRAINT),
        "{error}"
    );

    db.execute_batch("DROP TRIGGER interrupt_eof_repair")
        .unwrap();
    let (workspace, recovery) = store.open_workspace_reporting(ID).unwrap();
    let file = workspace.lookup(ROOT, b"file").unwrap();
    let bytes = workspace.read(file.ino, 0, 64).unwrap();
    assert_eq!(
        (recovery.dropped_writes, bytes.as_ref()),
        (1, b"first".as_slice())
    );
}
