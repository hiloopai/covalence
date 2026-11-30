//! Removed directories across snapshots and reopens: a removed directory
//! leaves nothing that breaks a later snapshot or reopen, a handle on a
//! removed directory, or on one under it, sees an unlinked directory that
//! lists what it listed before, never a corrupt journal, and a journal that
//! an earlier version left broken this way reopens.

mod common;

use common::snapshot_both;
use covalence_cas_vfs::{Path, Profile, Tree};
use covalence_cas_workspace::{
    ApplyEdit, ApplyRequest, Basis, CutState, Durability, Error, Ino, Kind, ROOT, SnapshotRequest,
    Store, TimeUpdate, Workspace, WorkspaceId,
    fault::{Action, Faults},
};
use covalence_lib_sqlite::Connection;

const ID: WorkspaceId = WorkspaceId([108; 16]);
const PROFILES: [Profile; 3] = [Profile::CANDIDATE, Profile::TIMESTAMPS, Profile::WORKER];

/// Fail unless `$result` is an error matching `$pattern`.
macro_rules! assert_err {
    ($result:expr, $pattern:pat) => {
        match $result {
            Err($pattern) => {}
            other => panic!("expected Err({}), got {:?}", stringify!($pattern), other),
        }
    };
}

fn p(text: &str) -> Path {
    Path::parse(text).unwrap()
}

fn mkdir(workspace: &Workspace, dir: Ino, name: &[u8]) -> Ino {
    workspace
        .create(dir, name, Kind::Directory, None, None)
        .unwrap()
        .ino
}

/// Remove a directory and its child: `mkdir d; mkdir d/x; rmdir d/x; rmdir d`, a
/// clean close and a reopen. The reopen drops `d` and `x`; the next snapshot
/// must not trip over the entries `d` recorded, and the workspace reopens.
#[test]
fn a_removed_directory_tree_snapshots_and_reopens_after_a_clean_reopen() {
    for profile in PROFILES {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), None).unwrap();
        let origin = Tree::empty(store.cas().clone(), profile).unwrap().root();
        let ws = store.create(ID, profile, origin, true).unwrap();
        let d = mkdir(&ws, ROOT, b"d");
        mkdir(&ws, d, b"x");
        ws.unlink(d, b"x", true).unwrap();
        ws.unlink(ROOT, b"d", true).unwrap();
        ws.close_clean().unwrap();

        let (ws, recovery) = store.open_workspace_reporting(ID).unwrap();
        assert_eq!(recovery.dropped_inodes, 2, "{profile:?}");
        let receipt = snapshot_both(&ws, 9);
        let tree = Tree::open(store.cas().clone(), profile, receipt.tree);
        assert!(tree.list(&Path::root(), None, 8).unwrap().is_empty());
        snapshot_both(&ws, 10);
        drop(ws);

        let ws = store.open_workspace(ID).unwrap();
        assert_err!(ws.lookup(ROOT, b"d"), Error::NotFound);
        snapshot_both(&ws, 11);
    }
}

/// The same with the removed directory's last entry renamed out of it:
/// `d/x` moves to the root before `d` is removed.
#[test]
fn a_directory_emptied_by_a_rename_snapshots_after_a_reopen() {
    for profile in PROFILES {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), None).unwrap();
        let origin = Tree::empty(store.cas().clone(), profile).unwrap().root();
        let ws = store.create(ID, profile, origin, true).unwrap();
        let d = mkdir(&ws, ROOT, b"d");
        let x = mkdir(&ws, d, b"x");
        ws.rename(d, b"x", ROOT, b"x", false).unwrap();
        ws.unlink(ROOT, b"d", true).unwrap();
        ws.close_clean().unwrap();

        let ws = store.open_workspace(ID).unwrap();
        let receipt = snapshot_both(&ws, 9);
        let tree = Tree::open(store.cas().clone(), profile, receipt.tree);
        let names: Vec<_> = tree
            .list(&Path::root(), None, 8)
            .unwrap()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, [&b"x"[..]], "{profile:?}");
        drop(ws);
        let ws = store.open_workspace(ID).unwrap();
        assert_eq!(ws.lookup(ROOT, b"x").unwrap().ino, x);
    }
}

/// Remove a parent with a held child: basis `a/b`, a handle on `b`, then an edit
/// batch removes `a` and a snapshot folds `a` away. `b` is unlinked: no
/// error from `is_linked`, `parent` or `getattr`, and nothing can be
/// created in it.
#[test]
fn a_held_directory_under_a_removed_parent_stays_unlinked_after_a_snapshot() {
    for profile in PROFILES {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), None).unwrap();
        let origin = Tree::empty(store.cas().clone(), profile)
            .unwrap()
            .write(&p("a/b/f"), b"bytes", false)
            .unwrap()
            .root();
        let ws = store.create(ID, profile, origin, true).unwrap();
        let a = ws.lookup(ROOT, b"a").unwrap().ino;
        let b = ws.lookup(a, b"b").unwrap().ino;
        ws.forget(a, 1);
        ws.apply(ApplyRequest {
            request_id: [1; 16],
            expected_revision: ws.info().unwrap().revision,
            edits: vec![ApplyEdit::Remove { path: p("a") }],
        })
        .unwrap();
        snapshot_both(&ws, 2);

        assert!(!ws.is_linked(b).unwrap(), "{profile:?}");
        ws.parent(b).unwrap();
        assert_eq!(ws.getattr(b).unwrap().kind, Kind::Directory);
        assert_err!(
            ws.create(b, b"new", Kind::Directory, None, None),
            Error::NotFound
        );
        snapshot_both(&ws, 3);
        assert!(!ws.is_linked(b).unwrap());

        // Released, the detached tree stays until the next open drops it.
        ws.forget(b, 1);
        snapshot_both(&ws, 4);
        ws.close_clean().unwrap();
        let (ws, recovery) = store.open_workspace_reporting(ID).unwrap();
        assert_eq!(recovery.dropped_inodes, 2, "{profile:?}");
        assert_err!(ws.getattr(b), Error::Stale { .. });
        assert_err!(ws.getattr(a), Error::Stale { .. });
        assert_err!(ws.lookup(ROOT, b"a"), Error::NotFound);
        snapshot_both(&ws, 5);
    }
}

/// The names `dir` lists.
fn names(workspace: &Workspace, dir: Ino) -> Vec<Vec<u8>> {
    workspace
        .readdir(dir, None, 64)
        .unwrap()
        .into_iter()
        .map(|(name, _)| name.to_vec())
        .collect()
}

/// A directory removed while held stays empty after the snapshot that folds
/// its layer: the base entries removed before it do not come back.
#[test]
fn a_held_removed_directory_stays_empty_after_a_snapshot() {
    for profile in PROFILES {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), None).unwrap();
        let origin = Tree::empty(store.cas().clone(), profile)
            .unwrap()
            .write(&p("a/x/f"), b"bytes", false)
            .unwrap()
            .write(&p("a/y"), b"bytes", false)
            .unwrap()
            .root();
        let ws = store.create(ID, profile, origin, true).unwrap();
        let a = ws.lookup(ROOT, b"a").unwrap().ino;
        let x = ws.lookup(a, b"x").unwrap().ino;
        ws.unlink(x, b"f", false).unwrap();
        ws.unlink(a, b"x", true).unwrap();
        ws.unlink(a, b"y", false).unwrap();
        ws.unlink(ROOT, b"a", true).unwrap();
        assert!(names(&ws, a).is_empty());
        snapshot_both(&ws, 1);
        assert!(names(&ws, a).is_empty(), "{profile:?}");
        assert_err!(ws.lookup(a, b"x"), Error::NotFound);
        assert_err!(ws.lookup(a, b"y"), Error::NotFound);
        assert!(names(&ws, x).is_empty(), "{profile:?}");
        assert!(!ws.is_linked(a).unwrap());
        snapshot_both(&ws, 2);
        assert!(names(&ws, a).is_empty());
    }
}

/// A handle on a directory in a subtree that an edit batch removed keeps
/// its view across snapshots: what it lists, and its parent.
#[test]
fn a_held_directory_in_a_removed_subtree_keeps_its_listing() {
    let profile = Profile::CANDIDATE;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), None).unwrap();
    let origin = Tree::empty(store.cas().clone(), profile)
        .unwrap()
        .write(&p("a/b/f"), b"bytes", false)
        .unwrap()
        .root();
    let ws = store.create(ID, profile, origin, true).unwrap();
    let a = ws.lookup(ROOT, b"a").unwrap().ino;
    let b = ws.lookup(a, b"b").unwrap().ino;
    ws.forget(a, 1);
    let new = mkdir(&ws, b, b"new");
    ws.forget(new, 1);
    ws.unlink(b, b"f", false).unwrap();
    ws.apply(ApplyRequest {
        request_id: [1; 16],
        expected_revision: ws.info().unwrap().revision,
        edits: vec![ApplyEdit::Remove { path: p("a") }],
    })
    .unwrap();
    let before = names(&ws, b);
    assert_eq!(before, [b"new".to_vec()]);
    for id in 2..4 {
        snapshot_both(&ws, id);
        assert_eq!(names(&ws, b), before);
        assert_eq!(ws.parent(b).unwrap(), Some(a));
        assert_eq!(ws.parent(a).unwrap(), None);
        assert_eq!(ws.lookup(b, b"new").unwrap().ino, new);
        ws.forget(new, 1);
        assert!(!ws.is_linked(new).unwrap());
    }
}

/// Journal rows a test can rewrite as an earlier version left them.
fn journal(workspace_dir: &std::path::Path) -> Connection {
    Connection::open(workspace_dir.join("journal.sqlite")).unwrap()
}

/// Delete inodes the way earlier versions dropped them: their rows, not the
/// entries recorded in them. The earlier version's open advanced the writer
/// fence, as every open does.
fn drop_rows_only(db: &Connection, inos: &[Ino]) {
    db.execute("UPDATE ws_state SET fence = fence + 1 WHERE id = 1", ())
        .unwrap();
    for ino in inos {
        for table in ["ws_node", "ws_extent", "ws_inode", "ws_bind"] {
            db.execute(
                &format!("DELETE FROM {table} WHERE ino = ?1"),
                (*ino as i64,),
            )
            .unwrap();
        }
    }
}

/// Take a local snapshot that fails right after its cut is recorded, and
/// leave the workspace as a crash would.
fn capture_then_crash(store: &Store, workspace: Workspace, faults: &Faults, id: u8) {
    faults.set("cut.recorded", Action::Fail);
    let request = SnapshotRequest {
        request_id: [id; 16],
        basis: Basis::Both,
        durability: Durability::Local,
    };
    assert_err!(workspace.snapshot(request), Error::Injected { .. });
    assert_eq!(
        workspace.cut(&[id; 16]).unwrap().unwrap().state,
        CutState::Captured
    );
    drop(workspace);
    let _ = store;
}

/// Recovery of a recorded cut: a recorded cut whose frozen layer holds
/// entries of a directory that the reopen before it dropped. Every open
/// resumed the cut and failed. Now the open repairs the entries, finishes
/// the cut, and retrying its request replays the receipt.
#[test]
fn a_journal_left_with_entries_of_a_dropped_directory_reopens() {
    for profile in PROFILES {
        let dir = tempfile::tempdir().unwrap();
        let faults = Faults::new();
        let store = Store::open_with(dir.path(), None, faults.clone()).unwrap();
        let origin = Tree::empty(store.cas().clone(), profile).unwrap().root();
        let ws = store.create(ID, profile, origin, true).unwrap();
        let d = mkdir(&ws, ROOT, b"d");
        let x = mkdir(&ws, d, b"x");
        ws.unlink(d, b"x", true).unwrap();
        ws.unlink(ROOT, b"d", true).unwrap();
        let workspace_dir = ws.dir().to_path_buf();
        capture_then_crash(&store, ws, &faults, 9);
        let db = journal(&workspace_dir);
        drop_rows_only(&db, &[d, x]);
        let orphans: i64 = db
            .query_one_with(
                "SELECT COUNT(*) FROM ws_dirent WHERE dir NOT IN (SELECT ino FROM ws_inode)",
                (),
                |row| row.column(0),
            )
            .unwrap();
        assert_eq!(orphans, 1, "the entry (d, x) of the dropped d");
        drop(db);

        let (ws, recovery) = store.open_workspace_reporting(ID).unwrap();
        assert_eq!(recovery.repaired, 1, "{profile:?}");
        let receipt = recovery.resumed.expect("the cut finished");
        let tree = Tree::open(store.cas().clone(), profile, receipt.tree);
        assert!(tree.list(&Path::root(), None, 8).unwrap().is_empty());
        assert_eq!(snapshot_both(&ws, 9), receipt);
        snapshot_both(&ws, 10);
        drop(ws);
        let (_ws, recovery) = store.open_workspace_reporting(ID).unwrap();
        assert_eq!(recovery.repaired, 0);
    }
}

/// The persisted state of the second sequence: a held directory changed
/// after its removed parent was dropped, then a recorded cut. The open
/// detaches its row from the missing parent, finishes the cut, and drops it.
#[test]
fn a_journal_left_with_a_row_under_a_dropped_parent_reopens() {
    let profile = Profile::TIMESTAMPS;
    let dir = tempfile::tempdir().unwrap();
    let faults = Faults::new();
    let store = Store::open_with(dir.path(), None, faults.clone()).unwrap();
    let origin = Tree::empty(store.cas().clone(), profile)
        .unwrap()
        .write(&p("a/b/f"), b"bytes", false)
        .unwrap()
        .write(&p("keep"), b"kept", false)
        .unwrap();
    let ws = store.create(ID, profile, origin.root(), true).unwrap();
    let a = ws.lookup(ROOT, b"a").unwrap().ino;
    let b = ws.lookup(a, b"b").unwrap().ino;
    ws.apply(ApplyRequest {
        request_id: [1; 16],
        expected_revision: ws.info().unwrap().revision,
        edits: vec![ApplyEdit::Remove { path: p("a") }],
    })
    .unwrap();
    snapshot_both(&ws, 2);
    // A change to the held `b` gives it a row in the next layer.
    ws.set_times(b, None, Some(TimeUpdate::Now)).unwrap();
    let workspace_dir = ws.dir().to_path_buf();
    capture_then_crash(&store, ws, &faults, 3);
    let db = journal(&workspace_dir);
    drop_rows_only(&db, &[a]);
    drop(db);

    let (ws, recovery) = store.open_workspace_reporting(ID).unwrap();
    // The row of `b` naming `a`, and the numbered entry `b` of `a`.
    assert_eq!(recovery.repaired, 2);
    let receipt = recovery.resumed.expect("the cut finished");
    let tree = Tree::open(store.cas().clone(), profile, receipt.tree);
    let names: Vec<_> = tree
        .list(&Path::root(), None, 8)
        .unwrap()
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(names, [&b"keep"[..]]);
    assert_eq!(tree.read(&p("keep")).unwrap().as_ref(), b"kept");
    assert_err!(ws.getattr(b), Error::Stale { .. });
    snapshot_both(&ws, 4);
}

/// A journal an earlier version left with a numbered entry of a dropped
/// directory: `a/b` moved to the root, then `a` removed, then a reopen that
/// dropped `a` but not its entries. The open repairs both rows.
#[test]
fn a_journal_left_with_numbered_entries_of_a_dropped_directory_reopens() {
    let profile = Profile::CANDIDATE;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), None).unwrap();
    let origin = Tree::empty(store.cas().clone(), profile)
        .unwrap()
        .write(&p("a/b/f"), b"bytes", false)
        .unwrap()
        .root();
    let ws = store.create(ID, profile, origin, true).unwrap();
    let a = ws.lookup(ROOT, b"a").unwrap().ino;
    let b = ws.lookup(a, b"b").unwrap().ino;
    ws.rename(a, b"b", ROOT, b"b", false).unwrap();
    ws.unlink(ROOT, b"a", true).unwrap();
    let workspace_dir = ws.dir().to_path_buf();
    ws.close_clean().unwrap();
    let db = journal(&workspace_dir);
    drop_rows_only(&db, &[a]);
    let orphans = |db: &Connection| -> i64 {
        db.query_one_with(
            "SELECT (SELECT COUNT(*) FROM ws_bind WHERE dir NOT IN (SELECT ino FROM ws_inode))
                  + (SELECT COUNT(*) FROM ws_dirent WHERE dir NOT IN (SELECT ino FROM ws_inode))",
            (),
            |row| row.column(0),
        )
        .unwrap()
    };
    assert_eq!(
        orphans(&db),
        2,
        "the numbered (a, b) and the removal (a, b)"
    );
    drop(db);

    let (ws, recovery) = store.open_workspace_reporting(ID).unwrap();
    assert_eq!(recovery.repaired, 2);
    assert_eq!(orphans(&journal(&workspace_dir)), 0);
    assert_eq!(ws.lookup(ROOT, b"b").unwrap().ino, b);
    let receipt = snapshot_both(&ws, 1);
    let tree = Tree::open(store.cas().clone(), profile, receipt.tree);
    assert_eq!(tree.read(&p("b/f")).unwrap().as_ref(), b"bytes");
    assert_err!(ws.lookup(ROOT, b"a"), Error::NotFound);
}

/// Link counts follow removals: a directory `rmdir` removed while held
/// reports zero links, as POSIX requires, and so do a held directory an edit
/// batch removed and the held directory under it. Their former parents lose
/// one link each. Snapshots and reopens change none of it.
#[test]
fn removed_directories_and_their_held_subdirectories_count_no_links() {
    for profile in PROFILES {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), None).unwrap();
        let origin = Tree::empty(store.cas().clone(), profile)
            .unwrap()
            .write(&p("a/b/c/f"), b"bytes", false)
            .unwrap()
            .write(&p("a/g"), b"bytes", false)
            .unwrap()
            .root();
        let ws = store.create(ID, profile, origin, true).unwrap();
        let a = ws.lookup(ROOT, b"a").unwrap().ino;
        let b = ws.lookup(a, b"b").unwrap().ino;
        let d = mkdir(&ws, ROOT, b"d");
        let e = mkdir(&ws, d, b"e");
        // `mkdir` keeps the lookup reference that `create` takes: `d` and
        // `e` stay held.
        let links = |ino| ws.directory_link_count(ino).unwrap();
        assert_eq!((links(ROOT), links(a), links(b), links(d)), (4, 3, 3, 3));

        // rmdir of a held directory: zero links, its parent loses one.
        ws.unlink(d, b"e", true).unwrap();
        ws.unlink(ROOT, b"d", true).unwrap();
        assert_eq!((links(d), links(e), links(ROOT)), (0, 0, 3), "{profile:?}");

        // An edit batch removes `a` with `a/b` under it, both held.
        ws.apply(ApplyRequest {
            request_id: [1; 16],
            expected_revision: ws.info().unwrap().revision,
            edits: vec![ApplyEdit::Remove { path: p("a") }],
        })
        .unwrap();
        assert_eq!((links(a), links(b), links(ROOT)), (0, 0, 2), "{profile:?}");
        for id in 2..4 {
            snapshot_both(&ws, id);
            assert_eq!((links(a), links(b), links(d), links(ROOT)), (0, 0, 0, 2));
            assert!(!ws.is_linked(b).unwrap());
        }
        ws.close_clean().unwrap();
        let ws = store.open_workspace(ID).unwrap();
        assert_eq!(ws.directory_link_count(ROOT).unwrap(), 2);
        assert_err!(ws.directory_link_count(b), Error::Stale { .. });
        mkdir(&ws, ROOT, b"x");
        assert_eq!(ws.directory_link_count(ROOT).unwrap(), 3);
    }
}

/// An earlier version's journal with a held `a/b/c` under a removed `a`: a
/// snapshot dropped `a`, then a change to `c` and a recorded cut whose build
/// failed. Only the base row of `b` names the dropped `a`. Opening detaches
/// it before finishing the cut, then drops `b` and `c`.
#[test]
fn a_journal_left_with_a_base_row_under_a_dropped_parent_reopens() {
    let profile = Profile::TIMESTAMPS;
    let dir = tempfile::tempdir().unwrap();
    let faults = Faults::new();
    let store = Store::open_with(dir.path(), None, faults.clone()).unwrap();
    let origin = Tree::empty(store.cas().clone(), profile)
        .unwrap()
        .write(&p("a/b/c/f"), b"bytes", false)
        .unwrap()
        .write(&p("keep"), b"kept", false)
        .unwrap();
    let ws = store.create(ID, profile, origin.root(), true).unwrap();
    let a = ws.lookup(ROOT, b"a").unwrap().ino;
    let b = ws.lookup(a, b"b").unwrap().ino;
    let c = ws.lookup(b, b"c").unwrap().ino;
    ws.forget(a, 1);
    ws.apply(ApplyRequest {
        request_id: [1; 16],
        expected_revision: ws.info().unwrap().revision,
        edits: vec![ApplyEdit::Remove { path: p("a") }],
    })
    .unwrap();
    snapshot_both(&ws, 2);
    ws.set_times(c, None, Some(TimeUpdate::Now)).unwrap();
    let workspace_dir = ws.dir().to_path_buf();
    capture_then_crash(&store, ws, &faults, 3);
    let db = journal(&workspace_dir);
    drop_rows_only(&db, &[a]);
    let rows: Vec<(i64, i64, Option<i64>)> = db
        .prepare("SELECT ino, layer, parent FROM ws_node WHERE ino IN (?1, ?2) ORDER BY ino, layer")
        .unwrap()
        .rows((b as i64, c as i64))
        .unwrap()
        .map(|row| Ok((row.column(0)?, row.column(1)?, row.column(2)?)))
        .map(Result::unwrap)
        .collect();
    let (a, b, c) = (a as i64, b as i64, c as i64);
    assert_eq!(rows, [(b, 0, Some(a)), (c, 0, Some(b)), (c, 2, Some(b))]);
    drop(db);

    let (ws, recovery) = store.open_workspace_reporting(ID).unwrap();
    // The base row of `b` and the numbered entry `b` of `a`.
    assert_eq!(recovery.repaired, 2);
    let receipt = recovery.resumed.expect("the cut finished");
    let tree = Tree::open(store.cas().clone(), profile, receipt.tree);
    let names: Vec<_> = tree
        .list(&Path::root(), None, 8)
        .unwrap()
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(names, [&b"keep"[..]]);
    assert_eq!(tree.read(&p("keep")).unwrap().as_ref(), b"kept");
    assert_eq!(snapshot_both(&ws, 3), receipt);
    for ino in [b, c] {
        assert_err!(ws.getattr(ino as u64), Error::Stale { .. });
    }
    snapshot_both(&ws, 4);
}

/// Opening checks the journal's links only when it may find something: once
/// for a journal this version has not checked, and again after any other
/// writer, which advances the fence, opened it. A clean reopen skips it.
#[test]
fn opening_checks_links_only_after_another_writer() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), None).unwrap();
    let origin = Tree::empty(store.cas().clone(), Profile::CANDIDATE)
        .unwrap()
        .root();
    let ws = store.create(ID, Profile::CANDIDATE, origin, true).unwrap();
    mkdir(&ws, ROOT, b"d");
    let workspace_dir = ws.dir().to_path_buf();
    ws.close_clean().unwrap();
    let reopen = || {
        let (ws, recovery) = store.open_workspace_reporting(ID).unwrap();
        ws.close_clean().unwrap();
        recovery.repaired
    };
    assert_eq!(reopen(), 0);
    // An orphan entry, planted without an open: a clean reopen skips it.
    let plant = "INSERT INTO ws_bind (dir, name, ino) VALUES (999, x'78', 1)";
    journal(&workspace_dir).execute(plant, ()).unwrap();
    assert_eq!(reopen(), 0);
    // Another writer's open advances the fence: the next open checks.
    journal(&workspace_dir)
        .execute("UPDATE ws_state SET fence = fence + 1 WHERE id = 1", ())
        .unwrap();
    assert_eq!(reopen(), 1);
    assert_eq!(reopen(), 0);
    let ws = store.open_workspace(ID).unwrap();
    assert!(ws.lookup(ROOT, b"d").is_ok());
}
