//! The fold must not reread the shared ancestors of every inode in a detached tree.
//! Before #114 those lookups made the work quadratic in the depth of a chain.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use covalence_cas_vfs::{Path, Profile, Tree};

use crate::{
    ApplyEdit, ApplyRequest, Basis, Commit, Durability, Error, Kind, ROOT, SnapshotRequest, Store,
    WorkspaceId,
};

/// Directories in each removed tree.
const SIZE: usize = 128;
/// SQLite VM instructions per progress callback.
const STEP_INTERVAL: i32 = 100;

/// How the removed directories are nested.
#[derive(Clone, Copy, Debug)]
enum Shape {
    /// Each directory inside the one before: depth `SIZE`.
    Chain,
    /// One directory holding all the others: depth 2.
    Flat,
}

/// Create `SIZE` directories shaped as `shape` under `/d` in a fresh
/// workspace, remove `/d`, and count the journal's SQLite work during commit.
fn commit_work(shape: Shape, held: bool) -> usize {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), None).unwrap();
    let profile = Profile::CANDIDATE;
    let origin = Tree::empty(store.cas().clone(), profile).unwrap().root();
    let workspace = store
        .create(WorkspaceId([114; 16]), profile, origin, true)
        .unwrap();
    let mkdir = |parent, name: &[u8]| {
        workspace
            .create(parent, name, Kind::Directory, None, None)
            .unwrap()
            .ino
    };
    let top = mkdir(ROOT, b"d");
    let mut made = vec![top];
    for index in 1..SIZE {
        let ino = match shape {
            Shape::Chain => mkdir(*made.last().unwrap(), b"d"),
            Shape::Flat => mkdir(top, format!("d{index}").as_bytes()),
        };
        made.push(ino);
    }
    if !held {
        for &ino in &made {
            workspace.forget(ino, 1);
        }
    }
    workspace
        .apply(ApplyRequest {
            request_id: [1; 16],
            expected_revision: workspace.info().unwrap().revision,
            edits: vec![ApplyEdit::Remove {
                path: Path::parse("d").unwrap(),
            }],
        })
        .unwrap();
    let request_id = [2; 16];
    workspace
        .capture(SnapshotRequest {
            request_id,
            basis: Basis::Both,
            durability: Durability::Local,
        })
        .unwrap();
    workspace.build(&request_id).unwrap();
    let ticks = Arc::new(AtomicUsize::new(0));
    let progress = Arc::clone(&ticks);
    workspace
        .live()
        .db
        .progress_handler(
            STEP_INTERVAL,
            Some(move || {
                progress.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
    workspace.commit(&request_id, Commit::Local).unwrap();
    let instructions = ticks.load(Ordering::Relaxed) * STEP_INTERVAL as usize;
    workspace
        .live()
        .db
        .progress_handler(0, None::<fn() -> bool>)
        .unwrap();

    for ino in made {
        let attr = workspace.getattr(ino);
        if held {
            attr.unwrap();
        } else {
            assert!(
                matches!(attr, Err(Error::Stale { .. })),
                "{shape:?} inode {ino} was not dropped: {attr:?}"
            );
        }
    }
    instructions
}

#[test]
fn a_removed_chain_commits_with_linear_journal_work() {
    for held in [true, false] {
        let chain = commit_work(Shape::Chain, held);
        let flat = commit_work(Shape::Flat, held);
        println!(
            "{SIZE} directories, held {held}: chain {chain}, flat {flat} SQLite VM instructions"
        );
        assert!(
            chain > 0 && flat > 0,
            "the journal progress hook must observe work"
        );
        assert!(
            chain <= flat * 2,
            "held {held}: chain used {chain} SQLite VM instructions, flat used {flat}"
        );
    }
}
