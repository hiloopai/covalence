//! POSIX-like file operations on a workspace: what reads, lookups and
//! listings see, which errors each operation reports, and the trees that
//! snapshots commit.

mod common;

use std::collections::BTreeSet;

use common::{read_all, snapshot_both};
use covalence_cas_vfs::{Entry, Path, Profile, Tree, file};
use covalence_cas_workspace::{
    ApplyEdit, ApplyRequest, Attr, Basis, CutState, Durability, Error, Ino, Kind, Outcome, ROOT,
    SnapshotRequest, Store, Workspace, WorkspaceId,
};

const PROFILE: Profile = Profile::CANDIDATE;
const FILE: Kind = Kind::File { executable: false };

/// Fail unless `$result` is an error matching `$pattern`.
macro_rules! assert_err {
    ($result:expr, $pattern:pat $(if $guard:expr)?) => {
        match $result {
            Err($pattern) $(if $guard)? => {}
            other => panic!("expected Err({}), got {:?}", stringify!($pattern), other),
        }
    };
}

fn open_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), None).unwrap();
    (dir, store)
}

fn p(text: &str) -> Path {
    Path::parse(text).unwrap()
}

/// The tree with a non-executable file of each `(path, bytes)`.
fn build(store: &Store, files: &[(&str, &[u8])]) -> Tree {
    let mut tree = Tree::empty(store.cas().clone(), PROFILE).unwrap();
    for (path, bytes) in files {
        tree = tree.write(&p(path), bytes, false).unwrap();
    }
    tree
}

fn workspace(store: &Store, origin: &Tree) -> Workspace {
    store
        .create(WorkspaceId::from_u64(1), PROFILE, origin.root(), true)
        .unwrap()
}

/// Take local snapshot `[id; 16]` and open its tree.
fn snapshot(store: &Store, workspace: &Workspace, id: u8) -> Tree {
    let receipt = snapshot_both(workspace, id);
    Tree::open(store.cas().clone(), PROFILE, receipt.tree)
}

/// Every path of `tree` and its entry.
fn listing(tree: &Tree) -> Vec<(String, Entry)> {
    tree.walk()
        .unwrap()
        .map(|item| {
            let (path, entry) = item.unwrap();
            (path.to_string(), entry)
        })
        .collect()
}

fn assert_same_tree(actual: &Tree, expected: &Tree) {
    if actual.root() != expected.root() {
        assert_eq!(listing(actual), listing(expected), "the trees differ");
        panic!("the trees list alike but have different roots");
    }
}

fn assert_bytes(actual: &[u8], expected: &[u8], what: &str) {
    if actual != expected {
        let first = actual.iter().zip(expected).position(|(a, b)| a != b);
        panic!(
            "{what}: got {} bytes, expected {}; first difference at {first:?}",
            actual.len(),
            expected.len()
        );
    }
}

fn create_file(workspace: &Workspace, dir: Ino, name: &[u8], bytes: &[u8]) -> Ino {
    let ino = workspace.create(dir, name, FILE, None, None).unwrap().ino;
    if !bytes.is_empty() {
        workspace.write(ino, 0, bytes).unwrap();
    }
    ino
}

fn mkdir(workspace: &Workspace, dir: Ino, name: &[u8]) -> Ino {
    workspace
        .create(dir, name, Kind::Directory, None, None)
        .unwrap()
        .ino
}

fn revision(workspace: &Workspace) -> u64 {
    workspace.info().unwrap().revision
}

#[test]
fn committed_inode_times_survive_fold_and_remount_but_do_not_name_the_tree() {
    use std::time::UNIX_EPOCH;

    let (_dir, store) = open_store();
    let origin = build(
        &store,
        &[("left/input", b"aaa\n"), ("right/output", b"old\n")],
    );
    let ws = workspace(&store, &origin);
    let left = ws.lookup(ROOT, b"left").unwrap();
    let right = ws.lookup(ROOT, b"right").unwrap();
    let input = ws.lookup(left.ino, b"input").unwrap();
    assert_eq!((input.mtime, input.ctime), (UNIX_EPOCH, UNIX_EPOCH));
    let target = ws.lookup(right.ino, b"output").unwrap();
    ws.open(target.ino, false).unwrap();

    assert_eq!(ws.write(input.ino, 0, b"bbb\n").unwrap(), 4);
    let written = ws.getattr(input.ino).unwrap();
    assert_eq!(written, ws.lookup(left.ino, b"input").unwrap());
    assert_eq!(written.size, input.size);
    assert!(written.mtime > input.mtime && written.ctime > input.ctime);

    let resized = ws.setattr(input.ino, Some(input.size), None).unwrap();
    assert!(resized.mtime > written.mtime && resized.ctime > written.ctime);
    let chmod = ws.setattr(input.ino, None, Some(false)).unwrap();
    assert_eq!(chmod.mtime, resized.mtime);
    assert!(chmod.ctime > resized.ctime);
    let owner = ws.setattr(input.ino, None, None).unwrap();
    assert_eq!(owner.mtime, chmod.mtime);
    assert!(owner.ctime > chmod.ctime);
    assert_eq!(ws.write(input.ino, 0, b"").unwrap(), 0);
    assert!(matches!(
        ws.link(input.ino, ROOT, b"alias"),
        Err(Error::Unsupported { .. })
    ));
    assert_eq!(ws.getattr(input.ino).unwrap(), owner);
    assert_eq!(ws.getattr(left.ino).unwrap(), left);

    ws.rename(left.ino, b"input", right.ino, b"output", false)
        .unwrap();
    let moved = ws.lookup(right.ino, b"output").unwrap();
    assert_eq!(moved.ino, input.ino);
    assert_eq!(moved.mtime, owner.mtime);
    assert!(moved.ctime > owner.ctime);
    let replaced = ws.getattr(target.ino).unwrap();
    assert_eq!(replaced.mtime, target.mtime);
    assert!(replaced.ctime > target.ctime);
    assert!(ws.getattr(left.ino).unwrap().mtime > left.mtime);
    assert!(ws.getattr(right.ino).unwrap().mtime > right.mtime);
    ws.rename(right.ino, b"output", right.ino, b"output", false)
        .unwrap();
    assert_eq!(ws.getattr(moved.ino).unwrap(), moved);
    ws.close(target.ino);

    let tree = snapshot_both(&ws, 10).tree;
    assert_eq!(ws.getattr(moved.ino).unwrap(), moved);
    let time_only = ws.setattr(moved.ino, None, None).unwrap();
    assert_eq!(time_only.mtime, moved.mtime);
    assert!(time_only.ctime > moved.ctime);
    assert_eq!(snapshot_both(&ws, 11).tree, tree);
    ws.close_clean().unwrap();
    let reopened = store.open_workspace(WorkspaceId::from_u64(1)).unwrap();
    assert_eq!(reopened.resolve(&p("right/output")).unwrap(), time_only);
    assert_eq!(&*reopened.read(time_only.ino, 0, 4).unwrap(), b"bbb\n");
}

#[test]
fn old_journal_migrates_to_epoch_and_failed_edit_keeps_old_times() {
    use std::time::UNIX_EPOCH;

    use covalence_cas_workspace::fault::{Action, Faults};
    use covalence_lib_sqlite::Connection;

    let dir = tempfile::tempdir().unwrap();
    let faults = Faults::new();
    let store = Store::open_with(dir.path(), None, faults.clone()).unwrap();
    let origin = build(&store, &[("input", b"old")]);
    let ws = workspace(&store, &origin);
    let inode = create_file(&ws, ROOT, b"before-upgrade", b"abc");
    ws.close_clean().unwrap();

    let id = WorkspaceId::from_u64(1);
    let db = Connection::open(
        dir.path()
            .join("workspaces")
            .join(id.to_hex())
            .join("journal.sqlite"),
    )
    .unwrap();
    db.execute_batch(
        "ALTER TABLE ws_node DROP COLUMN mtime_ns; ALTER TABLE ws_node DROP COLUMN ctime_ns;",
    )
    .unwrap();
    drop(db);

    let ws = store.open_workspace(id).unwrap();
    let before = ws.getattr(inode).unwrap();
    assert_eq!((before.mtime, before.ctime), (UNIX_EPOCH, UNIX_EPOCH));
    faults.set("journal.edit", Action::Fail);
    assert!(ws.write(inode, 0, b"def").is_err());
    assert_eq!(ws.getattr(inode).unwrap(), before);
    assert_eq!(&*ws.read(inode, 0, 3).unwrap(), b"abc");
    ws.write(inode, 0, b"ghi").unwrap();
    assert!(ws.getattr(inode).unwrap().mtime > before.mtime);
}

fn show(name: &[u8]) -> String {
    name.escape_ascii().to_string()
}

/// Every entry of `dir`, read `limit` at a time with the name cursor.
fn read_dir_paged(workspace: &Workspace, dir: Ino, limit: usize) -> Vec<(Vec<u8>, Attr)> {
    let mut out: Vec<(Vec<u8>, Attr)> = Vec::new();
    loop {
        let after = out.last().map(|(name, _)| name.clone());
        let page = workspace.readdir(dir, after.as_deref(), limit).unwrap();
        let last = page.len() < limit;
        out.extend(page.into_iter().map(|(name, attr)| (name.to_vec(), attr)));
        if last {
            return out;
        }
        assert!(out.len() < 100_000, "readdir does not end");
    }
}

/// Fail unless `names` are strictly increasing and are exactly `expected`.
fn assert_names(names: &[Vec<u8>], expected: &BTreeSet<Vec<u8>>) {
    let got: BTreeSet<Vec<u8>> = names.iter().cloned().collect();
    let missing: Vec<String> = expected.difference(&got).map(|n| show(n)).collect();
    let extra: Vec<String> = got.difference(expected).map(|n| show(n)).collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "{} names listed, {} expected; missing {missing:?}; unexpected {extra:?}",
        names.len(),
        expected.len()
    );
    assert!(
        names.windows(2).all(|pair| pair[0] < pair[1]),
        "names repeat or are out of bytewise order"
    );
}

/// A file and the bytes it should hold, checked after every change.
struct Model<'a> {
    workspace: &'a Workspace,
    ino: Ino,
    bytes: Vec<u8>,
}

impl Model<'_> {
    fn write(&mut self, offset: u64, data: &[u8]) {
        let written = self.workspace.write(self.ino, offset, data).unwrap();
        assert_eq!(written as usize, data.len());
        let end = offset as usize + data.len();
        if self.bytes.len() < end {
            self.bytes.resize(end, 0);
        }
        self.bytes[offset as usize..end].copy_from_slice(data);
        self.check();
    }

    fn truncate(&mut self, size: u64) {
        let attr = self.workspace.setattr(self.ino, Some(size), None).unwrap();
        assert_eq!(attr.size, size);
        self.bytes.resize(size as usize, 0);
        self.check();
    }

    fn check(&self) {
        let len = self.bytes.len() as u64;
        assert_eq!(self.workspace.getattr(self.ino).unwrap().size, len);
        assert_bytes(
            &read_all(self.workspace, self.ino),
            &self.bytes,
            "whole read",
        );
        for (offset, size) in [
            (0, 1),
            (len / 3, 4097),
            (len.saturating_sub(5), 10),
            (len, 10),
            (len + 7, 3),
        ] {
            let read = self.workspace.read(self.ino, offset, size).unwrap();
            let start = offset.min(len) as usize;
            let end = (offset + u64::from(size)).min(len) as usize;
            assert_bytes(
                &read,
                &self.bytes[start..end],
                &format!("read of {size} at {offset}"),
            );
        }
    }

    /// Check that the file at `path` of `tree` holds the model's bytes, as
    /// the profile's one canonical content.
    fn check_tree(&self, tree: &Tree, path: &Path) {
        assert_bytes(&tree.read(path).unwrap(), &self.bytes, "snapshot read");
        let canonical = file::store(&**tree.cas(), PROFILE, &self.bytes).unwrap();
        assert_eq!(tree.content(path).unwrap(), canonical);
    }
}

// 1. Writes, sparse writes, overwrites and truncation.

#[test]
fn writes_and_truncates_match_a_model() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[]);
    let workspace = workspace(&store, &origin);
    let ino = workspace
        .create(ROOT, b"f", FILE, None, Some(true))
        .unwrap()
        .ino;
    let mut model = Model {
        workspace: &workspace,
        ino,
        bytes: Vec::new(),
    };
    model.check();
    model.write(0, b"hello, world");
    // A write past the end leaves a gap that reads as zeros.
    model.write(100, b"sparse");
    // Overwrites in the middle, one reaching across the old end into the gap.
    model.write(5, b"XYZ");
    model.write(10, b"over the gap");
    // Truncate down, then extend: the extended region reads as zeros.
    model.truncate(8);
    model.truncate(64);
    // Truncate inside a written range, then write past the cut.
    model.write(20, &[7; 30]);
    model.truncate(35);
    model.write(40, b"after");
    model.truncate(42);
    model.truncate(45);
    // An empty write past the end does not extend the file.
    assert_eq!(workspace.write(ino, 1000, b"").unwrap(), 0);
    model.check();
    let tree = snapshot(&store, &workspace, 1);
    model.check_tree(&tree, &p("f"));

    // The same on top of the snapshot's base.
    model.write(2, b"base edit");
    model.truncate(16);
    model.truncate(50);
    model.write(48, b"end");
    model.write(60, b"gap");
    let tree = snapshot(&store, &workspace, 2);
    model.check_tree(&tree, &p("f"));

    // Truncate a base to nothing, write past the start, truncate again.
    model.truncate(0);
    model.write(3, b"x");
    let tree = snapshot(&store, &workspace, 3);
    model.check_tree(&tree, &p("f"));
    model.truncate(0);
    let tree = snapshot(&store, &workspace, 4);
    model.check_tree(&tree, &p("f"));
}

#[test]
fn writes_and_truncates_on_an_origin_file_match_a_model() {
    let (_dir, store) = open_store();
    let bytes: Vec<u8> = (0..5000u32).map(|i| (i % 253) as u8).collect();
    let origin = build(&store, &[("dir/f", &bytes)]);
    let workspace = workspace(&store, &origin);
    let dir = workspace.lookup(ROOT, b"dir").unwrap().ino;
    let ino = workspace.lookup(dir, b"f").unwrap().ino;
    let mut model = Model {
        workspace: &workspace,
        ino,
        bytes,
    };
    model.check();
    model.write(4990, b"0123456789abcdef");
    model.truncate(3000);
    model.truncate(4000);
    model.write(2990, b"across the cut");
    model.write(6000, b"far");
    let tree = snapshot(&store, &workspace, 1);
    model.check_tree(&tree, &p("dir/f"));

    // Back to the base length after a truncate: the cut range reads as
    // zeros, not as the base's bytes.
    let len = model.bytes.len() as u64;
    model.truncate(100);
    model.truncate(len);
    let tree = snapshot(&store, &workspace, 2);
    model.check_tree(&tree, &p("dir/f"));
    // The same length with writes only: the base overwritten in place.
    model.write(50, b"in place");
    model.write(len - 3, b"end");
    let tree = snapshot(&store, &workspace, 3);
    model.check_tree(&tree, &p("dir/f"));
}

#[test]
fn a_file_larger_than_a_chunk_matches_a_model() {
    let chunk = PROFILE.chunk_size();
    let (_dir, store) = open_store();
    let origin = build(&store, &[]);
    let workspace = workspace(&store, &origin);
    let ino = workspace
        .create(ROOT, b"big", FILE, None, Some(true))
        .unwrap()
        .ino;
    let mut model = Model {
        workspace: &workspace,
        ino,
        bytes: Vec::new(),
    };
    let pattern: Vec<u8> = (0..chunk + chunk / 2).map(|i| (i % 251) as u8).collect();
    for (index, piece) in pattern.chunks(256 * 1024).enumerate() {
        model.write(index as u64 * 256 * 1024, piece);
    }
    let tree = snapshot(&store, &workspace, 1);
    model.check_tree(&tree, &p("big"));

    // Edits near the start, across the chunk boundary and near the end.
    model.write(10, b"start");
    model.write(chunk - 3, b"across");
    let len = model.bytes.len() as u64;
    model.write(len - 4, b"end!");
    let tree = snapshot(&store, &workspace, 2);
    model.check_tree(&tree, &p("big"));

    // Grow past a second chunk, leaving a gap.
    model.write(2 * chunk + 100, b"tail");
    let tree = snapshot(&store, &workspace, 3);
    model.check_tree(&tree, &p("big"));

    // Truncate inside the second chunk, extend, and write in the cut range.
    model.truncate(chunk + 10);
    model.truncate(2 * chunk);
    model.write(chunk + 5, b"xx");
    let tree = snapshot(&store, &workspace, 4);
    model.check_tree(&tree, &p("big"));

    // Down to less than a chunk.
    model.truncate(1000);
    let tree = snapshot(&store, &workspace, 5);
    model.check_tree(&tree, &p("big"));
}

#[test]
fn an_origin_file_crossing_the_chunk_boundary_matches_a_model() {
    let chunk = PROFILE.chunk_size();
    let (_dir, store) = open_store();
    let bytes: Vec<u8> = (0..chunk + 4096).map(|i| (i % 241) as u8).collect();
    let origin = build(&store, &[("big", &bytes)]);
    let workspace = workspace(&store, &origin);
    let ino = workspace.lookup(ROOT, b"big").unwrap().ino;
    let mut model = Model {
        workspace: &workspace,
        ino,
        bytes,
    };
    // Exactly one chunk: one raw block.
    model.truncate(chunk);
    let tree = snapshot(&store, &workspace, 1);
    model.check_tree(&tree, &p("big"));
    // One byte past a chunk: an index again.
    model.write(chunk, b"!");
    let tree = snapshot(&store, &workspace, 2);
    model.check_tree(&tree, &p("big"));
    // Just under a chunk, then empty.
    model.truncate(chunk - 1);
    let tree = snapshot(&store, &workspace, 3);
    model.check_tree(&tree, &p("big"));
    model.truncate(0);
    let tree = snapshot(&store, &workspace, 4);
    model.check_tree(&tree, &p("big"));
    // Two full chunks of which only the last byte was written, then one
    // more by extending.
    model.write(2 * chunk - 1, b"z");
    let tree = snapshot(&store, &workspace, 5);
    model.check_tree(&tree, &p("big"));
    model.truncate(2 * chunk + 1);
    let tree = snapshot(&store, &workspace, 6);
    model.check_tree(&tree, &p("big"));
}

#[test]
fn offsets_past_2_63_are_invalid() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[]);
    let workspace = workspace(&store, &origin);
    let f = create_file(&workspace, ROOT, b"f", b"bytes");
    let before = revision(&workspace);
    let limit = 1u64 << 63;
    assert_err!(workspace.write(f, limit - 1, b"xy"), Error::Invalid { .. });
    assert_err!(workspace.write(f, u64::MAX, b"x"), Error::Invalid { .. });
    assert_err!(
        workspace.setattr(f, Some(limit), None),
        Error::Invalid { .. }
    );
    assert_eq!(revision(&workspace), before);
    assert_eq!(workspace.getattr(f).unwrap().size, 5);
    assert_eq!(read_all(&workspace, f), b"bytes");
}

// 2. Edits and cuts.

#[test]
fn a_snapshot_holds_edits_before_it_and_not_after() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[]);
    let workspace = workspace(&store, &origin);
    let ino = create_file(&workspace, ROOT, b"f", b"AAAA");
    let first = snapshot(&store, &workspace, 1);
    workspace.write(ino, 0, b"BBBB").unwrap();
    assert_eq!(first.read(&p("f")).unwrap(), "AAAA");
    assert_eq!(read_all(&workspace, ino), b"BBBB");
    let second = snapshot(&store, &workspace, 2);
    assert_eq!(second.read(&p("f")).unwrap(), "BBBB");
    // The first snapshot's tree is unchanged.
    assert_eq!(first.read(&p("f")).unwrap(), "AAAA");
}

#[test]
fn edits_racing_a_captured_cut_go_to_the_next_snapshot() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[("base.txt", b"base")]);
    let workspace = workspace(&store, &origin);
    let f = create_file(&workspace, ROOT, b"f", b"AAAAAAAAAA");
    let g = create_file(&workspace, ROOT, b"g", b"gggggggggg");
    let d = mkdir(&workspace, ROOT, b"d");
    create_file(&workspace, d, b"early", b"early");
    let request = SnapshotRequest {
        request_id: [1; 16],
        basis: Basis::Both,
        durability: Durability::Local,
    };
    let cut = workspace.capture(request).unwrap();
    assert_eq!(cut.state, CutState::Captured);
    assert_eq!(cut.revision, revision(&workspace));

    // Edits after the cut, before it is built and committed.
    workspace.rename(ROOT, b"d", ROOT, b"e", false).unwrap();
    create_file(&workspace, d, b"later", b"later");
    workspace.unlink(d, b"early", false).unwrap();
    workspace.write(f, 2, b"BBBB").unwrap();
    workspace.setattr(g, Some(3), None).unwrap();
    workspace.setattr(g, Some(5), None).unwrap();
    create_file(&workspace, ROOT, b"h", b"h");
    workspace
        .rename(ROOT, b"base.txt", ROOT, b"moved.txt", false)
        .unwrap();

    let Outcome::Committed(receipt) = workspace.snapshot(request).unwrap() else {
        panic!("a local snapshot is pending");
    };
    assert_eq!(receipt.cut, cut.revision);
    let first = Tree::open(store.cas().clone(), PROFILE, receipt.tree);
    let expected = build(
        &store,
        &[
            ("base.txt", b"base"),
            ("d/early", b"early"),
            ("f", b"AAAAAAAAAA"),
            ("g", b"gggggggggg"),
        ],
    );
    assert_same_tree(&first, &expected);

    // The live workspace has the later edits.
    assert_eq!(read_all(&workspace, f), b"AABBBBAAAA");
    assert_eq!(read_all(&workspace, g), b"ggg\0\0");
    assert_err!(workspace.lookup(ROOT, b"base.txt"), Error::NotFound);
    assert_eq!(
        read_all(
            &workspace,
            workspace.lookup(ROOT, b"moved.txt").unwrap().ino
        ),
        b"base"
    );

    assert_err!(workspace.lookup(ROOT, b"d"), Error::NotFound);
    assert_eq!(workspace.lookup(ROOT, b"e").unwrap().ino, d);
    assert_err!(workspace.lookup(d, b"early"), Error::NotFound);
    let second = snapshot(&store, &workspace, 2);
    let expected = build(
        &store,
        &[
            ("e/later", b"later"),
            ("f", b"AABBBBAAAA"),
            ("g", b"ggg\0\0"),
            ("h", b"h"),
            ("moved.txt", b"base"),
        ],
    );
    assert_same_tree(&second, &expected);
}

// 3. Rename.

#[test]
fn rename_a_file_over_a_file_replaces_it() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[]);
    let workspace = workspace(&store, &origin);
    let a = create_file(&workspace, ROOT, b"a", b"AAA");
    let b = create_file(&workspace, ROOT, b"b", b"BBB");
    workspace.rename(ROOT, b"a", ROOT, b"b", false).unwrap();
    assert_err!(workspace.lookup(ROOT, b"a"), Error::NotFound);
    assert_eq!(workspace.lookup(ROOT, b"b").unwrap().ino, a);
    assert_eq!(read_all(&workspace, a), b"AAA");
    let names: Vec<Vec<u8>> = read_dir_paged(&workspace, ROOT, 10)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(names, [b"b".to_vec()]);
    // The replaced file is held by its lookup, so it stays readable.
    assert_eq!(read_all(&workspace, b), b"BBB");
    let tree = snapshot(&store, &workspace, 1);
    assert_same_tree(&tree, &build(&store, &[("b", b"AAA")]));
}

#[test]
fn rename_a_directory_over_an_empty_directory_replaces_it() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[]);
    let workspace = workspace(&store, &origin);
    let d1 = mkdir(&workspace, ROOT, b"d1");
    create_file(&workspace, d1, b"x", b"X");
    mkdir(&workspace, ROOT, b"d2");
    workspace.rename(ROOT, b"d1", ROOT, b"d2", false).unwrap();
    assert_err!(workspace.lookup(ROOT, b"d1"), Error::NotFound);
    assert_eq!(workspace.lookup(ROOT, b"d2").unwrap().ino, d1);
    let x = workspace.lookup(d1, b"x").unwrap().ino;
    assert_eq!(read_all(&workspace, x), b"X");
    let tree = snapshot(&store, &workspace, 1);
    assert_same_tree(&tree, &build(&store, &[("d2/x", b"X")]));
}

#[test]
fn rename_a_directory_over_an_empty_origin_directory_replaces_it() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[("full/a", b"a")])
        .make_directory(&p("empty"))
        .unwrap();
    let workspace = workspace(&store, &origin);
    let full = workspace.lookup(ROOT, b"full").unwrap().ino;
    let empty = workspace.lookup(ROOT, b"empty").unwrap().ino;
    workspace
        .rename(ROOT, b"full", ROOT, b"empty", false)
        .unwrap();
    assert_eq!(workspace.lookup(ROOT, b"empty").unwrap().ino, full);
    assert_ne!(full, empty);
    assert_err!(workspace.lookup(ROOT, b"full"), Error::NotFound);
    let tree = snapshot(&store, &workspace, 1);
    assert_same_tree(&tree, &build(&store, &[("empty/a", b"a")]));
}

#[test]
fn rename_errors_change_nothing() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[]);
    let workspace = workspace(&store, &origin);
    let d = mkdir(&workspace, ROOT, b"d");
    let sub = mkdir(&workspace, d, b"sub");
    let full = mkdir(&workspace, ROOT, b"full");
    create_file(&workspace, full, b"inside", b"i");
    mkdir(&workspace, ROOT, b"empty");
    create_file(&workspace, ROOT, b"f", b"F");
    create_file(&workspace, ROOT, b"g", b"G");
    let before = revision(&workspace);
    let expected = snapshot(&store, &workspace, 1);

    // A directory over a non-empty directory.
    assert_err!(
        workspace.rename(ROOT, b"d", ROOT, b"full", false),
        Error::NotEmpty
    );
    // A file over a directory, and a directory over a file.
    assert_err!(
        workspace.rename(ROOT, b"f", ROOT, b"empty", false),
        Error::IsADirectory
    );
    assert_err!(
        workspace.rename(ROOT, b"empty", ROOT, b"f", false),
        Error::NotADirectory
    );
    // No replacing.
    assert_err!(
        workspace.rename(ROOT, b"f", ROOT, b"g", true),
        Error::Exists
    );
    assert_err!(
        workspace.rename(ROOT, b"d", ROOT, b"empty", true),
        Error::Exists
    );
    // A directory into itself or its own subdirectory.
    assert_err!(
        workspace.rename(ROOT, b"d", sub, b"d", false),
        Error::Invalid { .. }
    );
    assert_err!(
        workspace.rename(ROOT, b"d", d, b"d2", false),
        Error::Invalid { .. }
    );
    // A directory onto its own non-empty ancestor.
    assert_err!(
        workspace.rename(d, b"sub", ROOT, b"d", false),
        Error::NotEmpty
    );
    // A missing source, and a parent that is not a directory.
    assert_err!(
        workspace.rename(ROOT, b"missing", ROOT, b"m", false),
        Error::NotFound
    );
    let f = workspace.lookup(ROOT, b"f").unwrap().ino;
    assert_err!(
        workspace.rename(ROOT, b"g", f, b"g", false),
        Error::NotADirectory
    );

    assert_eq!(revision(&workspace), before);
    let tree = snapshot(&store, &workspace, 2);
    assert_same_tree(&tree, &expected);
}

#[test]
fn rename_to_the_same_name_is_a_no_op() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[("base", b"base")]);
    let workspace = workspace(&store, &origin);
    let f = create_file(&workspace, ROOT, b"f", b"F");
    let d = mkdir(&workspace, ROOT, b"d");
    let x = create_file(&workspace, d, b"x", b"X");
    let base = workspace.lookup(ROOT, b"base").unwrap().ino;
    for name in [&b"f"[..], b"d", b"base"] {
        workspace.rename(ROOT, name, ROOT, name, false).unwrap();
    }
    assert_eq!(workspace.lookup(ROOT, b"f").unwrap().ino, f);
    assert_eq!(workspace.lookup(ROOT, b"d").unwrap().ino, d);
    assert_eq!(workspace.lookup(d, b"x").unwrap().ino, x);
    assert_eq!(workspace.lookup(ROOT, b"base").unwrap().ino, base);
    assert_eq!(read_all(&workspace, f), b"F");
    let tree = snapshot(&store, &workspace, 1);
    assert_same_tree(
        &tree,
        &build(&store, &[("base", b"base"), ("d/x", b"X"), ("f", b"F")]),
    );
}

/// `rename` documents `Exists` when `no_replace` is set and the destination
/// exists, which is what Linux `renameat2(RENAME_NOREPLACE)` reports for a
/// rename of a name onto itself.
#[test]
fn rename_onto_itself_without_replacing_is_exists() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[]);
    let workspace = workspace(&store, &origin);
    create_file(&workspace, ROOT, b"f", b"F");
    assert_err!(
        workspace.rename(ROOT, b"f", ROOT, b"f", true),
        Error::Exists
    );
}

#[test]
fn rename_keeps_the_inode_number() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[("dir/base.txt", b"base")]);
    let workspace = workspace(&store, &origin);
    let f = create_file(&workspace, ROOT, b"f", b"one");
    let other = mkdir(&workspace, ROOT, b"other");
    workspace.rename(ROOT, b"f", other, b"g", false).unwrap();
    assert_eq!(workspace.getattr(f).unwrap().ino, f);
    workspace.write(f, 0, b"two").unwrap();
    let g = workspace.lookup(other, b"g").unwrap();
    assert_eq!(g.ino, f);
    assert_eq!(read_all(&workspace, g.ino), b"two");

    // The same for an origin file, before and after a snapshot.
    let dir = workspace.lookup(ROOT, b"dir").unwrap().ino;
    let base = workspace.lookup(dir, b"base.txt").unwrap().ino;
    workspace
        .rename(dir, b"base.txt", ROOT, b"moved.txt", false)
        .unwrap();
    snapshot(&store, &workspace, 1);
    workspace.write(base, 4, b"++").unwrap();
    let moved = workspace.lookup(ROOT, b"moved.txt").unwrap();
    assert_eq!(moved.ino, base);
    assert_eq!(read_all(&workspace, base), b"base++");
    let tree = snapshot(&store, &workspace, 2);
    let expected = Tree::empty(store.cas().clone(), PROFILE)
        .unwrap()
        .make_directory(&p("dir"))
        .unwrap()
        .write(&p("moved.txt"), b"base++", false)
        .unwrap()
        .write(&p("other/g"), b"two", false)
        .unwrap();
    assert_same_tree(&tree, &expected);
}

#[test]
fn renaming_an_origin_directory_moves_its_subtree() {
    let (_dir, store) = open_store();
    let origin = build(
        &store,
        &[
            ("README", b"r"),
            ("src/a.txt", b"a"),
            ("src/sub/b.txt", b"b"),
        ],
    )
    .write(&p("src/sub/run.sh"), b"#!/bin/sh\n", true)
    .unwrap();
    let workspace = workspace(&store, &origin);
    let src = workspace.lookup(ROOT, b"src").unwrap().ino;
    let dest = mkdir(&workspace, ROOT, b"dest");
    workspace
        .rename(ROOT, b"src", dest, b"moved", false)
        .unwrap();
    assert_err!(workspace.lookup(ROOT, b"src"), Error::NotFound);
    assert_eq!(workspace.lookup(dest, b"moved").unwrap().ino, src);
    let a = workspace.lookup(src, b"a.txt").unwrap().ino;
    assert_eq!(read_all(&workspace, a), b"a");
    let tree = snapshot(&store, &workspace, 1);
    let expected = origin.rename(&p("src"), &p("dest/moved")).unwrap();
    assert_same_tree(&tree, &expected);

    // Edits under the moved directory, in the layer after the snapshot.
    let sub = workspace.lookup(src, b"sub").unwrap().ino;
    let b = workspace.lookup(sub, b"b.txt").unwrap().ino;
    workspace.write(b, 1, b"++").unwrap();
    create_file(&workspace, sub, b"new.txt", b"new");
    workspace
        .rename(sub, b"run.sh", dest, b"run.sh", false)
        .unwrap();
    let tree = snapshot(&store, &workspace, 2);
    let expected = expected
        .write(&p("dest/moved/sub/b.txt"), b"b++", false)
        .unwrap()
        .write(&p("dest/moved/sub/new.txt"), b"new", false)
        .unwrap()
        .rename(&p("dest/moved/sub/run.sh"), &p("dest/run.sh"))
        .unwrap();
    assert_same_tree(&tree, &expected);
}

#[test]
fn renames_swap_and_move_origin_entries_between_directories() {
    let (_dir, store) = open_store();
    let origin = build(
        &store,
        &[
            ("x/a", b"xa"),
            ("x/b", b"xb"),
            ("y/a", b"ya"),
            ("y/c", b"yc"),
        ],
    )
    .insert(&p("y/l"), Entry::symlink("a"))
    .unwrap();
    let workspace = workspace(&store, &origin);
    let x = workspace.lookup(ROOT, b"x").unwrap().ino;
    let y = workspace.lookup(ROOT, b"y").unwrap().ino;
    // Swap x/a and y/a through a temporary name.
    workspace.rename(x, b"a", ROOT, b"tmp", false).unwrap();
    workspace.rename(y, b"a", x, b"a", false).unwrap();
    workspace.rename(ROOT, b"tmp", y, b"a", false).unwrap();
    // Move a file and a symlink across, and swap the directories' names.
    workspace.rename(x, b"b", y, b"b", false).unwrap();
    workspace.rename(y, b"l", x, b"l", false).unwrap();
    workspace.rename(ROOT, b"x", ROOT, b"tmp", false).unwrap();
    workspace.rename(ROOT, b"y", ROOT, b"x", false).unwrap();
    workspace.rename(ROOT, b"tmp", ROOT, b"y", false).unwrap();
    let read = |path: &str| read_all(&workspace, workspace.resolve(&p(path)).unwrap().ino);
    assert_eq!(read("y/a"), b"ya");
    assert_eq!(read("x/a"), b"xa");
    assert_eq!(read("x/b"), b"xb");
    let l = workspace.resolve(&p("y/l")).unwrap();
    assert_eq!(l.kind, Kind::Symlink);
    assert_eq!(workspace.readlink(l.ino).unwrap(), "a");
    let tree = snapshot(&store, &workspace, 1);
    let expected = build(
        &store,
        &[
            ("x/a", b"xa"),
            ("x/b", b"xb"),
            ("x/c", b"yc"),
            ("y/a", b"ya"),
        ],
    )
    .insert(&p("y/l"), Entry::symlink("a"))
    .unwrap();
    assert_same_tree(&tree, &expected);
    // The symlink is still one once its layer is folded. The directory
    // first named `x` is now `y`.
    assert_eq!(workspace.readlink(l.ino).unwrap(), "a");
    workspace.rename(x, b"l", ROOT, b"l", false).unwrap();
    let tree = snapshot(&store, &workspace, 2);
    let expected = expected.rename(&p("y/l"), &p("l")).unwrap();
    assert_same_tree(&tree, &expected);
    // A folded base file over another, across directories: `x/c` (in the
    // directory first named `y`) replaces `y/a`.
    workspace.rename(y, b"c", x, b"a", false).unwrap();
    assert_eq!(read("y/a"), b"yc");
    assert_err!(workspace.resolve(&p("x/c")), Error::NotFound);
    let tree = snapshot(&store, &workspace, 3);
    let expected = expected.rename(&p("x/c"), &p("y/a")).unwrap();
    assert_same_tree(&tree, &expected);
}

#[test]
fn renaming_an_origin_directory_and_editing_under_it_in_one_layer() {
    let (_dir, store) = open_store();
    let origin = build(
        &store,
        &[("a/b/c.txt", b"c"), ("a/b/d.txt", b"d"), ("x/y.txt", b"y")],
    );
    let workspace = workspace(&store, &origin);
    let a = workspace.lookup(ROOT, b"a").unwrap().ino;
    let b = workspace.lookup(a, b"b").unwrap().ino;
    let c = workspace.lookup(b, b"c.txt").unwrap().ino;
    workspace.rename(ROOT, b"a", ROOT, b"z", false).unwrap();
    workspace.write(c, 1, b"!").unwrap();
    let x = workspace.lookup(ROOT, b"x").unwrap().ino;
    workspace.rename(x, b"y.txt", b, b"y.txt", false).unwrap();
    workspace.rename(ROOT, b"x", b, b"x", false).unwrap();
    let tree = snapshot(&store, &workspace, 1);
    let expected = build(
        &store,
        &[
            ("z/b/c.txt", b"c!"),
            ("z/b/d.txt", b"d"),
            ("z/b/y.txt", b"y"),
        ],
    )
    .make_directory(&p("z/b/x"))
    .unwrap();
    assert_same_tree(&tree, &expected);
}

/// A directory whose first origin entry is gone but which still holds
/// others is not empty.
#[test]
fn rename_over_a_partly_emptied_origin_directory_is_not_empty() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[("full/a", b"a"), ("full/b", b"b")]);
    let workspace = workspace(&store, &origin);
    let full = workspace.lookup(ROOT, b"full").unwrap().ino;
    workspace.unlink(full, b"a", false).unwrap();
    mkdir(&workspace, ROOT, b"d");
    assert_err!(
        workspace.rename(ROOT, b"d", ROOT, b"full", false),
        Error::NotEmpty
    );
    let tree = snapshot(&store, &workspace, 1);
    assert_eq!(tree.read(&p("full/b")).unwrap(), "b");
}

// 4. Unlink and rmdir.

#[test]
fn directory_link_counts_follow_basis_and_journal_bindings() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[("left/basis/nested/file", b"basis")])
        .make_directory(&p("right"))
        .unwrap();
    let ws = workspace(&store, &origin);
    let left = ws.lookup(ROOT, b"left").unwrap().ino;
    let right = ws.lookup(ROOT, b"right").unwrap().ino;
    let links = |ino| ws.directory_link_count(ino).unwrap();

    assert_eq!((links(ROOT), links(left), links(right)), (4, 3, 2));
    let basis = ws.lookup(left, b"basis").unwrap().ino;
    let nested = ws.lookup(basis, b"nested").unwrap().ino;
    assert_eq!((links(basis), links(nested)), (3, 2));

    let added = mkdir(&ws, left, b"added");
    assert_eq!((links(left), links(added)), (4, 2));
    ws.rename(left, b"basis", right, b"moved", false).unwrap();
    assert_eq!((links(left), links(right), links(basis)), (3, 3, 3));
    ws.unlink(left, b"added", true).unwrap();
    assert_eq!((links(left), links(added)), (2, 0));

    let victim = mkdir(&ws, right, b"victim");
    mkdir(&ws, left, b"replacement");
    assert_eq!((links(left), links(right), links(victim)), (3, 4, 2));
    ws.rename(left, b"replacement", right, b"victim", false)
        .unwrap();
    assert_eq!((links(left), links(right), links(victim)), (2, 4, 0));

    let start = revision(&ws);
    assert_err!(
        ws.apply(ApplyRequest {
            request_id: [20; 16],
            expected_revision: start,
            edits: vec![
                ApplyEdit::Mkdir {
                    path: p("left/rolled-back")
                },
                ApplyEdit::Remove { path: p("missing") },
            ],
        }),
        Error::NotFound
    );
    assert_eq!((links(left), links(right)), (2, 4));
    ws.apply(ApplyRequest {
        request_id: [21; 16],
        expected_revision: start,
        edits: vec![ApplyEdit::Rename {
            from: p("right/moved"),
            to: p("left/basis"),
        }],
    })
    .unwrap();
    assert_eq!((links(left), links(right), links(basis)), (3, 3, 3));

    snapshot(&store, &ws, 22);
    assert_eq!((links(left), links(right), links(basis)), (3, 3, 3));
    mkdir(&ws, left, b"after-fold");
    ws.close_clean().unwrap();
    let reopened = store.open_workspace(WorkspaceId::from_u64(1)).unwrap();
    assert_eq!(reopened.directory_link_count(ROOT).unwrap(), 4);
    for (dir, expected) in [("left", 4), ("right", 3), ("left/basis", 3)] {
        let ino = reopened.resolve(&p(dir)).unwrap().ino;
        assert_eq!(
            reopened.directory_link_count(ino).unwrap(),
            expected,
            "{dir}"
        );
    }
}

#[test]
fn unlink_and_rmdir_check_the_kind_and_emptiness() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[("base/x", b"x")]);
    let workspace = workspace(&store, &origin);
    let d = mkdir(&workspace, ROOT, b"d");
    create_file(&workspace, d, b"inside", b"i");
    create_file(&workspace, ROOT, b"f", b"F");
    let before = revision(&workspace);
    assert_err!(workspace.unlink(ROOT, b"d", false), Error::IsADirectory);
    assert_err!(workspace.unlink(ROOT, b"f", true), Error::NotADirectory);
    assert_err!(workspace.unlink(ROOT, b"d", true), Error::NotEmpty);
    assert_err!(workspace.unlink(ROOT, b"base", true), Error::NotEmpty);
    assert_err!(workspace.unlink(ROOT, b"missing", false), Error::NotFound);
    assert_eq!(revision(&workspace), before);

    workspace.unlink(d, b"inside", false).unwrap();
    workspace.unlink(ROOT, b"d", true).unwrap();
    workspace.unlink(ROOT, b"f", false).unwrap();
    for name in [&b"d"[..], b"f"] {
        assert_err!(workspace.lookup(ROOT, name), Error::NotFound);
        assert_err!(workspace.unlink(ROOT, name, false), Error::NotFound);
    }
    let tree = snapshot(&store, &workspace, 1);
    assert_same_tree(&tree, &origin);
}

#[test]
fn rmdir_of_an_origin_directory_emptied_of_its_entries() {
    let (_dir, store) = open_store();
    let origin = build(
        &store,
        &[
            ("keep", b"k"),
            ("old/a", b"a"),
            ("old/b", b"b"),
            ("old/c", b"c"),
        ],
    );
    let workspace = workspace(&store, &origin);
    let old = workspace.lookup(ROOT, b"old").unwrap().ino;
    for name in [&b"a"[..], b"b", b"c"] {
        workspace.unlink(old, name, false).unwrap();
        assert_err!(workspace.lookup(old, name), Error::NotFound);
    }
    workspace.unlink(ROOT, b"old", true).unwrap();
    assert_err!(workspace.lookup(ROOT, b"old"), Error::NotFound);
    let tree = snapshot(&store, &workspace, 1);
    assert_same_tree(&tree, &build(&store, &[("keep", b"k")]));
}

/// An origin directory that still holds an entry is not empty, whichever of
/// its entries were unlinked.
#[test]
fn rmdir_of_a_partly_emptied_origin_directory_is_not_empty() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[("old/a", b"a"), ("old/b", b"b"), ("old/c", b"c")]);
    let workspace = workspace(&store, &origin);
    let old = workspace.lookup(ROOT, b"old").unwrap().ino;
    workspace.unlink(old, b"a", false).unwrap();
    assert_err!(workspace.unlink(ROOT, b"old", true), Error::NotEmpty);
    let tree = snapshot(&store, &workspace, 1);
    assert_same_tree(&tree, &build(&store, &[("old/b", b"b"), ("old/c", b"c")]));
}

#[test]
fn an_open_file_stays_usable_after_unlink() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[("base.txt", b"base")]);
    let workspace = workspace(&store, &origin);
    let f = workspace
        .create(ROOT, b"f", FILE, None, Some(true))
        .unwrap()
        .ino;
    workspace.write(f, 0, b"before").unwrap();
    let base = workspace.lookup(ROOT, b"base.txt").unwrap().ino;
    workspace.open(base, true).unwrap();
    workspace.unlink(ROOT, b"f", false).unwrap();
    workspace.unlink(ROOT, b"base.txt", false).unwrap();
    for name in [&b"f"[..], b"base.txt"] {
        assert_err!(workspace.lookup(ROOT, name), Error::NotFound);
    }

    // Readable and writable through the handles.
    assert_eq!(read_all(&workspace, f), b"before");
    workspace.write(f, 6, b"+after").unwrap();
    assert_eq!(read_all(&workspace, f), b"before+after");
    workspace.write(base, 0, b"BA").unwrap();
    assert_eq!(read_all(&workspace, base), b"BAse");

    // No path in the next snapshot, and still usable after it.
    let tree = snapshot(&store, &workspace, 1);
    assert_same_tree(&tree, &build(&store, &[]));
    assert_eq!(read_all(&workspace, f), b"before+after");
    workspace.setattr(f, Some(3), None).unwrap();
    workspace.write(f, 5, b"!").unwrap();
    assert_eq!(read_all(&workspace, f), b"bef\0\0!");
    assert_eq!(workspace.getattr(f).unwrap().size, 6);
    assert_eq!(read_all(&workspace, base), b"BAse");
    let tree = snapshot(&store, &workspace, 2);
    assert_same_tree(&tree, &build(&store, &[]));
    assert_eq!(read_all(&workspace, f), b"bef\0\0!");
    workspace.close(f);
    workspace.close(base);
}

#[test]
fn an_unlinked_file_is_dropped_once_released() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[]);
    let workspace = workspace(&store, &origin);
    let f = create_file(&workspace, ROOT, b"f", b"bytes");
    workspace.unlink(ROOT, b"f", false).unwrap();
    assert_eq!(read_all(&workspace, f), b"bytes");
    // The create took one lookup reference and no handle.
    workspace.forget(f, 1);
    snapshot(&store, &workspace, 1);
    assert_err!(workspace.getattr(f), Error::Stale { ino } if ino == f);
    assert_err!(workspace.read(f, 0, 10), Error::Stale { .. });
}

// 5. Readdir.

#[test]
fn listing_versions_follow_binding_edits_not_content_or_representation() {
    let (_dir, store) = open_store();
    let ws = workspace(&store, &build(&store, &[("d/a", b"x"), ("d/c", b"c")]));
    let d = ws.lookup(ROOT, b"d").unwrap().ino;
    let (v, page) = ws.readdir_versioned(d, None, 1, None).unwrap();
    let after = Some(page[0].0.as_ref());
    ws.write(page[0].1.ino, 0, b"y").unwrap();
    ws.rename(ROOT, b"d", ROOT, b"moved", false).unwrap();
    snapshot(&store, &ws, 7);
    assert_eq!(
        ws.readdir_versioned(d, after, 1, Some(v)).unwrap().1[0]
            .0
            .as_ref(),
        b"c"
    );
    ws.unlink(d, b"a", false).unwrap();
    create_file(&ws, d, b"0", b"");
    create_file(&ws, d, b"b", b"");
    assert_err!(
        ws.readdir_versioned(d, after, 3, Some(v)),
        Error::Conflict { .. }
    );
    let (v2, suffix) = ws.readdir_versioned(d, after, 3, None).unwrap();
    assert_ne!(v, v2);
    assert_eq!(
        suffix.iter().map(|e| e.0.as_ref()).collect::<Vec<_>>(),
        [b"b", b"c"]
    );
}

#[test]
fn readdir_pages_through_new_entries() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[]);
    let workspace = workspace(&store, &origin);
    let d = mkdir(&workspace, ROOT, b"d");
    let mut expected = BTreeSet::new();
    for i in 0..60u32 {
        let name = format!("n{:02}", (i * 37) % 60).into_bytes();
        create_file(&workspace, d, &name, b"");
        expected.insert(name);
    }
    for name in [&b"\xff\xfe"[..], b"\x80", b"caf\xe9", b"A"] {
        create_file(&workspace, d, name, b"");
        expected.insert(name.to_vec());
    }
    for name in [&b"n00"[..], b"n17", b"n59"] {
        workspace.unlink(d, name, false).unwrap();
        expected.remove(name);
    }
    workspace.rename(d, b"n30", d, b"m30", false).unwrap();
    expected.remove(&b"n30"[..]);
    expected.insert(b"m30".to_vec());
    let paged = read_dir_paged(&workspace, d, 7);
    let names: Vec<Vec<u8>> = paged.iter().map(|(name, _)| name.clone()).collect();
    assert_names(&names, &expected);
    for (name, attr) in &paged {
        assert_eq!(workspace.lookup(d, name).unwrap(), *attr);
    }

    // The cursor stays valid when its name is removed between pages.
    let page = workspace.readdir(d, None, 7).unwrap();
    let cursor = page.last().unwrap().0.clone();
    workspace.unlink(d, &cursor, false).unwrap();
    expected.remove(&cursor[..]);
    let rest = workspace.readdir(d, Some(&cursor), 1000).unwrap();
    let mut names: Vec<Vec<u8>> = page[..6].iter().map(|(name, _)| name.to_vec()).collect();
    names.extend(rest.iter().map(|(name, _)| name.to_vec()));
    assert_names(&names, &expected);

    // The snapshot holds the same names, bytes as they are.
    let tree = snapshot(&store, &workspace, 1);
    let listed: Vec<Vec<u8>> = tree
        .list(&p("d"), None, 1000)
        .unwrap()
        .into_iter()
        .map(|(name, _)| name.to_vec())
        .collect();
    assert_names(&listed, &expected);
}

#[test]
fn readdir_lists_every_entry_of_a_small_origin_directory() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[("a", b"a"), ("b", b"b"), ("c", b"c")]);
    let workspace = workspace(&store, &origin);
    let names: Vec<Vec<u8>> = workspace
        .readdir(ROOT, None, 100)
        .unwrap()
        .into_iter()
        .map(|(name, _)| name.to_vec())
        .collect();
    assert_eq!(names, [b"a".to_vec(), b"b".to_vec(), b"c".to_vec()]);
}

/// A large origin directory edited at the workspace root.
struct Large {
    workspace: Workspace,
    /// The origin's names.
    base: BTreeSet<Vec<u8>>,
    /// The names the root holds now.
    expected: BTreeSet<Vec<u8>>,
    /// The names of the two directories; the rest are files.
    dirs: [Vec<u8>; 2],
}

/// An origin of 604 entries at the root, edited with removals (the first and
/// last names, names at base page boundaries and every 37th), creations
/// (some not UTF-8), renames (one over a base name) and a name removed and
/// created again.
fn large_directory(store: &Store) -> Large {
    let cas = store.cas().clone();
    let content = file::store(&*cas, PROFILE, b"x").unwrap();
    let empty = Tree::empty(cas.clone(), PROFILE).unwrap().root();
    let mut base: BTreeSet<Vec<u8>> = (0..600).map(|i| format!("e{i:03}").into_bytes()).collect();
    base.extend([
        b"\xff\x01".to_vec(),
        b"\x80".to_vec(),
        b"e0\xfe".to_vec(),
        b"E".to_vec(),
    ]);
    let dirs = [b"e100".to_vec(), b"e450".to_vec()];
    let entries = base.iter().map(|name| {
        let entry = match dirs.contains(name) {
            true => Entry::directory(empty),
            false => Entry::file(content),
        };
        (Path::from_names([name]).unwrap(), entry)
    });
    let origin = Tree::build(cas.clone(), PROFILE, entries).unwrap();
    let workspace = workspace(store, &origin);
    let mut expected = base.clone();
    let removed = [0, 1, 255, 256, 257, 511, 512, 599]
        .into_iter()
        .chain((3..600).step_by(37));
    for i in removed {
        let name = format!("e{i:03}").into_bytes();
        workspace.unlink(ROOT, &name, false).unwrap();
        expected.remove(&name);
    }
    for name in [
        &b"A"[..],
        b"e000a",
        b"e2555",
        b"e599z",
        b"zzz",
        b"\xfe\x01",
        b"e1\x80",
    ] {
        create_file(&workspace, ROOT, name, b"new");
        expected.insert(name.to_vec());
    }
    for (from, to) in [(&b"e010"[..], &b"e010-renamed"[..]), (b"e300", b"zz-moved")] {
        workspace.rename(ROOT, from, ROOT, to, false).unwrap();
        expected.remove(from);
        expected.insert(to.to_vec());
    }
    create_file(&workspace, ROOT, b"new", b"over");
    workspace
        .rename(ROOT, b"new", ROOT, b"e400", false)
        .unwrap();
    workspace.unlink(ROOT, b"e020", false).unwrap();
    create_file(&workspace, ROOT, b"e020", b"again");
    Large {
        workspace,
        base,
        expected,
        dirs,
    }
}

#[test]
fn a_large_origin_directory_with_edits_snapshots_every_name() {
    let (_dir, store) = open_store();
    let large = large_directory(&store);
    let workspace = &large.workspace;
    let check = || {
        for name in &large.expected {
            let attr = workspace.lookup(ROOT, name).unwrap();
            let directory = large.dirs.contains(name);
            assert_eq!(attr.kind == Kind::Directory, directory, "{}", show(name));
        }
        for name in large.base.difference(&large.expected) {
            assert_err!(workspace.lookup(ROOT, name), Error::NotFound);
        }
    };
    check();
    let tree = snapshot(&store, workspace, 1);
    let listed: BTreeSet<Vec<u8>> = tree
        .list(&Path::root(), None, 10_000)
        .unwrap()
        .into_iter()
        .map(|(name, _)| name.to_vec())
        .collect();
    assert_eq!(listed, large.expected);
    assert_eq!(tree.read(&p("e400")).unwrap(), "over");
    assert_eq!(tree.read(&p("e020")).unwrap(), "again");
    assert_eq!(tree.read(&p("zz-moved")).unwrap(), "x");
    let name = Path::from_names([&b"\xfe\x01"[..]]).unwrap();
    assert_eq!(tree.read(&name).unwrap(), "new");
    // Once the edits are folded into the base.
    check();
}

#[test]
fn readdir_pages_through_a_large_origin_directory_with_edits() {
    let (_dir, store) = open_store();
    let large = large_directory(&store);
    let check = |workspace: &Workspace| {
        let paged = read_dir_paged(workspace, ROOT, 7);
        let names: Vec<Vec<u8>> = paged.iter().map(|(name, _)| name.clone()).collect();
        assert_names(&names, &large.expected);
        for (name, attr) in &paged {
            assert_eq!(workspace.lookup(ROOT, name).unwrap(), *attr);
            let directory = large.dirs.contains(name);
            assert_eq!(attr.kind == Kind::Directory, directory, "{}", show(name));
        }
        let whole: Vec<Vec<u8>> = workspace
            .readdir(ROOT, None, 10_000)
            .unwrap()
            .into_iter()
            .map(|(name, _)| name.to_vec())
            .collect();
        assert_eq!(whole, names);
    };
    check(&large.workspace);
    snapshot(&store, &large.workspace, 1);
    // Once the edits are folded into the base.
    check(&large.workspace);
}

// 6. Names and symlinks.

#[test]
fn names_are_checked() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[]);
    let workspace = workspace(&store, &origin);
    create_file(&workspace, ROOT, b"ok", b"");
    let before = revision(&workspace);
    for bad in [&b""[..], b".", b"..", b"a/b", b"/", b"a\0b", b"\0"] {
        let name = show(bad);
        for kind in [FILE, Kind::Directory] {
            match workspace.create(ROOT, bad, kind, None, None) {
                Err(Error::Invalid { .. }) => {}
                other => panic!("create {name:?}: {other:?}"),
            }
        }
        match workspace.lookup(ROOT, bad) {
            Err(Error::Invalid { .. }) => {}
            other => panic!("lookup {name:?}: {other:?}"),
        }
        match workspace.rename(ROOT, b"ok", ROOT, bad, false) {
            Err(Error::Invalid { .. }) => {}
            other => panic!("rename to {name:?}: {other:?}"),
        }
        match workspace.unlink(ROOT, bad, false) {
            Err(Error::Invalid { .. }) => {}
            other => panic!("unlink {name:?}: {other:?}"),
        }
    }
    let long = [b'n'; 256];
    assert_err!(
        workspace.create(ROOT, &long, FILE, None, None),
        Error::NameTooLong
    );
    assert_err!(workspace.lookup(ROOT, &long), Error::NameTooLong);
    assert_err!(
        workspace.rename(ROOT, b"ok", ROOT, &long, false),
        Error::NameTooLong
    );
    assert_eq!(revision(&workspace), before);

    let longest = [b'n'; 255];
    let ino = create_file(&workspace, ROOT, &longest, b"longest");
    assert_eq!(workspace.lookup(ROOT, &longest).unwrap().ino, ino);
    let tree = snapshot(&store, &workspace, 1);
    let path = Path::from_names([&longest[..]]).unwrap();
    assert_eq!(tree.read(&path).unwrap(), "longest");
}

#[test]
fn symlinks_round_trip_and_targets_are_checked() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[]);
    let workspace = workspace(&store, &origin);
    let symlink = Kind::Symlink;
    assert_err!(
        workspace.create(ROOT, b"l", symlink, Some(&[b't'; 4096]), None),
        Error::NameTooLong
    );
    assert_err!(
        workspace.create(ROOT, b"l", symlink, Some(b""), None),
        Error::Invalid { .. }
    );
    assert_err!(
        workspace.create(ROOT, b"l", symlink, Some(b"a\0b"), None),
        Error::Invalid { .. }
    );
    assert_err!(
        workspace.create(ROOT, b"l", symlink, None, None),
        Error::Invalid { .. }
    );
    assert_err!(
        workspace.create(ROOT, b"l", FILE, Some(b"target"), None),
        Error::Invalid { .. }
    );
    assert_err!(workspace.lookup(ROOT, b"l"), Error::NotFound);

    let target = b"../some/where \xff";
    let l = workspace
        .create(ROOT, b"l", symlink, Some(target), None)
        .unwrap();
    assert_eq!(l.kind, Kind::Symlink);
    assert_eq!(l.size, target.len() as u64);
    assert_eq!(workspace.readlink(l.ino).unwrap(), &target[..]);
    assert_eq!(workspace.lookup(ROOT, b"l").unwrap(), l);
    let longest = vec![b't'; 4095];
    let long = workspace
        .create(ROOT, b"long", symlink, Some(&longest), None)
        .unwrap();
    assert_eq!(workspace.readlink(long.ino).unwrap(), longest);
    // A symlink is not a regular file, and has no executable bit.
    assert_err!(workspace.read(l.ino, 0, 10), Error::Invalid { .. });
    assert_err!(workspace.write(l.ino, 0, b"x"), Error::Invalid { .. });
    assert_err!(
        workspace.setattr(l.ino, Some(0), None),
        Error::Invalid { .. }
    );
    let chmod = workspace.setattr(l.ino, None, Some(true)).unwrap();
    assert!(chmod.ctime > l.ctime);
    assert_eq!(
        chmod,
        Attr {
            ctime: chmod.ctime,
            ..l
        }
    );

    let tree = snapshot(&store, &workspace, 1);
    assert_eq!(
        tree.lookup(&p("l")).unwrap(),
        Some(Entry::symlink(&target[..]))
    );
    assert_eq!(
        tree.lookup(&p("long")).unwrap(),
        Some(Entry::symlink(longest.clone()))
    );
    // Still a symlink after its layer is folded into the base.
    assert_eq!(workspace.readlink(l.ino).unwrap(), &target[..]);
    assert_eq!(workspace.getattr(l.ino).unwrap(), chmod);
}

// 7. The executable bit.

#[test]
fn the_executable_bit_is_a_file_attribute() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[("plain", b"p")])
        .write(&p("tool"), b"#!", true)
        .unwrap();
    let workspace = workspace(&store, &origin);
    let f = create_file(&workspace, ROOT, b"f", b"#!/bin/sh\n");
    let attr = workspace.setattr(f, None, Some(true)).unwrap();
    assert_eq!(attr.kind, Kind::File { executable: true });
    assert_eq!(
        workspace.getattr(f).unwrap().kind,
        Kind::File { executable: true }
    );
    let made = workspace
        .create(ROOT, b"made", Kind::File { executable: true }, None, None)
        .unwrap();
    assert_eq!(made.kind, Kind::File { executable: true });
    let tool = workspace.lookup(ROOT, b"tool").unwrap();
    assert_eq!(tool.kind, Kind::File { executable: true });
    workspace.setattr(tool.ino, None, Some(false)).unwrap();
    let plain = workspace.lookup(ROOT, b"plain").unwrap();
    assert_eq!(plain.kind, FILE);
    workspace.setattr(plain.ino, None, Some(true)).unwrap();

    // The executable bit is ignored on a directory, but the edit updates ctime.
    let d = mkdir(&workspace, ROOT, b"d");
    let before = workspace.getattr(d).unwrap();
    let attr = workspace.setattr(d, None, Some(true)).unwrap();
    assert_eq!(attr.kind, Kind::Directory);
    assert_eq!(attr.mtime, before.mtime);
    assert!(attr.ctime > before.ctime);
    assert_eq!(workspace.getattr(d).unwrap(), attr);

    let tree = snapshot(&store, &workspace, 1);
    let executable = |path: &str| match tree.lookup(&p(path)).unwrap() {
        Some(Entry::File { executable, .. }) => executable,
        other => panic!("{path}: {other:?}"),
    };
    assert!(executable("f"));
    assert!(executable("made"));
    assert!(executable("plain"));
    assert!(!executable("tool"));
    assert!(tree.lookup(&p("d")).unwrap().unwrap().is_directory());
    assert_eq!(tree.read(&p("f")).unwrap(), "#!/bin/sh\n");

    workspace.setattr(f, None, Some(false)).unwrap();
    let tree = snapshot(&store, &workspace, 2);
    assert_eq!(
        tree.lookup(&p("f")).unwrap(),
        Some(Entry::file(
            file::store(&**store.cas(), PROFILE, b"#!/bin/sh\n").unwrap()
        ))
    );
}

// 8. Read-only workspaces.

#[test]
fn a_read_only_workspace_refuses_every_edit() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[("d/x", b"x"), ("f", b"bytes")])
        .insert(&p("l"), Entry::symlink("f"))
        .unwrap();
    let workspace = store
        .create(WorkspaceId::from_u64(1), PROFILE, origin.root(), false)
        .unwrap();
    assert!(!workspace.info().unwrap().writable);

    // Reads work.
    let f = workspace.lookup(ROOT, b"f").unwrap();
    assert_eq!(read_all(&workspace, f.ino), b"bytes");
    let d = workspace.lookup(ROOT, b"d").unwrap().ino;
    let l = workspace.lookup(ROOT, b"l").unwrap().ino;
    assert_eq!(workspace.readlink(l).unwrap(), "f");
    assert_eq!(workspace.resolve(&p("d/x")).unwrap().size, 1);
    let first = workspace.readdir(ROOT, None, 1).unwrap();
    assert_eq!(first[0].0, "d");
    assert_eq!(workspace.getattr(f.ino).unwrap(), f);
    workspace.open(f.ino, false).unwrap();
    workspace.close(f.ino);
    workspace.fsync(f.ino).unwrap();

    let read_only = |result: Result<(), Error>, what: &str| match result {
        Err(error @ Error::ReadOnly) => assert_eq!(error.errno(), 30),
        other => panic!("{what}: {other:?}"),
    };
    read_only(
        workspace.create(ROOT, b"n", FILE, None, None).map(drop),
        "create a file",
    );
    read_only(
        workspace
            .create(ROOT, b"n", Kind::Directory, None, None)
            .map(drop),
        "create a directory",
    );
    read_only(
        workspace
            .create(ROOT, b"n", Kind::Symlink, Some(b"t"), None)
            .map(drop),
        "create a symlink",
    );
    read_only(workspace.write(f.ino, 0, b"x").map(drop), "write");
    read_only(workspace.write(f.ino, 0, b"").map(drop), "empty write");
    read_only(
        workspace.setattr(f.ino, Some(1), None).map(drop),
        "truncate",
    );
    read_only(
        workspace.setattr(f.ino, None, Some(true)).map(drop),
        "chmod",
    );
    read_only(workspace.open(f.ino, true), "open for writing");
    read_only(workspace.rename(ROOT, b"f", ROOT, b"g", false), "rename");
    read_only(workspace.unlink(ROOT, b"f", false), "unlink");
    read_only(workspace.unlink(d, b"x", false), "unlink in a directory");
    read_only(
        workspace
            .apply(ApplyRequest {
                request_id: [1; 16],
                expected_revision: 0,
                edits: vec![ApplyEdit::Mkdir { path: p("m") }],
            })
            .map(drop),
        "apply",
    );
    read_only(
        workspace
            .snapshot(SnapshotRequest {
                request_id: [1; 16],
                basis: Basis::Both,
                durability: Durability::Local,
            })
            .map(drop),
        "snapshot",
    );
    assert_eq!(revision(&workspace), 0);
    assert_eq!(read_all(&workspace, f.ino), b"bytes");
    assert_err!(workspace.lookup(ROOT, b"n"), Error::NotFound);
    assert_eq!(workspace.pending().unwrap(), None);
}

// 9. The workspace lock.

#[test]
fn an_open_workspace_is_locked() {
    let (dir, store) = open_store();
    let origin = build(&store, &[]);
    let id = WorkspaceId::from_u64(1);
    let workspace = workspace(&store, &origin);
    let fence = workspace.info().unwrap().fence;
    assert_err!(store.open_workspace(id).map(drop), Error::Locked);
    // Another store on the same directory, as another process would open.
    let other = Store::open(dir.path(), None).unwrap();
    assert_err!(other.open_workspace(id).map(drop), Error::Locked);
    // The holder still works.
    let f = create_file(&workspace, ROOT, b"f", b"still mine");
    assert_eq!(read_all(&workspace, f), b"still mine");

    drop(workspace);
    let workspace = other.open_workspace(id).unwrap();
    assert!(workspace.info().unwrap().fence > fence);
    let f = workspace.lookup(ROOT, b"f").unwrap().ino;
    assert_eq!(read_all(&workspace, f), b"still mine");
    workspace.write(f, 0, b"STILL").unwrap();
    assert_eq!(read_all(&workspace, f), b"STILL mine");
}

// 10. Hard links.

#[test]
fn hard_links_are_unsupported() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[]);
    let workspace = workspace(&store, &origin);
    let f = create_file(&workspace, ROOT, b"f", b"F");
    let before = revision(&workspace);
    let error = workspace.link(f, ROOT, b"g").unwrap_err();
    assert!(matches!(error, Error::Unsupported { .. }), "{error:?}");
    assert_eq!(error.errno(), 1);
    assert_err!(workspace.lookup(ROOT, b"g"), Error::NotFound);
    assert_eq!(revision(&workspace), before);
}

// 11. Errno values.

#[test]
fn errors_map_to_linux_errno_values() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[("base/x", b"x")]);
    let workspace = workspace(&store, &origin);
    let f = create_file(&workspace, ROOT, b"f", b"F");
    let d = mkdir(&workspace, ROOT, b"d");
    create_file(&workspace, d, b"inside", b"");
    let errno = |error: Error| {
        let code = error.errno();
        assert_eq!(std::io::Error::from(error).raw_os_error(), Some(code));
        code
    };
    assert_eq!(errno(workspace.lookup(ROOT, b"missing").unwrap_err()), 2);
    assert_eq!(
        errno(workspace.create(ROOT, b"f", FILE, None, None).unwrap_err()),
        17
    );
    assert_eq!(errno(workspace.lookup(f, b"x").unwrap_err()), 20);
    assert_eq!(errno(workspace.unlink(ROOT, b"d", false).unwrap_err()), 21);
    assert_eq!(errno(workspace.write(d, 0, b"x").unwrap_err()), 21);
    assert_eq!(
        errno(workspace.create(ROOT, b".", FILE, None, None).unwrap_err()),
        22
    );
    assert_eq!(
        errno(
            workspace
                .create(ROOT, &[b'n'; 256], FILE, None, None)
                .unwrap_err()
        ),
        36
    );
    assert_eq!(errno(workspace.unlink(ROOT, b"d", true).unwrap_err()), 39);
    assert_eq!(errno(workspace.getattr(1 << 40).unwrap_err()), 116);
    let read_only = store
        .create(WorkspaceId::from_u64(2), PROFILE, origin.root(), false)
        .unwrap();
    assert_eq!(
        errno(read_only.create(ROOT, b"n", FILE, None, None).unwrap_err()),
        30
    );
}

/// Git's lock-file update of `.git/config`, as `git init` issues it.
///
/// Each round writes `config.lock`, renames it over `config` and flips the
/// executable bit twice, as the file-mode probe does. A new open of `config`
/// must then report the new size and return every byte, including through the
/// page-sized read an mmap fault asks for.
#[test]
fn a_lock_file_renamed_over_config_keeps_its_size_and_bytes() {
    let (_dir, store) = open_store();
    let ws = workspace(&store, &build(&store, &[]));
    let git = mkdir(&ws, ROOT, b".git");
    let rounds: [&[u8]; 3] = [
        b"[core]\n\trepositoryformatversion = 0\n",
        b"[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n",
        b"[core]\n",
    ];
    let mut replaced = None;
    for bytes in rounds {
        let lock = ws
            .create(git, b"config.lock", FILE, None, Some(true))
            .unwrap();
        assert_eq!(ws.write(lock.ino, 0, bytes).unwrap() as usize, bytes.len());
        ws.close(lock.ino);
        ws.rename(git, b"config.lock", git, b"config", false)
            .unwrap();
        assert_err!(ws.lookup(git, b"config.lock"), Error::NotFound);
        let config = ws.lookup(git, b"config").unwrap();
        assert_eq!(config.ino, lock.ino);
        assert_ne!(Some(config.ino), replaced);
        for executable in [true, false] {
            ws.setattr(config.ino, None, Some(executable)).unwrap();
        }
        ws.open(config.ino, false).unwrap();
        assert_eq!(ws.getattr(config.ino).unwrap().size, bytes.len() as u64);
        assert_bytes(&ws.read(config.ino, 0, 4096).unwrap(), bytes, "page read");
        assert_bytes(&read_all(&ws, config.ino), bytes, "whole read");
        let last = bytes.len() as u64 - 1;
        assert_eq!(
            &ws.read(config.ino, last, 4096).unwrap()[..],
            &bytes[bytes.len() - 1..]
        );
        assert!(ws.read(config.ino, last + 1, 4096).unwrap().is_empty());
        ws.close(config.ino);
        replaced = Some(config.ino);
    }
}
