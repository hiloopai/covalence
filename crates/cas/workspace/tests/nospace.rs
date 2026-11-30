//! A full disk fails an edit or a snapshot step with ENOSPC, records
//! nothing, and leaves a retry to succeed once space is back. Torn spool
//! writes that no fsync covered are dropped on recovery.

use std::{fs, os::unix::fs::symlink};

use covalence_cas_vfs::{Path, Profile, Tree};
use covalence_cas_workspace::{
    Basis, CutState, Durability, Error, Kind, Outcome, ROOT, Receipt, SnapshotRequest, Store,
    Workspace, WorkspaceId,
    fault::{Action, Faults},
};

const ID: WorkspaceId = WorkspaceId([3; 16]);

fn setup(dir: &std::path::Path, faults: Faults) -> (Store, Workspace) {
    let store = Store::open_with(dir, None, faults).unwrap();
    let origin = Tree::empty(store.cas().clone(), Profile::CANDIDATE)
        .unwrap()
        .write(&Path::parse("base.txt").unwrap(), b"base\n", false)
        .unwrap()
        .root();
    let workspace = store.create(ID, Profile::CANDIDATE, origin, true).unwrap();
    (store, workspace)
}

fn snapshot(workspace: &Workspace, id: u8) -> Result<Receipt, Error> {
    match workspace.snapshot(SnapshotRequest {
        request_id: [id; 16],
        basis: Basis::Both,
        durability: Durability::Local,
    })? {
        Outcome::Committed(receipt) => Ok(receipt),
        Outcome::Pending(cut) => panic!("pending {cut:?}"),
    }
}

fn read(store: &Store, receipt: &Receipt, path: &str) -> Vec<u8> {
    Tree::open(store.cas().clone(), Profile::CANDIDATE, receipt.tree)
        .read(&Path::parse(path).unwrap())
        .unwrap()
        .to_vec()
}

/// A real ENOSPC from the kernel: the active spool file is `/dev/full`.
#[test]
fn a_full_spool_fails_the_write_and_records_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (store, workspace) = setup(dir.path(), Faults::new());
    let file = workspace
        .create(
            ROOT,
            b"f",
            Kind::File { executable: false },
            None,
            Some(true),
        )
        .unwrap();
    workspace.write(file.ino, 0, b"kept").unwrap();
    let revision = workspace.info().unwrap().revision;
    // The workspace's first layer is 1; point its spool at /dev/full.
    let spool = workspace.dir().join("spool");
    let layer = spool.join("1");
    let saved = spool.join("1.saved");
    // Close cleanly, so recovery does not check the synced write against
    // the swapped file, then swap the file.
    workspace.close_clean().unwrap();
    fs::rename(&layer, &saved).unwrap();
    symlink("/dev/full", &layer).unwrap();
    let workspace = store.open_workspace(ID).unwrap();
    let error = workspace.write(file.ino, 0, b"lost").unwrap_err();
    assert_eq!(error.errno(), 28, "{error}");
    assert!(error.is_no_space());
    assert_eq!(workspace.info().unwrap().revision, revision);
    // Space comes back: the same write succeeds.
    drop(workspace);
    fs::remove_file(&layer).unwrap();
    fs::rename(&saved, &layer).unwrap();
    let workspace = store.open_workspace(ID).unwrap();
    assert_eq!(&workspace.read(file.ino, 0, 16).unwrap()[..], b"kept");
    workspace.write(file.ino, 0, b"done").unwrap();
    let receipt = snapshot(&workspace, 1).unwrap();
    assert_eq!(read(&store, &receipt, "f"), b"done");
}

/// The journal is full: the edit fails with ENOSPC and rolls back.
#[test]
fn a_full_journal_fails_the_edit_and_records_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let faults = Faults::new();
    let (store, workspace) = setup(dir.path(), faults.clone());
    let file = workspace
        .create(ROOT, b"f", Kind::File { executable: false }, None, None)
        .unwrap();
    workspace.write(file.ino, 0, b"one").unwrap();
    let revision = workspace.info().unwrap().revision;
    faults.set("journal.edit", Action::NoSpace);
    for attempt in [
        workspace.write(file.ino, 0, b"two").map(|_| ()),
        workspace.rename(ROOT, b"f", ROOT, b"g", false),
        workspace
            .create(ROOT, b"h", Kind::Directory, None, None)
            .map(|_| ()),
        workspace.setattr(file.ino, Some(0), None).map(|_| ()),
    ] {
        assert_eq!(attempt.unwrap_err().errno(), 28);
    }
    assert_eq!(workspace.info().unwrap().revision, revision);
    assert_eq!(&workspace.read(file.ino, 0, 8).unwrap()[..], b"one");
    assert!(matches!(workspace.lookup(ROOT, b"h"), Err(Error::NotFound)));
    faults.clear("journal.edit");
    workspace.write(file.ino, 0, b"two").unwrap();
    let receipt = snapshot(&workspace, 1).unwrap();
    assert_eq!(read(&store, &receipt, "f"), b"two");
}

/// The disk fills while a cut is taken: nothing is recorded and the edits
/// stay in the active layer for the retry.
#[test]
fn a_full_disk_at_the_cut_records_no_cut() {
    let dir = tempfile::tempdir().unwrap();
    let faults = Faults::new();
    let (store, workspace) = setup(dir.path(), faults.clone());
    let file = workspace
        .create(ROOT, b"f", Kind::File { executable: false }, None, None)
        .unwrap();
    workspace.write(file.ino, 0, b"before").unwrap();
    faults.set("cut.synced", Action::NoSpace);
    assert!(snapshot(&workspace, 1).unwrap_err().is_no_space());
    assert_eq!(workspace.pending().unwrap(), None);
    assert_eq!(workspace.cut(&[1; 16]).unwrap(), None);
    faults.clear("cut.synced");
    let receipt = snapshot(&workspace, 1).unwrap();
    assert_eq!(read(&store, &receipt, "f"), b"before");
}

/// The disk fills while the tree is built: the cut stays captured, edits go
/// to the successor, other requests wait, and the retry finishes the same
/// cut.
#[test]
fn a_full_disk_during_the_build_leaves_a_retryable_cut() {
    let dir = tempfile::tempdir().unwrap();
    let faults = Faults::new();
    let (store, workspace) = setup(dir.path(), faults.clone());
    let file = workspace
        .create(ROOT, b"f", Kind::File { executable: false }, None, None)
        .unwrap();
    workspace.write(file.ino, 0, b"in the cut").unwrap();
    faults.set("build.stored", Action::NoSpace);
    assert!(snapshot(&workspace, 1).unwrap_err().is_no_space());
    let cut = workspace.pending().unwrap().unwrap();
    assert_eq!(cut.state, CutState::Captured);
    assert_eq!(cut.previous_version, 0);
    workspace.write(file.ino, 0, b"after the cut").unwrap();
    assert!(matches!(
        snapshot(&workspace, 2),
        Err(Error::Busy { pending }) if pending == [1; 16]
    ));
    assert!(snapshot(&workspace, 1).unwrap_err().is_no_space());
    faults.clear("build.stored");
    let receipt = snapshot(&workspace, 1).unwrap();
    assert_eq!(receipt.cut, cut.revision);
    assert_eq!(read(&store, &receipt, "f"), b"in the cut");
    assert_eq!(
        &workspace.read(file.ino, 0, 64).unwrap()[..],
        b"after the cut"
    );
    let next = snapshot(&workspace, 2).unwrap();
    assert_eq!(read(&store, &next, "f"), b"after the cut");
}

/// A write whose spool bytes did not reach the disk before a crash, and
/// that no fsync covered, is dropped when the workspace reopens; synced
/// writes are kept.
#[test]
fn torn_unsynced_writes_are_dropped_on_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let (store, workspace) = setup(dir.path(), Faults::new());
    let file = workspace
        .create(ROOT, b"f", Kind::File { executable: false }, None, None)
        .unwrap();
    workspace.write(file.ino, 0, b"synced bytes").unwrap();
    workspace.fsync(file.ino).unwrap();
    workspace.write(file.ino, 0, b"TORN").unwrap();
    // Crash: no clean close. Tear the last write's bytes in the spool.
    let spool = workspace.dir().join("spool").join("1");
    drop(workspace);
    let mut bytes = fs::read(&spool).unwrap();
    let len = bytes.len();
    bytes[len - 4..].copy_from_slice(b"\0\0\0\0");
    fs::write(&spool, &bytes).unwrap();
    let (workspace, recovery) = store.open_workspace_reporting(ID).unwrap();
    assert_eq!(recovery.dropped_writes, 1);
    assert_eq!(
        &workspace.read(file.ino, 0, 64).unwrap()[..],
        b"synced bytes"
    );
    // A clean close skips the check on the next open.
    workspace.write(file.ino, 0, b"clean").unwrap();
    workspace.close_clean().unwrap();
    let (workspace, recovery) = store.open_workspace_reporting(ID).unwrap();
    assert_eq!(recovery.dropped_writes, 0);
    assert_eq!(
        &workspace.read(file.ino, 0, 64).unwrap()[..],
        b"cleand bytes"
    );
}
