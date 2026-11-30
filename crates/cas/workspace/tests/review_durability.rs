use std::fs::{self, File};
use std::io::{ErrorKind, Write};

use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::Cas;
use covalence_cas_vfs::{Path, Profile, Tree};
use covalence_cas_workspace::{
    Basis, CutState, Durability, Outcome, ROOT, SnapshotRequest, Store, WorkspaceId,
};

const ID: WorkspaceId = WorkspaceId([53; 16]);
const REQUEST: SnapshotRequest = SnapshotRequest {
    request_id: [53; 16],
    basis: Basis::Both,
    durability: Durability::Local,
};

#[test]
fn local_receipt_restores_when_the_upstream_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let upstream = MemoryCas::default().into_dyn();
    let edited = Path::parse("edited").unwrap();
    let untouched = Path::parse("untouched").unwrap();
    let origin = Tree::empty(upstream.clone(), Profile::CANDIDATE)
        .unwrap()
        .write(&edited, b"old", false)
        .unwrap()
        .write(&untouched, b"upstream-only payload", false)
        .unwrap()
        .root();
    let store = Store::open(dir.path(), Some(upstream)).unwrap();
    let workspace = store.create(ID, Profile::CANDIDATE, origin, true).unwrap();
    let file = workspace.lookup(ROOT, b"edited").unwrap();
    workspace.write(file.ino, 0, b"new").unwrap();
    let Outcome::Committed(receipt) = workspace.snapshot(REQUEST).unwrap() else {
        panic!("local snapshot did not commit");
    };
    let layered = Tree::open(store.cas().clone(), receipt.profile, receipt.tree);
    assert_eq!(
        &layered.read(&untouched).unwrap()[..],
        b"upstream-only payload"
    );
    drop(layered);
    drop(workspace);
    drop(store);

    let offline = Store::open(dir.path(), None).unwrap();
    let restored = Tree::open(offline.cas().clone(), receipt.profile, receipt.tree);
    assert_eq!(&restored.read(&edited).unwrap()[..], b"new");
    assert_eq!(
        &restored.read(&untouched).expect("local receipt closure")[..],
        b"upstream-only payload"
    );
    restored.verify().unwrap();
}

#[test]
#[ignore = "requires WORKSPACE_ENOSPC_DIR on a private 16 MiB tmpfs; also checks the known build error mapping regression"]
fn disk_full_keeps_the_cut_retryable_and_reports_enospc() {
    let mount = std::env::var_os("WORKSPACE_ENOSPC_DIR").expect("private 16 MiB tmpfs path");
    let dir = tempfile::tempdir_in(mount).unwrap();
    let store = Store::open(dir.path(), None).unwrap();
    let path = Path::parse("file").unwrap();
    let origin = Tree::empty(store.cas().clone(), Profile::CANDIDATE)
        .unwrap()
        .write(&path, b"old", false)
        .unwrap()
        .root();
    let workspace = store.create(ID, Profile::CANDIDATE, origin, true).unwrap();
    let file = workspace.lookup(ROOT, b"file").unwrap();
    let payload = vec![0x57; 1 << 20];
    assert_eq!(workspace.write(file.ino, 0, &payload).unwrap(), 1 << 20);
    let cut = workspace.capture(REQUEST).unwrap();

    let filler_path = dir.path().join("filler");
    let mut filler = File::create(&filler_path).unwrap();
    let page = [0x18; 4096];
    let full = (0..8192).find_map(|_| filler.write_all(&page).err());
    assert_eq!(
        full.expect("bounded tmpfs must fill").kind(),
        ErrorKind::StorageFull
    );
    let revision = workspace.info().unwrap().revision;
    let spool_error = workspace.write(file.ino, 1 << 20, &page).unwrap_err();
    assert!(spool_error.is_no_space(), "spool error: {spool_error}");
    assert_eq!(workspace.info().unwrap().revision, revision);
    let build_error = workspace.build(&REQUEST.request_id).unwrap_err();
    assert_eq!(
        workspace.pending().unwrap().unwrap().state,
        CutState::Captured
    );
    assert_eq!(workspace.info().unwrap().version, 0);
    eprintln!(
        "build on an actually full filesystem: {build_error} (errno {})",
        build_error.errno()
    );

    drop(filler);
    fs::remove_file(filler_path).unwrap();
    drop(workspace);
    let reopened = store.open_workspace(ID).unwrap();
    let Outcome::Committed(receipt) = reopened.snapshot(REQUEST).unwrap() else {
        panic!("recovered cut did not commit");
    };
    assert_eq!(receipt.cut, cut.revision);
    assert_eq!(receipt.version, 1);
    let restored = Tree::open(store.cas().clone(), receipt.profile, receipt.tree);
    assert_eq!(restored.read(&path).unwrap(), payload);
    assert!(build_error.is_no_space(), "expected ENOSPC: {build_error}");
}
