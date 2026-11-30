//! Edit batches: one revision per batch or nothing, replayed by request ID,
//! and the same tree as the same edits made on the origin directly.

mod common;

use common::{read_all, snapshot_both};
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::Cas;
use covalence_cas_vfs::{Entry, Path, Profile, Tree, file};
use covalence_cas_workspace::{
    ApplyEdit, ApplyRequest, Basis, Durability, Error, Kind, Outcome, ROOT, SnapshotRequest, Store,
    Workspace, WorkspaceId,
};
use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn};
use covalence_lib_data::Bytes;

const PROFILE: Profile = Profile::CANDIDATE;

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

fn revision(workspace: &Workspace) -> u64 {
    workspace.info().unwrap().revision
}

/// Apply `edits` as request `[id; 16]`, expecting the current revision.
fn apply(workspace: &Workspace, id: u8, edits: Vec<ApplyEdit>) -> Result<u64, Error> {
    workspace.apply(ApplyRequest {
        request_id: [id; 16],
        expected_revision: revision(workspace),
        edits,
    })
}

fn read_path(workspace: &Workspace, path: &str) -> Vec<u8> {
    read_all(workspace, workspace.resolve(&p(path)).unwrap().ino)
}

// 1. A batch is one revision and the same tree as the edits made directly.

#[test]
fn a_batch_equals_the_same_edits_on_the_origin_tree() {
    let (_dir, store) = open_store();
    let cas = store.cas().clone();
    let origin = build(
        &store,
        &[
            ("keep.txt", b"keep"),
            ("exec.sh", b"#!/bin/sh\n"),
            ("old/a.txt", b"a"),
            ("old/sub/b.txt", b"b"),
            ("gone/x.txt", b"x"),
            ("gone/y/z.txt", b"z"),
            ("replace_me/q.txt", b"q"),
        ],
    )
    .write(&p("tool"), b"#!", true)
    .unwrap();
    let small = file::store(&*cas, PROFILE, b"attached bytes").unwrap();
    let chunk = PROFILE.chunk_size() as usize;
    let large_bytes: Vec<u8> = (0..chunk + 4096).map(|i| (i % 249) as u8).collect();
    let large = file::store(&*cas, PROFILE, &large_bytes).unwrap();
    let lib = build(&store, &[("x", b"lib x"), ("y/z", b"lib z")]);
    let workspace = workspace(&store, &origin);
    let before = revision(&workspace);

    let edits = vec![
        // Intermediate directories are created.
        ApplyEdit::Attach {
            path: p("new/deep/file.bin"),
            link: small.link.cid(),
            executable: true,
        },
        ApplyEdit::Attach {
            path: p("large.bin"),
            link: large.link.cid(),
            executable: false,
        },
        ApplyEdit::AttachDirectory {
            path: p("vendor/lib"),
            root: lib.root(),
        },
        ApplyEdit::Mkdir {
            path: p("empty/dir"),
        },
        ApplyEdit::Symlink {
            path: p("link"),
            target: Bytes::from_static(b"keep.txt"),
        },
        ApplyEdit::SetExecutable {
            path: p("exec.sh"),
            executable: true,
        },
        ApplyEdit::SetExecutable {
            path: p("tool"),
            executable: false,
        },
        ApplyEdit::Rename {
            from: p("old"),
            to: p("renamed/old"),
        },
        // A non-empty directory, recursively.
        ApplyEdit::Remove { path: p("gone") },
        // Later edits see earlier ones: inside an attached directory, under
        // a moved one, and over a directory.
        ApplyEdit::Rename {
            from: p("vendor/lib/x"),
            to: p("vendor/x"),
        },
        ApplyEdit::Attach {
            path: p("replace_me"),
            link: small.link.cid(),
            executable: false,
        },
        ApplyEdit::SetExecutable {
            path: p("renamed/old/a.txt"),
            executable: true,
        },
        ApplyEdit::Remove {
            path: p("renamed/old/sub/b.txt"),
        },
    ];
    assert_eq!(apply(&workspace, 1, edits).unwrap(), before + 1);
    assert_eq!(revision(&workspace), before + 1);

    // The live workspace.
    let attached = workspace.resolve(&p("new/deep/file.bin")).unwrap();
    assert_eq!(attached.kind, Kind::File { executable: true });
    assert_eq!(attached.size, small.size);
    assert_eq!(read_all(&workspace, attached.ino), b"attached bytes");
    let large_ino = workspace.resolve(&p("large.bin")).unwrap().ino;
    assert!(read_all(&workspace, large_ino) == large_bytes);
    assert_eq!(read_path(&workspace, "vendor/x"), b"lib x");
    assert_eq!(read_path(&workspace, "vendor/lib/y/z"), b"lib z");
    assert_err!(workspace.resolve(&p("vendor/lib/x")), Error::NotFound);
    assert_eq!(
        workspace.resolve(&p("empty/dir")).unwrap().kind,
        Kind::Directory
    );
    let link = workspace.resolve(&p("link")).unwrap();
    assert_eq!(link.kind, Kind::Symlink);
    assert_eq!(workspace.readlink(link.ino).unwrap(), "keep.txt");
    assert_eq!(
        workspace.resolve(&p("exec.sh")).unwrap().kind,
        Kind::File { executable: true }
    );
    assert_eq!(
        workspace.resolve(&p("tool")).unwrap().kind,
        Kind::File { executable: false }
    );
    for gone in ["old", "gone", "gone/x.txt", "renamed/old/sub/b.txt"] {
        assert_err!(workspace.resolve(&p(gone)), Error::NotFound);
    }
    assert_eq!(
        workspace.resolve(&p("renamed/old/a.txt")).unwrap().kind,
        Kind::File { executable: true }
    );
    assert_eq!(read_path(&workspace, "replace_me"), b"attached bytes");

    let exec = origin.content(&p("exec.sh")).unwrap();
    let tool = origin.content(&p("tool")).unwrap();
    let a = origin.content(&p("old/a.txt")).unwrap();
    let expected = origin
        .insert(&p("new/deep/file.bin"), Entry::executable(small))
        .unwrap()
        .insert(&p("large.bin"), Entry::file(large))
        .unwrap()
        .insert(&p("vendor/lib"), Entry::directory(lib.root()))
        .unwrap()
        .make_directory(&p("empty/dir"))
        .unwrap()
        .insert(&p("link"), Entry::symlink("keep.txt"))
        .unwrap()
        .insert(&p("exec.sh"), Entry::executable(exec))
        .unwrap()
        .insert(&p("tool"), Entry::file(tool))
        .unwrap()
        .rename(&p("old"), &p("renamed/old"))
        .unwrap()
        .remove(&p("gone"))
        .unwrap()
        .rename(&p("vendor/lib/x"), &p("vendor/x"))
        .unwrap()
        .insert(&p("replace_me"), Entry::file(small))
        .unwrap()
        .insert(&p("renamed/old/a.txt"), Entry::executable(a))
        .unwrap()
        .remove(&p("renamed/old/sub/b.txt"))
        .unwrap();
    let tree = snapshot(&store, &workspace, 1);
    assert_same_tree(&tree, &expected);

    // File operations on attached files, then a second batch.
    workspace
        .write(large_ino, chunk as u64 - 2, b"XXXX")
        .unwrap();
    let mut large_now = large_bytes.clone();
    large_now[chunk - 2..chunk + 2].copy_from_slice(b"XXXX");
    workspace.write(attached.ino, 9, b"BYTES").unwrap();
    assert_eq!(read_all(&workspace, attached.ino), b"attached BYTES");
    let before = revision(&workspace);
    let edits = vec![ApplyEdit::Rename {
        from: p("vendor"),
        to: p("renamed/vendor"),
    }];
    assert_eq!(apply(&workspace, 2, edits).unwrap(), before + 1);
    let tree = snapshot(&store, &workspace, 2);
    let expected = expected
        .write(&p("large.bin"), &large_now, false)
        .unwrap()
        .write(&p("new/deep/file.bin"), b"attached BYTES", true)
        .unwrap()
        .rename(&p("vendor"), &p("renamed/vendor"))
        .unwrap();
    assert_same_tree(&tree, &expected);
}

#[test]
fn later_edits_of_a_batch_act_on_earlier_ones() {
    let (_dir, store) = open_store();
    let cas = store.cas().clone();
    let origin = build(&store, &[("d/x", b"x")]);
    let content = file::store(&*cas, PROFILE, b"content").unwrap();
    let workspace = workspace(&store, &origin);
    let edits = vec![
        ApplyEdit::Mkdir { path: p("a") },
        ApplyEdit::Attach {
            path: p("a/f"),
            link: content.link.cid(),
            executable: false,
        },
        ApplyEdit::Rename {
            from: p("a"),
            to: p("b"),
        },
        ApplyEdit::SetExecutable {
            path: p("b/f"),
            executable: true,
        },
        ApplyEdit::Remove { path: p("b/f") },
        ApplyEdit::Symlink {
            path: p("b/f"),
            target: Bytes::from_static(b"../d/x"),
        },
        // Replace a directory with an empty one, then fill it.
        ApplyEdit::Mkdir { path: p("d") },
        ApplyEdit::Attach {
            path: p("d/y"),
            link: content.link.cid(),
            executable: true,
        },
        // Attach a file under a path, then remove its new parent.
        ApplyEdit::Attach {
            path: p("tmp/f"),
            link: content.link.cid(),
            executable: false,
        },
        ApplyEdit::Remove { path: p("tmp") },
    ];
    apply(&workspace, 1, edits).unwrap();
    assert_err!(workspace.resolve(&p("d/x")), Error::NotFound);
    assert_err!(workspace.resolve(&p("tmp")), Error::NotFound);
    let f = workspace.resolve(&p("b/f")).unwrap();
    assert_eq!(workspace.readlink(f.ino).unwrap(), "../d/x");
    let tree = snapshot(&store, &workspace, 1);
    let expected = Tree::empty(cas.clone(), PROFILE)
        .unwrap()
        .insert(&p("b/f"), Entry::symlink("../d/x"))
        .unwrap()
        .insert(&p("d/y"), Entry::executable(content))
        .unwrap();
    assert_same_tree(&tree, &expected);
}

#[test]
fn a_batch_after_a_captured_cut_lands_in_the_next_snapshot() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[("a", b"a")]);
    let workspace = workspace(&store, &origin);
    let f = workspace
        .create(ROOT, b"f", Kind::File { executable: false }, None, None)
        .unwrap()
        .ino;
    workspace.write(f, 0, b"before the cut").unwrap();
    let request = SnapshotRequest {
        request_id: [9; 16],
        basis: Basis::Both,
        durability: Durability::Local,
    };
    let cut = workspace.capture(request).unwrap();
    let edits = vec![
        ApplyEdit::Remove { path: p("f") },
        ApplyEdit::Rename {
            from: p("a"),
            to: p("b/a"),
        },
        ApplyEdit::Mkdir { path: p("c") },
    ];
    assert_eq!(apply(&workspace, 1, edits).unwrap(), cut.revision + 1);
    let Outcome::Committed(receipt) = workspace.snapshot(request).unwrap() else {
        panic!("a local snapshot is pending");
    };
    assert_eq!(receipt.cut, cut.revision);
    let first = Tree::open(store.cas().clone(), PROFILE, receipt.tree);
    assert_same_tree(
        &first,
        &build(&store, &[("a", b"a"), ("f", b"before the cut")]),
    );
    // The removed file is held by its create's lookup reference.
    assert_eq!(read_all(&workspace, f), b"before the cut");
    let second = snapshot(&store, &workspace, 2);
    let expected = build(&store, &[("b/a", b"a")])
        .make_directory(&p("c"))
        .unwrap();
    assert_same_tree(&second, &expected);
}

// 2. All or nothing.

#[test]
fn a_failing_batch_changes_nothing() {
    let (_dir, store) = open_store();
    let cas = store.cas().clone();
    let origin = build(&store, &[("a.txt", b"a"), ("d/x", b"x")])
        .insert(&p("l"), Entry::symlink("a.txt"))
        .unwrap();
    let content = file::store(&*cas, PROFILE, b"content").unwrap();
    let workspace = workspace(&store, &origin);
    let before = revision(&workspace);
    let ops = workspace.ops(0).unwrap();
    let attach = |path: &str| ApplyEdit::Attach {
        path: p(path),
        link: content.link.cid(),
        executable: false,
    };
    let start = || {
        vec![
            ApplyEdit::Mkdir { path: p("m") },
            attach("n/f"),
            ApplyEdit::SetExecutable {
                path: p("a.txt"),
                executable: true,
            },
            ApplyEdit::Rename {
                from: p("d"),
                to: p("e"),
            },
            ApplyEdit::Remove { path: p("l") },
        ]
    };
    let with = |last: ApplyEdit| {
        let mut edits = start();
        edits.push(last);
        edits
    };
    // The last edit fails.
    assert_err!(
        apply(
            &workspace,
            1,
            with(ApplyEdit::Remove { path: p("missing") })
        ),
        Error::NotFound
    );
    assert_err!(
        apply(
            &workspace,
            1,
            with(ApplyEdit::Rename {
                from: p("missing"),
                to: p("z")
            })
        ),
        Error::NotFound
    );
    assert_err!(
        apply(
            &workspace,
            1,
            with(ApplyEdit::SetExecutable {
                path: p("m"),
                executable: true
            })
        ),
        Error::Invalid { .. }
    );
    assert_err!(
        apply(
            &workspace,
            1,
            with(ApplyEdit::SetExecutable {
                path: p("missing"),
                executable: true
            })
        ),
        Error::NotFound
    );
    assert_err!(
        apply(&workspace, 1, with(attach("a.txt/inner"))),
        Error::NotADirectory
    );
    assert_err!(
        apply(
            &workspace,
            1,
            with(ApplyEdit::Remove { path: Path::root() })
        ),
        Error::Invalid { .. }
    );
    // An edit that fails before the transaction.
    assert_err!(
        apply(
            &workspace,
            1,
            with(ApplyEdit::Symlink {
                path: p("s"),
                target: Bytes::new()
            })
        ),
        Error::Invalid { .. }
    );
    assert_err!(
        apply(
            &workspace,
            1,
            with(ApplyEdit::Symlink {
                path: p("s"),
                target: vec![b't'; 4096].into()
            })
        ),
        Error::NameTooLong
    );

    assert_eq!(revision(&workspace), before);
    assert_eq!(workspace.ops(0).unwrap(), ops);
    for path in ["m", "n", "e", "s"] {
        assert_err!(workspace.resolve(&p(path)), Error::NotFound);
    }
    assert_eq!(read_path(&workspace, "d/x"), b"x");
    assert_eq!(
        workspace.resolve(&p("a.txt")).unwrap().kind,
        Kind::File { executable: false }
    );
    assert_eq!(workspace.resolve(&p("l")).unwrap().kind, Kind::Symlink);
    let tree = snapshot(&store, &workspace, 1);
    assert_same_tree(&tree, &origin);

    // Nothing was recorded for the request ID either.
    assert_eq!(apply(&workspace, 1, start()).unwrap(), before + 1);
    let tree = snapshot(&store, &workspace, 2);
    let expected = origin
        .make_directory(&p("m"))
        .unwrap()
        .insert(&p("n/f"), Entry::file(content))
        .unwrap()
        .insert(
            &p("a.txt"),
            Entry::executable(origin.content(&p("a.txt")).unwrap()),
        )
        .unwrap()
        .rename(&p("d"), &p("e"))
        .unwrap()
        .remove(&p("l"))
        .unwrap();
    assert_same_tree(&tree, &expected);
}

#[test]
fn edits_that_name_the_root_are_invalid() {
    let (_dir, store) = open_store();
    let cas = store.cas().clone();
    let origin = build(&store, &[("a", b"a")]);
    let content = file::store(&*cas, PROFILE, b"content").unwrap();
    let workspace = workspace(&store, &origin);
    let root = Path::root;
    for edit in [
        ApplyEdit::Attach {
            path: root(),
            link: content.link.cid(),
            executable: false,
        },
        ApplyEdit::AttachDirectory {
            path: root(),
            root: origin.root(),
        },
        ApplyEdit::Mkdir { path: root() },
        ApplyEdit::Symlink {
            path: root(),
            target: Bytes::from_static(b"t"),
        },
        ApplyEdit::SetExecutable {
            path: root(),
            executable: true,
        },
        ApplyEdit::Rename {
            from: root(),
            to: p("b"),
        },
        ApplyEdit::Rename {
            from: p("a"),
            to: root(),
        },
        ApplyEdit::Remove { path: root() },
    ] {
        let shown = format!("{edit:?}");
        match apply(&workspace, 1, vec![edit]) {
            Err(Error::Invalid { .. }) => {}
            other => panic!("{shown}: {other:?}"),
        }
    }
    assert_eq!(revision(&workspace), 0);
}

// 3. Idempotency and the expected revision.

#[test]
fn a_request_id_replays_its_revision() {
    let (dir, store) = open_store();
    let origin = build(&store, &[]);
    let workspace = workspace(&store, &origin);
    let request = ApplyRequest {
        request_id: [1; 16],
        expected_revision: 0,
        edits: vec![
            ApplyEdit::Mkdir { path: p("a") },
            ApplyEdit::Symlink {
                path: p("a/l"),
                target: Bytes::from_static(b"t"),
            },
        ],
    };
    assert_eq!(workspace.apply(request.clone()).unwrap(), 1);

    // Later edits: a file in the batch's directory, then a snapshot.
    let a = workspace.resolve(&p("a")).unwrap().ino;
    let f = workspace
        .create(a, b"inside", Kind::File { executable: false }, None, None)
        .unwrap()
        .ino;
    workspace.write(f, 0, b"later").unwrap();
    assert_eq!(revision(&workspace), 3);
    snapshot(&store, &workspace, 1);

    // The replay returns the revision and records nothing: the directory
    // is not made again.
    assert_eq!(workspace.apply(request.clone()).unwrap(), 1);
    assert_eq!(revision(&workspace), 3);
    assert_eq!(read_path(&workspace, "a/inside"), b"later");

    // The same ID with another batch, or another expected revision.
    let other = ApplyRequest {
        edits: vec![ApplyEdit::Mkdir { path: p("b") }],
        ..request.clone()
    };
    let error = workspace.apply(other).unwrap_err();
    assert!(
        matches!(error, Error::RequestMismatch { request } if request == [1; 16]),
        "{error:?}"
    );
    assert_eq!(error.errno(), 17);
    let moved = ApplyRequest {
        expected_revision: 3,
        ..request.clone()
    };
    assert_err!(workspace.apply(moved), Error::RequestMismatch { .. });
    assert_err!(workspace.resolve(&p("b")), Error::NotFound);

    // A new ID against an old revision.
    let stale = ApplyRequest {
        request_id: [2; 16],
        expected_revision: 1,
        edits: vec![ApplyEdit::Mkdir { path: p("c") }],
    };
    let error = workspace.apply(stale.clone()).unwrap_err();
    assert!(
        matches!(
            error,
            Error::Conflict {
                expected: 1,
                actual: 3
            }
        ),
        "{error:?}"
    );
    assert_eq!(error.errno(), 116);
    assert_err!(workspace.resolve(&p("c")), Error::NotFound);
    // The conflict recorded nothing for its ID.
    let current = ApplyRequest {
        expected_revision: 3,
        ..stale
    };
    assert_eq!(workspace.apply(current.clone()).unwrap(), 4);

    // An all-zero ID is invalid.
    let zero = ApplyRequest {
        request_id: [0; 16],
        expected_revision: 4,
        edits: vec![ApplyEdit::Mkdir { path: p("z") }],
    };
    assert_err!(workspace.apply(zero), Error::Invalid { .. });
    assert_eq!(revision(&workspace), 4);

    // Replays survive a restart.
    drop(workspace);
    let store = Store::open(dir.path(), None).unwrap();
    let workspace = store.open_workspace(WorkspaceId::from_u64(1)).unwrap();
    assert_eq!(workspace.apply(request).unwrap(), 1);
    assert_eq!(workspace.apply(current).unwrap(), 4);
    assert_eq!(revision(&workspace), 4);
    let tree = snapshot(&store, &workspace, 2);
    let expected = build(&store, &[("a/inside", b"later")])
        .insert(&p("a/l"), Entry::symlink("t"))
        .unwrap()
        .make_directory(&p("c"))
        .unwrap();
    assert_same_tree(&tree, &expected);
}

// 4. Links are checked.

#[test]
fn invalid_links_are_refused_before_anything_is_recorded() {
    let (_dir, store) = open_store();
    let cas = store.cas().clone();
    let origin = build(&store, &[("a.txt", b"a")]);
    let chunk = PROFILE.chunk_size() as usize;
    // Stored only elsewhere.
    let elsewhere = MemoryCas::default().into_dyn();
    let absent = file::store(&*elsewhere, PROFILE, b"only elsewhere").unwrap();
    let absent_large = file::store(&*elsewhere, PROFILE, &vec![1; chunk + 1]).unwrap();
    let absent_tree = Tree::empty(elsewhere.clone(), PROFILE)
        .unwrap()
        .write(&p("q"), b"q", false)
        .unwrap();
    // Stored here, but of the wrong kind.
    let tree_root = build(&store, &[("x", b"x")]).root();
    let small = file::store(&*cas, PROFILE, b"in the store").unwrap();
    let large = file::store(&*cas, PROFILE, &vec![2; chunk + 1]).unwrap();
    let sha256 = Cid::<Bdasl>::of(Codec::Raw, HashFn::Sha256, b"in the store");
    let workspace = workspace(&store, &origin);
    let before = revision(&workspace);

    let attach = |link: Cid<Bdasl>| ApplyEdit::Attach {
        path: p("new/f"),
        link,
        executable: false,
    };
    let attach_directory = |root: Cid<Bdasl>| ApplyEdit::AttachDirectory {
        path: p("new/d"),
        root,
    };
    for (edit, link) in [
        (attach(absent.link.cid()), absent.link.cid()),
        (attach(absent_large.link.cid()), absent_large.link.cid()),
        // A DRISL CID that is a directory, not a file index.
        (attach(tree_root), tree_root),
        (attach(sha256), sha256),
        (attach_directory(absent_tree.root()), absent_tree.root()),
        (attach_directory(small.link.cid()), small.link.cid()),
        (attach_directory(large.link.cid()), large.link.cid()),
    ] {
        let shown = format!("{edit:?}");
        let edits = vec![ApplyEdit::Mkdir { path: p("first") }, edit];
        match apply(&workspace, 1, edits) {
            Err(error @ Error::InvalidLink { link: found, .. }) => {
                assert_eq!(found, link, "{shown}");
                assert_eq!(error.errno(), 22);
            }
            other => panic!("{shown}: {other:?}"),
        }
    }
    assert_eq!(revision(&workspace), before);
    assert_err!(workspace.resolve(&p("first")), Error::NotFound);
    assert_err!(workspace.resolve(&p("new")), Error::NotFound);

    // The request ID was not recorded, and valid links attach.
    let edits = vec![
        attach(large.link.cid()),
        attach_directory(tree_root),
        ApplyEdit::Attach {
            path: p("small"),
            link: small.link.cid(),
            executable: false,
        },
    ];
    assert_eq!(apply(&workspace, 1, edits).unwrap(), before + 1);
    let tree = snapshot(&store, &workspace, 1);
    let expected = origin
        .insert(&p("new/f"), Entry::file(large))
        .unwrap()
        .insert(&p("new/d"), Entry::directory(tree_root))
        .unwrap()
        .insert(&p("small"), Entry::file(small))
        .unwrap();
    assert_same_tree(&tree, &expected);
}

// 5. Renames between nested paths.

#[test]
fn a_rename_between_nested_paths_is_invalid() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[("a/b/c", b"c"), ("f", b"f")]);
    let workspace = workspace(&store, &origin);
    let before = revision(&workspace);
    for (from, to) in [
        ("a", "a/b/new"),
        ("a", "a/x"),
        ("a/b", "a"),
        ("a/b/c", "a"),
        ("f", "f/g"),
    ] {
        let edits = vec![
            ApplyEdit::Mkdir { path: p("m") },
            ApplyEdit::Rename {
                from: p(from),
                to: p(to),
            },
        ];
        match apply(&workspace, 1, edits) {
            Err(Error::Invalid { .. }) => {}
            other => panic!("rename {from} to {to}: {other:?}"),
        }
        // As a tree refuses it.
        assert!(origin.rename(&p(from), &p(to)).is_err());
    }
    assert_eq!(revision(&workspace), before);
    assert_err!(workspace.resolve(&p("m")), Error::NotFound);

    // A rename onto itself changes nothing, as one revision.
    let edits = vec![ApplyEdit::Rename {
        from: p("a/b"),
        to: p("a/b"),
    }];
    assert_eq!(apply(&workspace, 2, edits).unwrap(), before + 1);
    let tree = snapshot(&store, &workspace, 1);
    assert_same_tree(&tree, &origin);
}

/// `Tree::rename` fails with `NotFound` when nothing is at `from`, even
/// onto itself; the batch's rename should too.
#[test]
fn a_rename_of_a_missing_path_onto_itself_is_not_found() {
    let (_dir, store) = open_store();
    let origin = build(&store, &[("a", b"a")]);
    assert!(matches!(
        origin.rename(&p("missing"), &p("missing")),
        Err(covalence_cas_vfs::Error::NotFound { .. })
    ));
    let workspace = workspace(&store, &origin);
    let edits = vec![ApplyEdit::Rename {
        from: p("missing"),
        to: p("missing"),
    }];
    assert_err!(apply(&workspace, 1, edits), Error::NotFound);
    assert_eq!(revision(&workspace), 0);
}
