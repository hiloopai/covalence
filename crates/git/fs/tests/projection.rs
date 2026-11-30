use std::{collections::BTreeSet, path::Path as HostPath};

use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::Cas;
use covalence_cas_vfs::{self as fs, Entry, Path, Profile, Tree, project::Destination};
use covalence_git_fs::{Error, export, project};
use covalence_git_object::{
    self as git, Absence, Kind, Lookup, MemoryObjects, Mode, Object, ObjectFormat, Objects, Oid,
    TreeEntry, testing,
};
use covalence_lib_data::Bytes;

fn path(name: &[u8]) -> Path {
    Path::parse(name).unwrap()
}

fn imported(store: &dyn Objects, root: Oid) -> Result<Tree, Error> {
    project(
        store,
        root,
        MemoryCas::default().into_dyn(),
        Profile::new(2, 2).unwrap(),
    )
}

fn single(store: &mut MemoryObjects, name: &[u8], mode: Mode, id: Oid) -> Oid {
    let body = git::encode_tree(store.format(), &[TreeEntry { mode, name, id }]).unwrap();
    store.insert(Kind::Tree, body.into())
}

fn mktree(dir: &HostPath, entries: &[(&str, &str, &[u8])]) -> String {
    let mut input = Vec::new();
    for (mode_kind, id, name) in entries {
        input.extend(format!("{mode_kind} {id}\t").bytes());
        input.extend_from_slice(name);
        input.push(0);
    }
    testing::git_text(dir, &["mktree", "-z"], &input)
}

#[test]
fn timestamp_changes_do_not_change_git_identity() {
    use fs::{InodeTimes, Timestamp};

    for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
        let mut objects = MemoryObjects::new(format);
        let blob = objects.insert(Kind::Blob, Bytes::from_static(b"unchanged"));
        let dir = single(&mut objects, b"f", Mode::FILE, blob);
        let root = single(&mut objects, b"d", Mode::TREE, dir);
        let tree = project(
            &objects,
            root,
            MemoryCas::default().into_dyn(),
            Profile::TIMESTAMPS,
        )
        .unwrap();
        let file = path(b"d/f");
        let entry = tree.lookup(&file).unwrap().unwrap();
        let times = InodeTimes {
            atime: Timestamp::new(-2, 987).unwrap(),
            mtime: Timestamp::new(i64::MAX, 1).unwrap(),
            ..Default::default()
        };
        let after = tree
            .edit_with_times([(file, Some((entry, times)))])
            .unwrap()
            .with_directory_times(times)
            .unwrap();
        assert_ne!(after.root(), tree.root());
        let restored = export(&after, root).unwrap();
        assert_eq!(
            restored.ids().copied().collect::<BTreeSet<_>>(),
            objects.ids().copied().collect()
        );
    }
}

#[test]
fn cold_round_trip_against_stock_git_in_both_formats() {
    for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
        let (tree, original, expected) = {
            let repo = tempfile::tempdir().unwrap();
            let dir = repo.path();
            testing::init(dir, format);
            let blob = |data| testing::git_text(dir, &["hash-object", "-w", "--stdin"], data);
            let binary = blob(b"\xff\x01\x00file content\n");
            let target = blob(b"../\xff\n");
            let empty = blob(b"");
            let sub = mktree(dir, &[("100755 blob", &binary, b"run\xff")]);
            let root = mktree(
                dir,
                &[
                    ("040000 tree", &sub, b"a"),
                    ("100644 blob", &binary, b"a.b"),
                    ("040000 tree", &sub, b"copy"),
                    ("100644 blob", &empty, b"empty"),
                    ("120000 blob", &target, b"link"),
                ],
            );
            let original = format.from_hex(&root).unwrap();
            let store = testing::load(dir, format);
            let expected = store.ids().copied().collect::<BTreeSet<_>>();
            let projected = imported(&store, original).unwrap();
            let cold = Tree::open(
                projected.cas().clone(),
                projected.profile(),
                projected.root(),
            );
            (cold, original, expected)
        };

        let listing = tree.list(&Path::root(), None, 10).unwrap();
        let names: Vec<_> = listing.iter().map(|(name, _)| name.as_ref()).collect();
        assert_eq!(names, [&b"a"[..], b"a.b", b"copy", b"empty", b"link"]);
        assert_eq!(listing[0].1, listing[2].1);
        assert_eq!(
            tree.read(&path(b"a/run\xff")).unwrap(),
            &b"\xff\x01\x00file content\n"[..]
        );
        assert!(
            matches!(tree.lookup(&path(b"a/run\xff")).unwrap(), Some(Entry::File { executable: true, content }) if content.link.as_manifest().is_some())
        );
        assert!(matches!(
            listing[1].1,
            Entry::File {
                executable: false,
                ..
            }
        ));
        assert_eq!(listing[4].1, Entry::symlink(&b"../\xff\n"[..]));
        fs::project::check(&tree, &Destination::POSIX).unwrap();

        let rebuilt = export(&tree, original).unwrap();
        assert_eq!(rebuilt.ids().copied().collect::<BTreeSet<_>>(), expected);
        let dest = tempfile::tempdir().unwrap();
        testing::init(dest.path(), format);
        for (id, obj) in rebuilt.iter() {
            assert_eq!(
                testing::git_text(
                    dest.path(),
                    &["hash-object", "-w", "--stdin", "-t", obj.kind.as_str()],
                    &obj.content
                ),
                git::to_hex(id)
            );
        }
        testing::git(
            dest.path(),
            &["fsck", "--strict", &git::to_hex(&original)],
            b"",
        );
        let changed = tree.write(&path(b"a.b"), b"changed", false).unwrap();
        assert!(
            matches!(export(&changed, original), Err(Error::Mismatch { expected, actual }) if expected == original && actual != original)
        );
        let wrong = format.hash_object(Kind::Tree, b"");
        assert!(
            matches!(export(&tree, wrong), Err(Error::Mismatch { expected, actual }) if expected == wrong && actual == original)
        );
    }
}

#[test]
fn cold_round_trip_of_pinned_oracle_roots() {
    let format = ObjectFormat::Sha1;
    let roots = {
        let store = testing::load_pack(&testing::fixture("oracle-full.pack"), format);
        testing::oracle::ROOTS.map(|hex| {
            let id = format.from_hex(hex).unwrap();
            let tree = project(
                &store,
                id,
                MemoryCas::default().into_dyn(),
                Profile::CANDIDATE,
            )
            .unwrap();
            (tree, id)
        })
    };
    for (tree, original) in roots {
        let cold = Tree::open(tree.cas().clone(), tree.profile(), tree.root());
        let rebuilt = export(&cold, original).unwrap();
        assert!(matches!(
            rebuilt.get(&original).unwrap(),
            Lookup::Found(Object {
                kind: Kind::Tree,
                ..
            })
        ));
    }
}

#[test]
fn shared_directory_reads_scale_with_objects_not_path_occurrences() {
    use std::cell::RefCell;

    struct ReadOnce {
        store: MemoryObjects,
        seen: RefCell<BTreeSet<Oid>>,
    }
    impl Objects for ReadOnce {
        fn format(&self) -> ObjectFormat {
            self.store.format()
        }
        fn get(&self, id: &Oid) -> Result<Lookup, git::Error> {
            assert!(self.seen.borrow_mut().insert(*id), "duplicate read: {id}");
            self.store.get(id)
        }
    }

    let mut store = MemoryObjects::new(ObjectFormat::Sha256);
    let blob = store.insert(Kind::Blob, "file".into());
    let mut root = single(&mut store, b"leaf", Mode::FILE, blob);
    for _ in 0..16 {
        let entries = [b"left".as_slice(), b"right"].map(|name| TreeEntry {
            mode: Mode::TREE,
            name,
            id: root,
        });
        let bytes = git::encode_tree(store.format(), &entries).unwrap();
        root = store.insert(Kind::Tree, bytes.into());
    }
    let source = ReadOnce {
        store,
        seen: RefCell::default(),
    };
    let count = source.store.len();
    let tree = imported(&source, root).unwrap();
    assert_eq!(source.seen.borrow().len(), count);
    drop(source);
    assert_eq!(export(&tree, root).unwrap().len(), count);
}

#[test]
fn gitlinks_and_noncanonical_modes_are_not_followed_or_normalized() {
    let mut store = MemoryObjects::new(ObjectFormat::Sha256);
    let absent = store.format().hash_object(Kind::Commit, b"external");
    for mode in [Mode::SUBMODULE, Mode(0o100664), Mode(0o40755)] {
        let sub = single(&mut store, b"sub\xff", mode, absent);
        let root = single(&mut store, b"lib", Mode::TREE, sub);
        assert!(
            matches!(imported(&store, root), Err(Error::Mode { path: at, mode: found }) if at == path(b"lib/sub\xff") && found == mode)
        );
        let raw = store.get(&sub).unwrap().found().unwrap();
        assert_eq!(
            git::parse_tree(store.format(), &raw.content).unwrap(),
            [TreeEntry {
                mode,
                name: b"sub\xff",
                id: absent
            }]
        );
    }
}

#[test]
fn invalid_names_symlinks_and_reserved_git_names_are_refused() {
    let mut store = MemoryObjects::new(ObjectFormat::Sha1);
    let blob = store.insert(Kind::Blob, Bytes::from_static(b"target"));
    let long = single(&mut store, &[b'x'; 256], Mode::FILE, blob);
    assert!(matches!(
        imported(&store, long),
        Err(Error::Native {
            source: fs::Error::Name { .. },
            ..
        })
    ));
    assert!(Path::from_names([b"a\0b"]).is_err());
    for bytes in [b"".as_slice(), b"a\0b", &[b'x'; 4096]] {
        let target = store.insert(Kind::Blob, Bytes::copy_from_slice(bytes));
        let root = single(&mut store, b"link", Mode::SYMLINK, target);
        assert!(
            matches!(imported(&store, root), Err(Error::Native { path: at, source: fs::Error::Entry { .. } }) if at == path(b"link"))
        );
    }

    let empty = store.insert(Kind::Tree, Bytes::new());
    let tree = imported(&store, empty).unwrap();
    export(&tree, empty).unwrap();
    for name in [b".GiT".as_slice(), b"git~1", b".gitmodules"] {
        let root = single(&mut store, name, Mode::SYMLINK, blob);
        assert!(
            matches!(imported(&store, root), Err(Error::Reserved { path: at, .. }) if at == path(name))
        );
        let native = tree.insert(&path(name), Entry::symlink("target")).unwrap();
        assert!(
            matches!(export(&native, root), Err(Error::Reserved { path: at, .. }) if at == path(name))
        );
    }
    let root = single(&mut store, b"nested", Mode::TREE, empty);
    assert!(
        matches!(imported(&store, root), Err(Error::EmptyDirectory { path: at }) if at == path(b"nested"))
    );
    let native = tree.make_directory(&path(b"nested")).unwrap();
    assert!(
        matches!(export(&native, root), Err(Error::EmptyDirectory { path: at }) if at == path(b"nested"))
    );
    assert!(
        native
            .lookup(&path(b"nested"))
            .unwrap()
            .unwrap()
            .is_directory()
    );
}

#[test]
fn posix_path_limit_is_a_mount_not_an_object_export_limit() {
    let mut store = MemoryObjects::new(ObjectFormat::Sha1);
    let blob = store.insert(Kind::Blob, Bytes::new());
    let name = [b'n'; 255];
    let mut root = single(&mut store, &name, Mode::FILE, blob);
    for _ in 0..16 {
        root = single(&mut store, &name, Mode::TREE, root);
    }
    let tree = imported(&store, root).unwrap();
    let refused = Path::from_names([&name; 17]).unwrap();
    assert!(
        matches!(fs::project::check(&tree, &Destination::POSIX), Err(fs::Error::Unrepresentable { path, refusal: fs::project::Refusal::PathTooLong { limit: 4095 } }) if path == refused)
    );
    export(&tree, root).unwrap();
}

#[test]
fn missing_wrong_kind_corrupt_and_malformed_objects_do_not_project() {
    let mut store = MemoryObjects::new(ObjectFormat::Sha1);
    let empty = store.insert(Kind::Tree, Bytes::new());
    let root = single(&mut store, b"file", Mode::FILE, empty);
    assert!(
        matches!(imported(&store, root), Err(Error::Kind { path: at, expected: Kind::Blob, actual: Kind::Tree }) if at == path(b"file"))
    );
    store.mark_absent(empty, Absence::Denied);
    assert!(
        matches!(imported(&store, root), Err(Error::Absent { path: at, id, reason: Absence::Denied }) if at == path(b"file") && id == empty)
    );
    let invalid = store.insert(Kind::Tree, "100644 short\0".into());
    assert!(matches!(
        imported(&store, invalid),
        Err(Error::Git {
            source: git::Error::Parse { .. }
        })
    ));
    let other = ObjectFormat::Sha256.hash_object(Kind::Tree, b"");
    assert!(matches!(
        imported(&store, other),
        Err(Error::Git {
            source: git::Error::Format { .. }
        })
    ));

    struct Liar;
    impl Objects for Liar {
        fn format(&self) -> ObjectFormat {
            ObjectFormat::Sha1
        }
        fn get(&self, _: &Oid) -> Result<Lookup, git::Error> {
            Ok(Lookup::Found(Object::new(Kind::Tree, Bytes::new())))
        }
    }
    assert!(
        matches!(imported(&Liar, root), Err(Error::Git { source: git::Error::Corrupt { id }}) if id == root)
    );
}

#[test]
fn export_requires_native_file_blocks_even_for_empty_files() {
    let mut store = MemoryObjects::new(ObjectFormat::Sha1);
    for bytes in [b"".as_slice(), b"data", b"a chunked file"] {
        let blob = store.insert(Kind::Blob, Bytes::copy_from_slice(bytes));
        let root = single(&mut store, b"file", Mode::FILE, blob);
        let full = imported(&store, root).unwrap();
        let file = path(b"file");
        let entry = full.lookup(&file).unwrap().unwrap();
        let partial = Tree::build(
            MemoryCas::default().into_dyn(),
            full.profile(),
            [(file.clone(), entry)],
        )
        .unwrap();
        assert_eq!(partial.root(), full.root());
        assert!(
            matches!(export(&partial, root), Err(Error::Native { path: at, source: fs::Error::Missing { .. } }) if at == file)
        );
    }
}
