//! Several workspaces on one store: forks of a snapshot, and concurrent
//! editors of one origin, each with its own cursor.

use std::thread;

use covalence_cas_vfs::{Path, Profile, Tree};
use covalence_cas_workspace::{
    Basis, Durability, Error, Kind, Outcome, ROOT, Receipt, SnapshotRequest, Store, Workspace,
    WorkspaceId,
};

fn snapshot(workspace: &Workspace, id: u8) -> Receipt {
    match workspace
        .snapshot(SnapshotRequest {
            request_id: [id; 16],
            basis: Basis::Both,
            durability: Durability::Local,
        })
        .unwrap()
    {
        Outcome::Committed(receipt) => receipt,
        Outcome::Pending(cut) => panic!("pending {cut:?}"),
    }
}

fn origin(store: &Store) -> Tree {
    Tree::empty(store.cas().clone(), Profile::CANDIDATE)
        .unwrap()
        .write(&Path::parse("shared.txt").unwrap(), b"shared\n", false)
        .unwrap()
}

/// A fork starts its own cursor at the snapshot it forks; the same request
/// finds the same workspace, and the same request for another tree fails.
#[test]
fn a_fork_starts_its_own_cursor_and_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), None).unwrap();
    let parent = store
        .create(
            WorkspaceId::from_u64(1),
            Profile::CANDIDATE,
            origin(&store).root(),
            true,
        )
        .unwrap();
    let file = parent
        .create(
            ROOT,
            b"parent.txt",
            Kind::File { executable: false },
            None,
            None,
        )
        .unwrap();
    parent.write(file.ino, 0, b"from the parent\n").unwrap();
    let first = snapshot(&parent, 1);
    let id = store
        .fork([0xf0; 16], first.tree, Profile::CANDIDATE, true)
        .unwrap();
    assert_eq!(
        store
            .fork([0xf0; 16], first.tree, Profile::CANDIDATE, true)
            .unwrap(),
        id
    );
    assert!(matches!(
        store.fork([0xf0; 16], origin(&store).root(), Profile::CANDIDATE, true),
        Err(Error::RequestMismatch { .. })
    ));
    let child = store.open_workspace(id).unwrap();
    let info = child.info().unwrap();
    assert_eq!(
        (info.origin, info.previous, info.version),
        (first.tree, first.tree, 0)
    );
    // The fork reads the parent's snapshot, and edits independently.
    let attr = child.lookup(ROOT, b"parent.txt").unwrap();
    assert_eq!(
        &child.read(attr.ino, 0, 64).unwrap()[..],
        b"from the parent\n"
    );
    child.write(attr.ino, 0, b"FROM").unwrap();
    parent.write(file.ino, 0, b"MORE").unwrap();
    let forked = snapshot(&child, 1);
    assert_eq!(forked.origin.unwrap().basis, first.tree);
    assert_eq!(forked.version, 1);
    let tree = Tree::open(store.cas().clone(), Profile::CANDIDATE, forked.tree);
    assert_eq!(
        tree.read(&Path::parse("parent.txt").unwrap()).unwrap(),
        "FROM the parent\n"
    );
    let second = snapshot(&parent, 2);
    let tree = Tree::open(store.cas().clone(), Profile::CANDIDATE, second.tree);
    assert_eq!(
        tree.read(&Path::parse("parent.txt").unwrap()).unwrap(),
        "MORE the parent\n"
    );
    let mut ids = store.workspaces().unwrap();
    ids.sort();
    let mut expected = vec![WorkspaceId::from_u64(1), id];
    expected.sort();
    assert_eq!(ids, expected);
}

/// Workspaces over one origin edit and snapshot at once; each sees only
/// its own edits, and their blocks share the store.
#[test]
fn concurrent_workspaces_on_one_store() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), None).unwrap();
    let origin = origin(&store).root();
    let handles: Vec<_> = (1..=4u64)
        .map(|n| {
            let workspace = store
                .create(WorkspaceId::from_u64(n), Profile::CANDIDATE, origin, true)
                .unwrap();
            thread::spawn(move || {
                let mut receipts = Vec::new();
                for round in 0..5u8 {
                    let shared = workspace.lookup(ROOT, b"shared.txt").unwrap();
                    workspace
                        .write(shared.ino, 0, format!("ws{n} round {round}\n").as_bytes())
                        .unwrap();
                    let own = match workspace.lookup(ROOT, b"own") {
                        Ok(attr) => attr,
                        Err(_) => workspace
                            .create(ROOT, b"own", Kind::File { executable: false }, None, None)
                            .unwrap(),
                    };
                    workspace
                        .write(own.ino, u64::from(round), &[round])
                        .unwrap();
                    receipts.push(snapshot(&workspace, round + 1));
                }
                (n, receipts)
            })
        })
        .collect();
    for handle in handles {
        let (n, receipts) = handle.join().unwrap();
        for (round, receipt) in receipts.iter().enumerate() {
            assert_eq!(receipt.version, round as u64 + 1);
            let tree = Tree::open(store.cas().clone(), Profile::CANDIDATE, receipt.tree);
            let text = tree.read(&Path::parse("shared.txt").unwrap()).unwrap();
            assert!(
                text.starts_with(format!("ws{n} round {round}\n").as_bytes()),
                "workspace {n} round {round}: {text:?}"
            );
            let own = tree.read(&Path::parse("own").unwrap()).unwrap();
            assert_eq!(own.len(), round + 1);
        }
    }
}
