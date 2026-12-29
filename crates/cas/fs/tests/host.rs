#![cfg(unix)]

use std::{
    cell::Cell,
    fs,
    os::unix::{
        fs::{MetadataExt, PermissionsExt, symlink},
        net::UnixListener,
    },
};

use covalence_cas_fs::{
    Directory, Entry, EntryKind, Error, LeafMode, Trees,
    host::{Limits, export_snapshot, import_snapshot},
};
use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{Cas, Error as CasError, Get, Put};
use covalence_lib_cid::{Bdasl, Blake3, Cid, Codec, HashFn};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

#[test]
fn import_checks_batch_receipts_before_the_root_and_reads_back_after_it() {
    struct Store {
        cas: MemoryCas,
        change: fn(&mut Vec<Cid>),
        files: Cell<usize>,
        root_written: Cell<bool>,
    }

    impl Put for Store {
        fn put(&self, bytes: Bytes) -> Result<Cid, CasError> {
            assert_eq!(self.files.get(), 66);
            self.root_written.set(true);
            self.cas.put(bytes)
        }

        fn put_many(&self, blocks: Vec<Bytes>) -> Result<Vec<Cid>, CasError> {
            assert!(!self.root_written.get());
            assert!((2..=32).contains(&blocks.len()));
            self.files.set(self.files.get() + blocks.len());
            let mut keys = self.cas.put_many(blocks)?;
            if self.files.get() == 66 {
                (self.change)(&mut keys);
            }
            Ok(keys)
        }
    }

    impl Get for Store {
        fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, CasError> {
            assert!(self.root_written.get());
            // Corrupt an early file on readback, after all batches succeeded.
            if *key == Blake3::of(&[0]).into() {
                return Ok(Some(vec![1].into()));
            }
            self.cas.get_unchecked(key)
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().canonicalize().unwrap();
    for i in 0..66_u8 {
        fs::write(source.join(format!("{i:02}")), [i]).unwrap();
    }
    fs::write(source.join("repeat"), [0]).unwrap();
    let reject = |change, root_written| {
        let store = Store {
            cas: MemoryCas::default(),
            change,
            files: Cell::new(0),
            root_written: Cell::new(false),
        };
        let err = import_snapshot(&store, &source, &[], Limits::default()).unwrap_err();
        assert_eq!(store.root_written.get(), root_written);
        err
    };
    for err in [
        reject(|keys| keys.truncate(1), false),
        reject(|keys| keys.push(keys[0]), false),
    ] {
        assert!(matches!(
            err,
            Error::Cas {
                source: CasError::Mismatch
            }
        ));
    }
    assert!(matches!(
        reject(|keys| keys.swap(0, 1), false),
        Error::Rekeyed { .. }
    ));
    assert!(matches!(
        reject(|keys| keys[1] = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &[65]).into(), false),
        Error::Rekeyed { cid, .. } if cid == Blake3::of(&[65]).into()
    ));
    assert!(matches!(
        reject(|_| {}, true),
        Error::Cas {
            source: CasError::Check { .. }
        }
    ));
}

#[test]
fn export_shares_verified_bytes_but_not_limits_or_later_reads() {
    struct Store {
        cas: MemoryCas,
        reads: Cell<usize>,
        corrupt: bool,
    }

    impl Get for Store {
        fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
            if *key == Blake3::of(b"data").into() {
                self.reads.set(self.reads.get() + 1);
                if self.corrupt {
                    return Ok(Some("evil".into()));
                }
            }
            self.cas.get_unchecked(key)
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let source = base.join("source");
    fs::create_dir_all(source.join("sub")).unwrap();
    fs::write(source.join("a"), b"data").unwrap();
    fs::write(source.join("sub/b"), b"data").unwrap();
    let mut store = Store {
        cas: MemoryCas::default(),
        reads: Cell::new(0),
        corrupt: false,
    };
    let root = import_snapshot(&store.cas, &source, &[], Limits::default()).unwrap();
    let limits = Limits {
        max_files: 2,
        max_entries: 3,
        max_file_bytes: 4,
        max_bytes: 8,
    };
    let dest = base.join("out");
    export_snapshot(&store, root, &dest, limits).unwrap();
    assert_eq!(store.reads.get(), 1);
    fs::write(dest.join("a"), b"changed").unwrap();
    assert_eq!(fs::read(dest.join("sub/b")).unwrap(), b"data");

    let rejected = base.join("rejected");
    for smaller in [
        Limits {
            max_bytes: 7,
            ..limits
        },
        Limits {
            max_files: 1,
            ..limits
        },
    ] {
        assert!(matches!(
            export_snapshot(&store, root, &rejected, smaller),
            Err(Error::Limit { .. })
        ));
        assert!(!rejected.exists());
    }
    store.corrupt = true;
    assert!(matches!(
        export_snapshot(&store, root, &rejected, limits),
        Err(Error::Cas {
            source: covalence_cas_trait::Error::Check { .. }
        })
    ));
    assert!(!rejected.exists());
}

#[test]
fn same_bytes_under_different_names_and_roles_round_trip_independently() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let cas = MemoryCas::default().into_dyn();
    let trees = Trees::new(cas.clone());
    let child = trees
        .store(&Directory::new(LeafMode::Bytes, vec![]).unwrap())
        .unwrap();
    // The same block can be an empty directory or file contents.
    let leaf = child.with_codec(Codec::Raw);
    let directory = Directory::new(
        LeafMode::Bytes,
        vec![
            Entry {
                name: "empty".into(),
                kind: EntryKind::Directory,
                cid: child,
            },
            Entry {
                name: "a".into(),
                kind: EntryKind::Leaf,
                cid: leaf,
            },
            Entry {
                name: vec![b'b'; 255].into(),
                kind: EntryKind::Leaf,
                cid: leaf,
            },
        ],
    )
    .unwrap();
    let root = trees.store(&directory).unwrap();
    let dest = base.join("out");
    export_snapshot(&cas, root, &dest, Limits::default()).unwrap();
    assert!(dest.join("empty").is_dir());
    assert_eq!(
        dest.metadata().unwrap().permissions().mode() & 0o7777,
        0o755
    );
    let a = dest.join("a");
    let b = dest.join("b".repeat(255));
    assert_ne!(a.metadata().unwrap().ino(), b.metadata().unwrap().ino());
    let bytes = fs::read(&b).unwrap();
    assert_eq!(fs::read(&a).unwrap(), bytes);
    // Recreate the first file last with a different mode.
    fs::remove_file(&a).unwrap();
    fs::write(&a, &bytes).unwrap();
    fs::set_permissions(&a, fs::Permissions::from_mode(0o700)).unwrap();
    let copy = MemoryCas::default().into_dyn();
    assert_eq!(
        import_snapshot(&copy, &dest, &[], Limits::default()).unwrap(),
        root
    );
    assert_eq!(Trees::new(copy).load(root).unwrap(), Some(directory));
    fs::write(&a, b"changed").unwrap();
    assert_eq!(fs::read(b).unwrap(), bytes);
}

#[test]
fn rejects_links_and_special_files_without_storing_external_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let cas = MemoryCas::default();
    let dir = base.join("src");
    fs::create_dir(&dir).unwrap();
    let outside = base.join("secret");
    fs::write(&outside, b"outside").unwrap();
    let link = dir.join("link");
    let import = || import_snapshot(&cas, &dir, &[], Limits::default());
    fs::hard_link(&outside, &link).unwrap();
    assert!(matches!(import(), Err(Error::InvalidInput { .. })));
    fs::remove_file(&link).unwrap();
    symlink(&base, &link).unwrap();
    assert!(matches!(import(), Err(Error::InvalidInput { .. })));
    fs::remove_file(&link).unwrap();
    let _socket = UnixListener::bind(&link).unwrap();
    assert!(matches!(import(), Err(Error::InvalidInput { .. })));
    assert!(
        Get::<Cid>::get_unchecked(&cas, &Blake3::of(b"outside").into())
            .unwrap()
            .is_none()
    );
}

#[test]
fn host_paths_cannot_follow_redirects_or_overwrite_existing_files() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let cas = MemoryCas::default();
    let outer = base.join("outer");
    let source = outer.join("src");
    fs::create_dir_all(&source).unwrap();
    let root = import_snapshot(&cas, &source, &[], Limits::default()).unwrap();
    let alias = base.join("alias");
    symlink(&outer, &alias).unwrap();
    for path in [
        &alias,
        &alias.join("."),
        &alias.join("src"),
        &source.join(".."),
    ] {
        assert!(import_snapshot(&cas, path, &[], Limits::default()).is_err());
        assert!(export_snapshot(&cas, root, &path.join("out"), Limits::default()).is_err());
    }
    assert!(!outer.join("out").exists());
    assert!(!source.join("out").exists());
    let file = base.join("file");
    fs::write(&file, b"keep").unwrap();
    let hard = base.join("hard");
    fs::hard_link(&file, &hard).unwrap();
    let dangling = base.join("dangling");
    symlink(base.join("absent"), &dangling).unwrap();
    for dest in [&alias, &dangling, &hard, &source] {
        assert!(matches!(
            export_snapshot(&cas, root, dest, Limits::default()),
            Err(Error::Io { source }) if source.kind() == std::io::ErrorKind::AlreadyExists
        ));
    }
    assert_eq!(fs::read(file).unwrap(), b"keep");
    assert!(!base.join("absent").exists());
}

#[test]
fn invalid_names_profiles_and_noncanonical_blocks_leave_no_output() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().canonicalize().unwrap().join("out");
    let cas = MemoryCas::default();
    let leaf = Cid::<Bdasl>::from(Blake3::of(b"x"));
    let dir = |name: &[u8], link| {
        Value::List(vec![
            Value::String("covalence.fs.dir.v1".into()),
            Value::Integer(0),
            Value::List(vec![Value::List(vec![
                Value::Bytes(Bytes::copy_from_slice(name)),
                Value::Integer(0),
                Value::Link(link),
            ])]),
        ])
    };
    let reject = |bytes: Vec<u8>| {
        let root = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &bytes);
        Put::<Cid>::put(&cas, bytes.into()).unwrap();
        assert!(matches!(
            export_snapshot(&cas, root, &dest, Limits::default()),
            Err(Error::Malformed { .. } | Error::Name { .. } | Error::Dasl { .. })
        ));
        assert!(!dest.exists());
    };
    for name in [
        b"".as_slice(),
        b".",
        b"..",
        b"/a",
        b"x/y",
        b"x\0y",
        br"..\a",
        b"C:x",
        &[b'a'; 256],
    ] {
        reject(dir(name, leaf).encode().unwrap());
    }
    reject(
        dir(b"x", Cid::<Bdasl>::of(Codec::Raw, HashFn::Sha256, b"x"))
            .encode()
            .unwrap(),
    );
    reject(b"\x83\x73covalence.fs.dir.v1\x01\x80".to_vec()); // DASL leaf mode
    reject(b"\x83\x73covalence.fs.dir.v1\x18\x00\x80".to_vec()); // non-minimal zero
}

#[test]
fn depth_bounds_apply_even_to_empty_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let cas = MemoryCas::default().into_dyn();
    let source = base.join("src");
    let last = source.join("a/".repeat(64));
    fs::create_dir_all(&last).unwrap();
    let root = import_snapshot(&cas, &source, &[], Limits::default()).unwrap();
    export_snapshot(&cas, root, &base.join("ok"), Limits::default()).unwrap();
    fs::create_dir(last.join("extra")).unwrap();
    assert!(matches!(
        import_snapshot(&cas, &source, &[], Limits::default()),
        Err(Error::Limit { .. })
    ));
    let extra = Directory::new(
        LeafMode::Bytes,
        vec![Entry {
            name: "extra".into(),
            kind: EntryKind::Directory,
            cid: root,
        }],
    )
    .unwrap();
    let deeper = Trees::new(cas.clone()).store(&extra).unwrap();
    let dest = base.join("too-deep");
    assert!(matches!(
        export_snapshot(&cas, deeper, &dest, Limits::default()),
        Err(Error::Limit { .. })
    ));
    assert!(!dest.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn preserves_non_utf8_filename_bytes() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let cas = MemoryCas::default();
    let name = OsStr::from_bytes(b"\xff");
    fs::write(base.join(name), b"\0").unwrap();
    let cid = import_snapshot(&cas, &base, &[], Limits::default()).unwrap();
    let dest = base.join("copy");
    export_snapshot(&cas, cid, &dest, Limits::default()).unwrap();
    assert_eq!(fs::read(dest.join(name)).unwrap(), b"\0");
}
