//! A snapshot stores only what changed: editing a multi-chunk file stores
//! the chunks the edit touches, not the file, whether the edit overwrites,
//! appends or truncates.

use covalence_cas_vfs::{Path, Profile, Tree};
use covalence_cas_workspace::{
    Basis, Durability, Outcome, ROOT, Receipt, SnapshotRequest, Store, Workspace, WorkspaceId,
};
use covalence_lib_dasl::Value;

const MIB: u64 = 1 << 20;

/// Blocks and bytes in the store's `blocks.sqlite`.
fn stored(store: &Store) -> (i64, i64) {
    let Value::Map(stats) = store.cas().stats().unwrap() else {
        panic!("no stats");
    };
    let number = |key: &str| match stats[key] {
        Value::Integer(n) => n,
        _ => panic!("{key}"),
    };
    (number("blocks"), number("bytes"))
}

fn snapshot(workspace: &Workspace, id: u8) -> Receipt {
    match workspace
        .snapshot(SnapshotRequest {
            request_id: [id; 16],
            basis: Basis::Previous,
            durability: Durability::Local,
        })
        .unwrap()
    {
        Outcome::Committed(receipt) => receipt,
        Outcome::Pending(cut) => panic!("pending {cut:?}"),
    }
}

/// The bytes stored by `edit` and the snapshot after it.
fn cost(store: &Store, workspace: &Workspace, id: u8, edit: impl FnOnce()) -> (i64, Receipt) {
    let before = stored(store);
    edit();
    let receipt = snapshot(workspace, id);
    let after = stored(store);
    (after.1 - before.1, receipt)
}

#[test]
fn edits_of_a_large_file_store_only_the_chunks_they_touch() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), None).unwrap();
    let size = 3 * MIB + 12345;
    let mut model: Vec<u8> = (0..size).map(|i| (i * 7 % 253) as u8).collect();
    let origin = Tree::empty(store.cas().clone(), Profile::CANDIDATE)
        .unwrap()
        .write(&Path::parse("big.bin").unwrap(), &model, false)
        .unwrap()
        .root();
    let workspace = store
        .create(WorkspaceId::from_u64(1), Profile::CANDIDATE, origin, true)
        .unwrap();
    let ino = workspace.lookup(ROOT, b"big.bin").unwrap().ino;
    // The bytes a snapshot of a one-chunk edit may store: the chunk, the
    // file's index node, the directory leaf, the change map and the delta
    // record.
    let bound = (MIB + 64 * 1024) as i64;
    let check = |receipt: &Receipt, model: &[u8]| {
        let tree = Tree::open(store.cas().clone(), Profile::CANDIDATE, receipt.tree);
        assert_eq!(tree.read(&Path::parse("big.bin").unwrap()).unwrap(), model);
    };

    // Overwrite a few bytes near the start.
    let (bytes, receipt) = cost(&store, &workspace, 1, || {
        workspace.write(ino, 100, b"near the start").unwrap();
    });
    model[100..114].copy_from_slice(b"near the start");
    check(&receipt, &model);
    assert!(bytes <= bound, "overwrite stored {bytes} bytes");

    // Append 4 KiB: only the last chunk changes.
    let (bytes, receipt) = cost(&store, &workspace, 2, || {
        workspace
            .write(ino, model.len() as u64, &[b'a'; 4096])
            .unwrap();
    });
    model.extend_from_slice(&[b'a'; 4096]);
    check(&receipt, &model);
    assert!(bytes <= bound, "append stored {bytes} bytes");

    // Truncate by 4 KiB.
    let (bytes, receipt) = cost(&store, &workspace, 3, || {
        workspace
            .setattr(ino, Some(model.len() as u64 - 4096), None)
            .unwrap();
    });
    model.truncate(model.len() - 4096);
    check(&receipt, &model);
    assert!(bytes <= bound, "truncate stored {bytes} bytes");

    // Truncate into the second chunk, then extend with a write past the
    // old end: the cut chunk and the new tail only.
    let (bytes, receipt) = cost(&store, &workspace, 4, || {
        workspace.setattr(ino, Some(MIB + 10), None).unwrap();
        workspace.write(ino, 2 * MIB + 5, b"tail").unwrap();
    });
    model.truncate((MIB + 10) as usize);
    model.resize((2 * MIB + 5) as usize, 0);
    model.extend_from_slice(b"tail");
    check(&receipt, &model);
    assert!(
        bytes <= 2 * bound,
        "truncate-and-extend stored {bytes} bytes"
    );
}
