//! Adversarial checks of cut recovery, finalization races and pin retention.

use std::{
    path::Path as FsPath,
    sync::{Arc, Barrier},
    thread,
};

use covalence_cas_sqlite::SqliteCas;
use covalence_cas_vfs::{Delta, Path, Profile, Tree};
use covalence_cas_workspace::{
    Basis, Commit, CutState, Durability, Error, Ino, Kind, Outcome, ROOT, Receipt, SnapshotRequest,
    Store, Workspace, WorkspaceId,
};
use covalence_lib_sqlite::{Connection, rusqlite::OpenFlags};

const ID: WorkspaceId = WorkspaceId([1; 16]);
const PROFILE: Profile = Profile::CANDIDATE;

fn workspace(dir: &FsPath) -> (Store, Workspace) {
    let store = Store::open(dir, None).unwrap();
    let origin = Tree::empty(store.cas().clone(), PROFILE).unwrap().root();
    let workspace = store.create(ID, PROFILE, origin, true).unwrap();
    (store, workspace)
}

fn request(id: u8, durability: Durability) -> SnapshotRequest {
    SnapshotRequest {
        request_id: [id; 16],
        basis: Basis::Both,
        durability,
    }
}

fn put(workspace: &Workspace, name: &[u8], bytes: &[u8]) -> Ino {
    let file = workspace
        .create(ROOT, name, Kind::File { executable: false }, None, None)
        .unwrap();
    workspace.write(file.ino, 0, bytes).unwrap();
    file.ino
}

fn committed(workspace: &Workspace, request: SnapshotRequest) -> Receipt {
    let Outcome::Committed(receipt) = workspace.snapshot(request).unwrap() else {
        panic!("local snapshot did not commit");
    };
    receipt
}

#[test]
fn successor_unlink_and_recreate_do_not_collect_pending_cut() {
    let dir = tempfile::tempdir().unwrap();
    let hosted = request(2, Durability::Hosted);
    let local = request(3, Durability::Local);
    let path = Path::parse("file").unwrap();
    let (store, workspace) = workspace(dir.path());
    let original = put(&workspace, b"file", b"frozen");
    let cut = workspace.capture(hosted).unwrap();
    assert_eq!(cut.state, CutState::Captured);
    assert_eq!(cut.revision, workspace.info().unwrap().revision);
    assert_eq!(cut.next_layer, cut.frozen_layer + 1);

    workspace.unlink(ROOT, b"file", false).unwrap();
    let replacement = put(&workspace, b"file", b"successor");
    assert_ne!(original, replacement);
    let successor_ops = workspace.ops(cut.revision).unwrap();
    assert_eq!(successor_ops.len(), 3);
    for (index, op) in successor_ops.iter().enumerate() {
        assert_eq!(op.revision, cut.revision + index as u64 + 1);
        assert_eq!(op.layer, cut.next_layer);
    }
    drop(workspace);
    drop(store);

    let store = Store::open(dir.path(), None).unwrap();
    let workspace = store.open_workspace(ID).unwrap();
    assert_eq!(workspace.pending().unwrap(), Some(cut.clone()));
    assert_eq!(workspace.info().unwrap().version, 0);
    assert_eq!(workspace.lookup(ROOT, b"file").unwrap().ino, replacement);
    let first = workspace
        .commit(
            &hosted.request_id,
            Commit::Hosted {
                pin: "hosted-first".into(),
                version: 1,
            },
        )
        .unwrap();
    assert_eq!(first.cut, cut.revision);
    let second = committed(&workspace, local);
    assert_eq!(second.cut, cut.revision + 3);
    drop(workspace);
    drop(store);

    let cas = Arc::new(SqliteCas::open(dir.path().join("blocks.sqlite")).unwrap());
    let previous = Tree::open(cas.clone(), PROFILE, first.tree);
    let result = Tree::open(cas.clone(), PROFILE, second.tree);
    assert_eq!(previous.read(&path).unwrap(), "frozen");
    assert_eq!(result.read(&path).unwrap(), "successor");
    let overlay = second.previous.unwrap();
    assert_eq!(overlay.basis, first.tree);
    let delta = Delta::load(&*cas, overlay.delta).unwrap();
    assert_eq!(previous.apply(&delta).unwrap().root(), result.root());
}

#[test]
fn competing_hosted_finalizations_have_one_replay_identity() {
    let dir = tempfile::tempdir().unwrap();
    let (store, workspace) = workspace(dir.path());
    let hosted = request(2, Durability::Hosted);
    let local = request(3, Durability::Local);
    let cut = workspace.capture(hosted).unwrap();
    for wrong in [
        SnapshotRequest {
            basis: Basis::Origin,
            ..hosted
        },
        SnapshotRequest {
            durability: Durability::Local,
            ..hosted
        },
    ] {
        assert!(matches!(
            workspace.snapshot(wrong),
            Err(Error::RequestMismatch { request }) if request == hosted.request_id
        ));
    }
    assert_eq!(workspace.pending().unwrap(), Some(cut));

    let commits = ["pin-a", "pin-b"].map(|pin| Commit::Hosted {
        pin: pin.into(),
        version: 1,
    });
    let start = Barrier::new(commits.len());
    let results = thread::scope(|scope| {
        commits
            .each_ref()
            .map(|commit| {
                let start = &start;
                let workspace = &workspace;
                scope.spawn(move || {
                    start.wait();
                    workspace.commit(&hosted.request_id, commit.clone())
                })
            })
            .map(|handle| handle.join().unwrap())
    });
    let (receipt, winner, loser) = match results {
        [Ok(receipt), Err(Error::RequestMismatch { request })] if request == hosted.request_id => {
            (receipt, &commits[0], &commits[1])
        }
        [Err(Error::RequestMismatch { request }), Ok(receipt)] if request == hosted.request_id => {
            (receipt, &commits[1], &commits[0])
        }
        other => panic!("expected one commit and one mismatch, got {other:?}"),
    };
    put(&workspace, b"later", b"second cut");
    let later = committed(&workspace, local);
    assert_eq!(later.version, 2);
    drop(workspace);
    drop(store);

    let store = Store::open(dir.path(), None).unwrap();
    let workspace = store.open_workspace(ID).unwrap();
    assert_eq!(
        workspace
            .commit(&hosted.request_id, winner.clone())
            .unwrap(),
        receipt
    );
    assert!(matches!(
        workspace.commit(&hosted.request_id, loser.clone()),
        Err(Error::RequestMismatch { request }) if request == hosted.request_id
    ));
    assert_eq!(
        workspace.snapshot(hosted).unwrap(),
        Outcome::Committed(receipt.clone())
    );
    assert_eq!(workspace.committed_since(0).unwrap(), [receipt, later]);
}

#[test]
fn hosted_finalize_cannot_replace_existing_local_pin() {
    let dir = tempfile::tempdir().unwrap();
    let (_store, workspace) = workspace(dir.path());
    let local = committed(&workspace, request(2, Durability::Local));
    let journal = Connection::open_with_flags(
        workspace.dir().join("journal.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let pinned = || {
        journal
            .query_row(
                "SELECT tree, version FROM ws_pin WHERE name = ?1",
                [&local.pin],
                |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?)),
            )
            .unwrap()
    };
    let expected = (local.tree.to_bytes(), i64::try_from(local.version).unwrap());
    assert_eq!(pinned(), expected);

    put(&workspace, b"later", b"different root");
    let hosted = request(3, Durability::Hosted);
    workspace.capture(hosted).unwrap();
    let outcome = workspace.commit(
        &hosted.request_id,
        Commit::Hosted {
            pin: local.pin.clone(),
            version: local.version + 1,
        },
    );
    assert_eq!(
        workspace.commit(&local.request_id, Commit::Local).unwrap(),
        local
    );
    assert_eq!(
        pinned(),
        expected,
        "an acknowledged local pin must keep its root after hosted finalization: {outcome:?}"
    );
}
