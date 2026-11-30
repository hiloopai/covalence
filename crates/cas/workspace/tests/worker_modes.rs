mod common;

use covalence_cas_vfs::{Delta, Path, Profile, Tree, closure};
use covalence_cas_workspace::{
    Basis, Commit, Durability, Kind, ROOT, SnapshotRequest, Store, WorkspaceId,
};

#[test]
fn directory_chmod_across_a_cut_includes_the_root_and_rebinds_from_its_subtree() {
    let tmp = tempfile::tempdir().unwrap();
    let state = Store::open(tmp.path(), None).unwrap();
    let p = Profile::WORKER;
    let origin = Tree::empty(state.cas().clone(), p).unwrap().root();
    let ws = state.create(WorkspaceId([1; 16]), p, origin, true).unwrap();
    let dir = ws
        .create_with_mode(ROOT, b"d", Kind::Directory, None, None, Some(0o710))
        .unwrap();
    let chmod = |ino, mode| {
        ws.setattr_with_mode(ino, None, Some(mode), None, None)
            .unwrap()
    };
    chmod(ROOT, 0o751);
    let req = SnapshotRequest {
        request_id: [1; 16],
        durability: Durability::Local,
        basis: Basis::Both,
    };
    ws.capture(req).unwrap();
    chmod(ROOT, 0o701);
    chmod(dir.ino, 0o050);
    ws.build(&req.request_id).unwrap();
    let first = ws.commit(&req.request_id, Commit::Local).unwrap();
    let next = common::snapshot_both(&ws, 2);
    let before = Tree::open(state.cas().clone(), p, first.tree);
    assert_eq!(before.directory_metadata().unwrap().mode, Some(0o751));
    assert_eq!(
        before
            .subtree(&Path::parse("d").unwrap())
            .unwrap()
            .directory_metadata()
            .unwrap()
            .mode,
        Some(0o710)
    );

    let replica = tempfile::tempdir().unwrap();
    let target = Store::open(replica.path(), None).unwrap();
    closure::copy(&**state.cas(), &**target.cas(), [first.tree]).unwrap();
    let cid = next.previous.unwrap().delta;
    closure::delta_transfer(&**state.cas(), &**target.cas(), cid).unwrap();
    let after = Tree::open(target.cas().clone(), p, first.tree)
        .apply(&Delta::load(&**target.cas(), cid).unwrap())
        .unwrap();
    assert_eq!(after.root(), next.tree);
    let fresh = target
        .create(WorkspaceId([2; 16]), p, after.root(), true)
        .unwrap();
    assert_eq!(fresh.getattr(ROOT).unwrap().mode, Some(0o701));
    assert_eq!(fresh.lookup(ROOT, b"d").unwrap().mode, Some(0o050));
}
