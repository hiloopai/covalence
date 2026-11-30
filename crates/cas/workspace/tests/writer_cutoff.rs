use std::{env, path::Path, process::Command};

use covalence_cas_vfs::{Profile, Tree};
use covalence_cas_workspace::{
    Basis, Durability, Error, Kind, ROOT, SnapshotRequest, Store, Workspace, WorkspaceId,
    fault::{Action, Faults},
};

const ID: WorkspaceId = WorkspaceId([25; 16]);
const CLOSE: [u8; 16] = [32; 16];

fn run_isolated(test: &str, check: impl FnOnce()) {
    const ISOLATED_TEST: &str = "COVALENCE_CUTOFF_ISOLATED_TEST";
    if env::var(ISOLATED_TEST).ok().as_deref() == Some(test) {
        check();
        return;
    }
    // A sibling spawn can retain a CLOEXEC flock until exec. Open the fixture
    // in a process where no sibling test can inherit its lock.
    let output = Command::new(env::current_exe().unwrap())
        .args(["--exact", test])
        .env(ISOLATED_TEST, test)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{test} failed in isolation ({}):\n{}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn create(dir: &Path, faults: Faults) -> (Store, Workspace, u64) {
    let store = Store::open_with(dir, None, faults).unwrap();
    let root = Tree::empty(store.cas().clone(), Profile::TIMESTAMPS_32K)
        .unwrap()
        .root();
    let work = store
        .create(ID, Profile::TIMESTAMPS_32K, root, true)
        .unwrap();
    let file = work
        .create(
            ROOT,
            b"f",
            Kind::File { executable: false },
            None,
            Some(true),
        )
        .unwrap();
    work.write(file.ino, 0, b"last edit").unwrap();
    (store, work, file.ino)
}

#[test]
fn cutoff_drains_journal_edits_and_rejects_stale_handles() {
    run_isolated(
        "cutoff_drains_journal_edits_and_rejects_stale_handles",
        check_stale_handles,
    );
}

fn check_stale_handles() {
    let dir = tempfile::tempdir().unwrap();
    let (store, work, ino) = create(dir.path(), Faults::new());
    let stale = work.clone();
    let mut probe = work.fence_probe().unwrap();
    let before = work.info().unwrap();
    let cut = work.retire_writer(CLOSE).unwrap();
    assert_eq!(cut.workspace, ID);
    assert_eq!(cut.fence, before.fence);
    assert_eq!(cut.revision, before.revision);
    assert!(matches!(probe(), Err(Error::Fenced { .. })));
    assert!(matches!(
        stale.write(ino, 0, b"x"),
        Err(Error::Fenced { .. })
    ));
    assert!(matches!(stale.open(ino, true), Err(Error::Fenced { .. })));
    assert_eq!(stale.read(ino, 0, 9).unwrap().as_ref(), b"last edit");
    assert_eq!(work.retire_writer(CLOSE).unwrap(), cut);
    assert!(matches!(
        store.replay_writer_cutoff(ID, CLOSE),
        Err(Error::Locked)
    ));
    drop((work, stale));
    assert!(matches!(
        store.open_workspace(ID),
        Err(Error::Fenced { .. })
    ));
    assert_eq!(store.replay_writer_cutoff(ID, CLOSE).unwrap(), Some(cut));
    assert!(matches!(
        store.replay_writer_cutoff(ID, [9; 16]),
        Err(Error::RequestMismatch { .. })
    ));
}

#[test]
fn pending_snapshot_must_be_reconciled_before_cutoff() {
    let dir = tempfile::tempdir().unwrap();
    let (_, work, _) = create(dir.path(), Faults::new());
    let request = SnapshotRequest {
        request_id: [5; 16],
        basis: Basis::Both,
        durability: Durability::Hosted,
    };
    work.capture(request).unwrap();
    assert!(
        matches!(work.retire_writer(CLOSE), Err(Error::Busy { pending }) if pending == request.request_id)
    );
}

#[test]
fn sync_failure_keeps_current_writer_closed_until_retry() {
    let dir = tempfile::tempdir().unwrap();
    let faults = Faults::new();
    faults.set("writer_cutoff.synced", Action::Fail);
    let (_, work, ino) = create(dir.path(), faults);
    assert!(matches!(
        work.retire_writer(CLOSE),
        Err(Error::Injected { .. })
    ));
    assert!(matches!(
        work.write(ino, 0, b"x"),
        Err(Error::Fenced { .. })
    ));
    assert!(!work.info().unwrap().writable);
    assert_eq!(work.retire_writer(CLOSE).unwrap().revision, 2);
}

#[test]
fn cutoff_captures_a_write_that_already_entered_the_journal() {
    use std::{
        fs, thread,
        time::{Duration, Instant},
    };

    let dir = tempfile::tempdir().unwrap();
    let (_, work, ino) = create(dir.path(), Faults::new());
    let spool = work.dir().join("spool");
    let spool_len = || {
        fs::read_dir(&spool)
            .unwrap()
            .map(|file| file.unwrap().metadata().unwrap().len())
            .sum::<u64>()
    };
    let before = spool_len();
    let db = covalence_lib_sqlite::Connection::open(work.dir().join("journal.sqlite")).unwrap();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    thread::scope(|scope| {
        let write = scope.spawn(|| work.write(ino, 0, b"racing edit"));
        let deadline = Instant::now() + Duration::from_secs(3);
        // The write holds the workspace lock once its append is visible.
        // The external transaction keeps it from committing until we let go.
        while spool_len() == before && Instant::now() < deadline {
            thread::yield_now();
        }
        let appended = spool_len() > before;
        let cutoff = scope.spawn(|| work.retire_writer(CLOSE));
        db.execute_batch("ROLLBACK").unwrap();
        assert!(appended);
        assert_eq!(write.join().unwrap().unwrap(), 11);
        assert_eq!(cutoff.join().unwrap().unwrap().revision, 3);
    });
}

#[test]
fn cutoff_crash_child() {
    let Some(dir) = env::var_os("COVALENCE_CUTOFF_CRASH_DIR") else {
        return;
    };
    let faults = Faults::new();
    let point = env::var("COVALENCE_CUTOFF_CRASH_POINT").unwrap();
    faults.set(&point, Action::Abort);
    let (_, work, _) = create(Path::new(&dir), faults);
    work.retire_writer(CLOSE).unwrap();
    panic!("fault did not abort the process");
}

#[cfg(unix)]
#[test]
fn crash_on_either_side_of_retirement_commit() {
    run_isolated(
        "crash_on_either_side_of_retirement_commit",
        check_crash_recovery,
    );
}

#[cfg(unix)]
fn check_crash_recovery() {
    use std::os::unix::process::ExitStatusExt as _;
    for (point, recorded) in [
        ("writer_cutoff.synced", false),
        ("writer_cutoff.recorded", true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let status = Command::new(env::current_exe().unwrap())
            .args(["--exact", "cutoff_crash_child"])
            .env("COVALENCE_CUTOFF_CRASH_DIR", dir.path())
            .env("COVALENCE_CUTOFF_CRASH_POINT", point)
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert_eq!(status.signal(), Some(6));
        let store = Store::open_with(dir.path(), None, Faults::new()).unwrap();
        let cut = store.replay_writer_cutoff(ID, CLOSE).unwrap();
        if recorded {
            assert_eq!(cut.unwrap().revision, 2);
            assert!(matches!(
                store.open_workspace(ID),
                Err(Error::Fenced { .. })
            ));
        } else {
            assert!(cut.is_none());
            let work = store.open_workspace(ID).unwrap();
            let ino = work.lookup(ROOT, b"f").unwrap().ino;
            assert_eq!(work.read(ino, 0, 9).unwrap().as_ref(), b"last edit");
            assert_eq!(work.retire_writer(CLOSE).unwrap().revision, 2);
        }
    }
}
