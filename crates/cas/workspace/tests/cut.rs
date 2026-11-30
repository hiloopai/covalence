//! Cut semantics: writes racing a cut land on exactly one side, no-ops
//! advance the cursor, retries replay, and one snapshot finishes at a time.

use std::{
    collections::HashMap,
    sync::{Arc, Barrier, Mutex},
    thread,
    time::{Duration, Instant},
};

use covalence_cas_vfs::{Delta, Path, Profile, Tree};
use covalence_cas_workspace::{
    Basis, Commit, CutState, Durability, Error, Ino, Kind, Outcome, ROOT, Receipt, SnapshotRequest,
    Store, Workspace, WorkspaceId,
};

fn workspace(dir: &std::path::Path) -> (Store, Workspace) {
    let store = Store::open(dir, None).unwrap();
    let origin = Tree::empty(store.cas().clone(), Profile::CANDIDATE)
        .unwrap()
        .root();
    let workspace = store
        .create(WorkspaceId::from_u64(1), Profile::CANDIDATE, origin, true)
        .unwrap();
    (store, workspace)
}

fn request(id: u8, basis: Basis) -> SnapshotRequest {
    SnapshotRequest {
        request_id: [id; 16],
        basis,
        durability: Durability::Local,
    }
}

fn committed(outcome: Outcome) -> Receipt {
    match outcome {
        Outcome::Committed(receipt) => receipt,
        Outcome::Pending(cut) => panic!("pending: {cut:?}"),
    }
}

#[test]
fn fresh_checkpoint_keeps_successor_and_both_bases_after_undo() {
    use covalence_cas_workspace::HostedCheckpoint;
    let w1 = tempfile::tempdir().unwrap();
    let (from, first) = workspace(w1.path());
    let info = first.info().unwrap();
    first
        .create(ROOT, b"added", Kind::Directory, None, None)
        .unwrap();
    let result = committed(first.snapshot(request(1, Basis::Both)).unwrap()).tree;
    let w2 = tempfile::tempdir().unwrap();
    let to = Store::open(w2.path(), None).unwrap();
    covalence_cas_vfs::closure::copy(
        from.cas().as_ref(),
        to.cas().as_ref(),
        [info.origin, result],
    )
    .unwrap();
    let resumed = to
        .resume_hosted(
            info.id,
            info.profile,
            info.origin,
            HostedCheckpoint {
                tree: result,
                version: 8,
                revision: 37,
                successor: 10,
            },
        )
        .unwrap();
    resumed.unlink(ROOT, b"added", true).unwrap();
    let cut = resumed.capture(request(2, Basis::Both)).unwrap();
    assert_eq!(
        (cut.frozen_layer, cut.next_layer, cut.revision),
        (10, 11, 38)
    );
    let receipt = resumed.commit(&[2; 16], Commit::Local).unwrap();
    assert_eq!(
        (receipt.tree, receipt.previous_version, receipt.version),
        (info.origin, 8, 9)
    );
    assert_eq!(receipt.origin.unwrap().basis, info.origin);
    assert_eq!(receipt.previous.unwrap().basis, result);
}

/// The 16-byte record a writer appends as its `index`th write.
fn record(writer: usize, index: usize) -> [u8; 16] {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&(writer as u64).to_be_bytes());
    bytes[8..].copy_from_slice(&(index as u64).to_be_bytes());
    bytes
}

/// Writers append records while snapshots are taken. Every snapshot holds,
/// for each file, exactly the records whose write took a revision at or
/// before the snapshot's cut.
#[test]
fn writes_racing_cuts_land_on_exactly_one_side() {
    let dir = tempfile::tempdir().unwrap();
    let (store, workspace) = workspace(dir.path());
    const WRITERS: usize = 4;
    const WRITES: usize = 300;
    let files: Vec<Ino> = (0..WRITERS)
        .map(|writer| {
            workspace
                .create(
                    ROOT,
                    format!("w{writer}").as_bytes(),
                    Kind::File { executable: false },
                    None,
                    Some(true),
                )
                .unwrap()
                .ino
        })
        .collect();
    // Serialize each write with reading its revision, so the test knows
    // the revision of every write; snapshots do not take this lock.
    let order = Arc::new(Mutex::new(()));
    let revisions = Arc::new(Mutex::new(HashMap::<(usize, usize), u64>::new()));
    let start = Arc::new(Barrier::new(WRITERS + 1));
    let mut handles = Vec::new();
    for (writer, &ino) in files.iter().enumerate() {
        let (workspace, order, revisions, start) = (
            workspace.clone(),
            order.clone(),
            revisions.clone(),
            start.clone(),
        );
        handles.push(thread::spawn(move || {
            start.wait();
            for index in 0..WRITES {
                let _turn = order.lock().unwrap();
                workspace
                    .write(ino, (index * 16) as u64, &record(writer, index))
                    .unwrap();
                let revision = workspace.info().unwrap().revision;
                revisions.lock().unwrap().insert((writer, index), revision);
            }
        }));
    }
    start.wait();
    let mut receipts = Vec::new();
    let mut pauses = Vec::new();
    for id in 1..=12u8 {
        thread::sleep(Duration::from_millis(2));
        let began = Instant::now();
        let cut = workspace.capture(request(id, Basis::Both)).unwrap();
        pauses.push(began.elapsed());
        assert_eq!(cut.state, CutState::Captured);
        receipts.push(workspace.commit(&[id; 16], Commit::Local).unwrap());
    }
    for handle in handles {
        handle.join().unwrap();
    }
    let revisions = revisions.lock().unwrap();
    for receipt in &receipts {
        let tree = Tree::open(store.cas().clone(), Profile::CANDIDATE, receipt.tree);
        for writer in 0..WRITERS {
            let path = Path::parse(format!("w{writer}")).unwrap();
            let bytes = tree.read(&path).unwrap();
            let expected: Vec<u8> = (0..WRITES)
                .take_while(|&index| revisions[&(writer, index)] <= receipt.cut)
                .flat_map(|index| record(writer, index))
                .collect();
            // Writes before the cut are exactly a prefix, so no later write
            // can hide among them.
            for index in 0..WRITES {
                let inside = (index + 1) * 16 <= bytes.len();
                assert_eq!(
                    inside,
                    revisions[&(writer, index)] <= receipt.cut,
                    "write {index} of writer {writer} at revision {} vs cut {}",
                    revisions[&(writer, index)],
                    receipt.cut
                );
            }
            assert_eq!(bytes, expected);
        }
    }
    // Successive receipts advance the cursor by one each.
    for pair in receipts.windows(2) {
        assert_eq!(pair[1].previous_version, pair[0].version);
        assert_eq!(pair[1].previous.unwrap().basis, pair[0].tree);
        assert!(pair[1].cut >= pair[0].cut);
    }
    let worst = pauses.iter().max().unwrap();
    println!(
        "writer pause (capture) worst {worst:?} over {} cuts",
        pauses.len()
    );
}

/// A snapshot without edits repeats the tree, advances the cursor and has
/// an empty previous delta.
#[test]
fn a_no_op_snapshot_repeats_the_tree_and_advances_the_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let (store, workspace) = workspace(dir.path());
    let file = workspace
        .create(ROOT, b"a", Kind::File { executable: false }, None, None)
        .unwrap();
    workspace.write(file.ino, 0, b"x").unwrap();
    let first = committed(workspace.snapshot(request(1, Basis::Both)).unwrap());
    let second = committed(workspace.snapshot(request(2, Basis::Both)).unwrap());
    assert_eq!(second.tree, first.tree);
    assert_eq!(second.cut, first.cut);
    assert_eq!((second.previous_version, second.version), (1, 2));
    let previous = second.previous.unwrap();
    assert_eq!(previous.basis, first.tree);
    assert!(
        Delta::load(&**store.cas(), previous.delta)
            .unwrap()
            .is_empty()
    );
    // The origin overlay of the no-op is the same delta as the first one's.
    assert_eq!(second.origin, first.origin);
}

/// Each basis gives only its own overlay, and all three modes cut the same
/// edits.
#[test]
fn origin_previous_and_both() {
    let dir = tempfile::tempdir().unwrap();
    let (_store, workspace) = workspace(dir.path());
    let file = workspace
        .create(ROOT, b"a", Kind::File { executable: false }, None, None)
        .unwrap();
    workspace.write(file.ino, 0, b"one").unwrap();
    let origin = committed(workspace.snapshot(request(1, Basis::Origin)).unwrap());
    assert!(origin.origin.is_some() && origin.previous.is_none());
    workspace.write(file.ino, 0, b"two").unwrap();
    let previous = committed(workspace.snapshot(request(2, Basis::Previous)).unwrap());
    assert!(previous.origin.is_none());
    // PREVIOUS compares with the last committed snapshot, whatever its mode.
    assert_eq!(previous.previous.unwrap().basis, origin.tree);
    workspace.write(file.ino, 0, b"six").unwrap();
    let both = committed(workspace.snapshot(request(3, Basis::Both)).unwrap());
    assert_eq!(both.origin.unwrap().basis, workspace.info().unwrap().origin);
    assert_eq!(both.previous.unwrap().basis, previous.tree);
    assert_eq!(both.version, 3);
}

/// The same request ID replays its receipt after later edits; the same ID
/// with other options fails; another request waits for an unfinished one.
#[test]
fn retries_replay_and_one_snapshot_is_unfinished_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let (store, workspace) = workspace(dir.path());
    let file = workspace
        .create(ROOT, b"a", Kind::File { executable: false }, None, None)
        .unwrap();
    workspace.write(file.ino, 0, b"one").unwrap();
    let first = committed(workspace.snapshot(request(1, Basis::Both)).unwrap());
    workspace.write(file.ino, 0, b"two").unwrap();
    let _second = committed(workspace.snapshot(request(2, Basis::Both)).unwrap());
    assert_eq!(
        workspace.snapshot(request(1, Basis::Both)).unwrap(),
        Outcome::Committed(first.clone())
    );
    assert!(matches!(
        workspace.snapshot(request(1, Basis::Origin)),
        Err(Error::RequestMismatch { .. })
    ));
    assert!(matches!(
        workspace.snapshot(SnapshotRequest {
            durability: Durability::Hosted,
            ..request(1, Basis::Both)
        }),
        Err(Error::RequestMismatch { .. })
    ));
    // A hosted request stays pending after the build, and blocks others.
    workspace.write(file.ino, 0, b"three!").unwrap();
    let hosted = SnapshotRequest {
        request_id: [3; 16],
        basis: Basis::Both,
        durability: Durability::Hosted,
    };
    let Outcome::Pending(cut) = workspace.snapshot(hosted).unwrap() else {
        panic!("a hosted request completed locally");
    };
    assert_eq!(cut.state, CutState::Built);
    assert_eq!(cut.previous_version, 2);
    assert!(matches!(
        workspace.snapshot(request(4, Basis::Both)),
        Err(Error::Busy { pending }) if pending == [3; 16]
    ));
    assert_eq!(workspace.pending().unwrap().unwrap().request, hosted);
    // Edits continue in the successor layer meanwhile.
    workspace.write(file.ino, 0, b"later!").unwrap();
    // A commit with the wrong hosted cursor version changes nothing.
    assert!(matches!(
        workspace.commit(
            &[3; 16],
            Commit::Hosted {
                pin: "hosted-pin".into(),
                version: 7
            }
        ),
        Err(Error::Conflict { .. })
    ));
    assert!(matches!(
        workspace.commit(&[3; 16], Commit::Local),
        Err(Error::Invalid { .. })
    ));
    let receipt = workspace
        .commit(
            &[3; 16],
            Commit::Hosted {
                pin: "hosted-pin".into(),
                version: 3,
            },
        )
        .unwrap();
    assert_eq!(receipt.pin, "hosted-pin");
    assert_eq!(receipt.tree, cut.tree.unwrap());
    let tree = Tree::open(store.cas().clone(), Profile::CANDIDATE, receipt.tree);
    assert_eq!(tree.read(&Path::parse("a").unwrap()).unwrap(), "three!");
    // The edit after the hosted cut is in the next snapshot.
    let next = committed(workspace.snapshot(request(4, Basis::Both)).unwrap());
    let tree = Tree::open(store.cas().clone(), Profile::CANDIDATE, next.tree);
    assert_eq!(tree.read(&Path::parse("a").unwrap()).unwrap(), "later!");
    assert_eq!(next.previous.unwrap().basis, receipt.tree);
    let since = workspace.committed_since(2).unwrap();
    assert_eq!(since.len(), 2);
    assert_eq!(since[0], receipt);
    assert_eq!(since[1], next);
}

/// A request ID of zeros is refused.
#[test]
fn a_zero_request_id_is_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let (_store, workspace) = workspace(dir.path());
    assert!(matches!(
        workspace.snapshot(request(0, Basis::Both)),
        Err(Error::Invalid { .. })
    ));
}

/// A hosted cut survives a restart untouched: recovery does not finish it
/// locally, later edits stay in the successor, and the hosted commit after
/// the restart finalizes exactly the captured cut.
#[test]
fn a_hosted_cut_waits_across_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let hosted = SnapshotRequest {
        request_id: [7; 16],
        basis: Basis::Both,
        durability: Durability::Hosted,
    };
    let (cut, ino) = {
        let (_store, workspace) = workspace(dir.path());
        let file = workspace
            .create(ROOT, b"a", Kind::File { executable: false }, None, None)
            .unwrap();
        workspace.write(file.ino, 0, b"hosted").unwrap();
        let cut = workspace.capture(hosted).unwrap();
        assert_eq!(cut.state, CutState::Captured);
        workspace.write(file.ino, 0, b"HOSTED").unwrap();
        (cut, file.ino)
    };
    let store = Store::open(dir.path(), None).unwrap();
    let (workspace, recovery) = store
        .open_workspace_reporting(WorkspaceId::from_u64(1))
        .unwrap();
    assert_eq!(recovery.resumed, None);
    let pending = workspace.pending().unwrap().unwrap();
    assert_eq!((pending.request, pending.revision), (hosted, cut.revision));
    assert_eq!(&workspace.read(ino, 0, 16).unwrap()[..], b"HOSTED");
    let Outcome::Pending(built) = workspace.snapshot(hosted).unwrap() else {
        panic!("a hosted request completed locally");
    };
    assert_eq!(built.state, CutState::Built);
    let receipt = workspace
        .commit(
            &[7; 16],
            Commit::Hosted {
                pin: "receipt-uuid".into(),
                version: 1,
            },
        )
        .unwrap();
    let tree = Tree::open(store.cas().clone(), Profile::CANDIDATE, receipt.tree);
    assert_eq!(tree.read(&Path::parse("a").unwrap()).unwrap(), "hosted");
    assert_eq!(receipt.cut, cut.revision);
    assert_eq!(workspace.info().unwrap().version, 1);
    // A replay of the hosted request now returns the receipt.
    assert_eq!(
        workspace.snapshot(hosted).unwrap(),
        Outcome::Committed(receipt.clone())
    );
    // Only the identical hosted commit replays it.
    let same = Commit::Hosted {
        pin: "receipt-uuid".into(),
        version: 1,
    };
    assert_eq!(workspace.commit(&[7; 16], same).unwrap(), receipt);
    for other in [
        Commit::Hosted {
            pin: "another-uuid".into(),
            version: 1,
        },
        Commit::Hosted {
            pin: "receipt-uuid".into(),
            version: 2,
        },
    ] {
        assert!(matches!(
            workspace.commit(&[7; 16], other),
            Err(Error::RequestMismatch { .. })
        ));
    }
    assert!(matches!(
        workspace.commit(&[7; 16], Commit::Local),
        Err(Error::Invalid { .. })
    ));
    // A hosted commit never stands in for a receipt committed locally.
    let local = SnapshotRequest {
        request_id: [8; 16],
        basis: Basis::Both,
        durability: Durability::Local,
    };
    let Outcome::Committed(local_receipt) = workspace.snapshot(local).unwrap() else {
        panic!("a local snapshot is pending");
    };
    assert!(matches!(
        workspace.commit(
            &[8; 16],
            Commit::Hosted {
                pin: "receipt-uuid".into(),
                version: local_receipt.version,
            }
        ),
        Err(Error::Invalid { .. })
    ));
    assert_eq!(
        workspace.commit(&[8; 16], Commit::Local).unwrap(),
        local_receipt
    );
}
