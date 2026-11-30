use super::*;
use crate::backend::{Basis, Durability, UNKNOWN_INODE};
use covalence_cas_checked::{
    Cache, Evidence, Mirrored, Operation, Provider, Query, Scope, Vouched,
};
use covalence_cas_memory::MemoryCas;
use covalence_lib_cid::Blake3;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const LIMIT: usize = 2 << 20;

#[test]
fn timestamp_profiles_read_checked_metadata_and_chunked_content() {
    use covalence_cas_vfs::{InodeTimes, Timestamp};

    let times = InodeTimes {
        atime: Timestamp::new(101, 123).unwrap(),
        mtime: Timestamp::new(202, 456).unwrap(),
        ctime: Timestamp::new(303, 789).unwrap(),
    };
    for (profile, id) in [
        (Profile::TIMESTAMPS, TIMESTAMP_PROFILE),
        (Profile::TIMESTAMPS_32K, TIMESTAMP_32K_PROFILE),
        (Profile::WORKER, WORKER_PROFILE),
    ] {
        let path = Path::parse("dir/file").unwrap();
        let bytes = vec![5; profile.chunk_size() as usize + 5];
        let tree = Tree::empty(MemoryCas::default().into_dyn(), profile)
            .unwrap()
            .write(&path, &bytes, false)
            .unwrap();
        let file = tree.lookup(&path).unwrap().unwrap();
        let file_mode = profile.has_modes().then_some(0o640);
        let dir = tree.subtree(&Path::parse("dir").unwrap()).unwrap();
        let dir_mode = profile.has_modes().then_some(0o750);
        let dir = dir
            .edit_with_metadata([(
                Path::parse("file").unwrap(),
                Some((
                    file,
                    InodeMetadata {
                        times,
                        mode: file_mode,
                    },
                )),
            )])
            .unwrap()
            .with_directory_metadata(InodeMetadata {
                times,
                mode: dir_mode,
            })
            .unwrap();
        let tree = tree
            .insert(&Path::parse("dir").unwrap(), Entry::directory(dir.root()))
            .unwrap();
        let probe = Probe::default();
        let revoked = Arc::new(AtomicBool::new(false));
        let deny = revoked.clone();
        let denied_cid = dir.root().into();
        let view = View::new(
            scope("reader"),
            Arc::new(move |scope: &Scope, op, key: &Cid32| {
                if *key == denied_cid && deny.load(Ordering::Relaxed) {
                    return Err(CheckedError::Denied);
                }
                allow(scope, op, key)
            }),
            Arc::new(Remote(probe, tree.cas().clone())),
        );
        let mount = ReadOnly::new_with_profile(tree.root().into(), profile, view, LIMIT).unwrap();
        assert_eq!(mount.info().unwrap().profile, id);
        let dir = mount.lookup(1, b"dir").unwrap();
        let file = mount.lookup(dir.ino, b"file").unwrap();
        let listed = mount.readdir(dir.ino, None, 1).unwrap().remove(0).1;
        for (node, mode) in [(dir, dir_mode), (file, file_mode), (listed, file_mode)] {
            assert_eq!(node.mode, mode);
            assert_eq!(Some(node.atime), times.atime.to_system_time());
            assert_eq!(Some(node.mtime), times.mtime.to_system_time());
            assert_eq!(Some(node.ctime), times.ctime.to_system_time());
        }
        assert_eq!(mount.getattr(file.ino).unwrap(), file);
        assert_eq!(
            mount.read(file.ino, profile.chunk_size() - 1, 6).unwrap(),
            [5; 6]
        );
        revoked.store(true, Ordering::Relaxed);
        check_errno(mount.getattr(dir.ino), libc::EACCES);
        check_errno(mount.getattr(file.ino), libc::EACCES);
        check_errno(mount.lookup(dir.ino, b"file"), libc::EACCES);
        check_errno(mount.readdir(dir.ino, None, 1), libc::EACCES);
        check_errno(mount.read(file.ino, 0, 1), libc::EACCES);
    }
}

#[test]
fn plain_directory_pages_do_not_consume_identity_budget() {
    let tree = tree()
        .write(&Path::parse("one").unwrap(), b"a", false)
        .unwrap()
        .write(&Path::parse("two").unwrap(), b"b", false)
        .unwrap();
    let mount = Probe::default().mount(&tree).unwrap();
    mount.inodes.lock().unwrap().limit_paths = 2;
    let page = mount.readdir(1, None, 2).unwrap();
    assert_eq!(page.len(), 2);
    assert!(page.iter().all(|(_, node)| node.ino == UNKNOWN_INODE));
    mount.inodes.lock().unwrap().limit_bytes = 0;
    check_errno(mount.lookup(1, b"two"), libc::ENOSPC);
    mount.inodes.lock().unwrap().limit_bytes = 3;
    let retained = mount.lookup(1, b"two").unwrap();
    assert_eq!(mount.parent(retained.ino).unwrap(), Some(1));
    assert!(mount.is_linked(retained.ino).unwrap());
    check_errno(mount.lookup(1, b"one"), libc::ENOSPC);
    assert_eq!(mount.lookup(1, b"two").unwrap(), retained);
    mount.forget(retained.ino, 2);
    let reused = mount.lookup(1, b"one").unwrap();
    assert_eq!(reused.ino, retained.ino);
    assert_eq!(reused.generation, retained.generation + 1);
}

#[test]
fn dotdot_does_not_reallocate_a_forgotten_parent() {
    let tree = tree()
        .make_directory(&Path::parse("parent/child").unwrap())
        .unwrap();
    let mount = Probe::default().mount(&tree).unwrap();
    mount.inodes.lock().unwrap().limit_paths = 3;
    let parent = mount.lookup(1, b"parent").unwrap();
    let child = mount.lookup(parent.ino, b"child").unwrap();
    mount.open(child.ino, false).unwrap();
    mount.forget(parent.ino, 1);
    mount.forget(child.ino, 1);
    assert_eq!(mount.parent(child.ino).unwrap(), Some(UNKNOWN_INODE));
    let again = mount.lookup(1, b"parent").unwrap();
    assert_eq!(again.ino, parent.ino);
    assert_eq!(again.generation, parent.generation + 1);
    assert_eq!(mount.parent(child.ino).unwrap(), Some(again.ino));
    mount.close(child.ino);
    check_errno(mount.getattr(child.ino), libc::ESTALE);
}

#[derive(Clone, Default)]
struct Probe(Arc<Mutex<Trace>>);

#[derive(Default)]
struct Trace {
    gets: Vec<Cid32>,
    fault: Option<(Cid32, Fault)>,
}

#[derive(Clone, Copy)]
enum Fault {
    Fail(i32),
    WrongFact,
    DamagedBytes,
    Short,
    Bounds,
}

struct Remote(Probe, Arc<dyn Cas>);

impl Provider for Remote {
    fn read(&self, query: &Query<'_>) -> Result<Option<Evidence>, CheckedError> {
        let cid = query.key();
        let mut trace = self.0.0.lock().unwrap();
        trace.gets.push(cid);
        if let Some((key, fault)) = trace.fault
            && key == cid
        {
            return match fault {
                Fault::Fail(libc::ENOENT) => Ok(None),
                Fault::Fail(libc::EACCES) => Err(CheckedError::Denied),
                Fault::Fail(code) => Err(errno(code).into()),
                Fault::WrongFact => Ok(Some(Evidence::Fact(
                    Fact::<Blake3>::of("other object".into()).widen(),
                ))),
                Fault::DamagedBytes => Ok(self.1.get_unchecked(&cid)?.map(|bytes| {
                    let mut damaged = bytes.to_vec();
                    *damaged.last_mut().unwrap() ^= 1;
                    Evidence::Vouched(Vouched(damaged.into()))
                })),
                Fault::Short => Ok(self.1.get_unchecked(&cid)?.map(|bytes| {
                    Evidence::Vouched(Vouched(bytes.slice(..bytes.len().saturating_sub(1))))
                })),
                Fault::Bounds => Err(CheckedError::Bounds),
            };
        }
        Ok(self
            .1
            .get_unchecked(&cid)?
            .map(|bytes| Evidence::Vouched(Vouched(bytes))))
    }
}

fn scope(principal: &str) -> Scope {
    Scope::new(
        principal.into(),
        "fixture".into(),
        "origin".into(),
        1,
        Instant::now() + Duration::from_secs(60),
    )
}

fn allow(_: &Scope, op: Operation, _: &Cid32) -> Result<(), CheckedError> {
    if op == Operation::Read {
        Ok(())
    } else {
        Err(CheckedError::Denied)
    }
}

impl Probe {
    fn mount(&self, tree: &Tree) -> io::Result<ReadOnly> {
        let provider = Arc::new(Remote(self.clone(), tree.cas().clone()));
        ReadOnly::new(
            tree.root().into(),
            View::new(scope("reader"), Arc::new(allow), provider),
            LIMIT,
        )
    }

    fn fail(&self, cid: Cid32, fault: Fault) {
        self.0.lock().unwrap().fault = Some((cid, fault));
    }

    fn raw_gets(&self) -> Vec<Cid32> {
        std::mem::take(&mut self.0.lock().unwrap().gets)
            .into_iter()
            .filter(|cid| cid.format() == Format::BLAKE3)
            .collect()
    }
}

fn tree() -> Tree {
    Tree::empty(MemoryCas::default().into_dyn(), Profile::CANDIDATE).unwrap()
}

fn check_errno<T>(result: io::Result<T>, expected: i32) {
    assert_eq!(result.err().and_then(|e| e.raw_os_error()), Some(expected));
}

#[test]
fn profile_names_and_inode_identity() {
    let tree = tree()
        .write(&Path::parse(b"\xff").unwrap(), b"same", true)
        .unwrap()
        .write(&Path::parse("copy").unwrap(), b"same", false)
        .unwrap()
        .insert(
            &Path::parse("link").unwrap(),
            Entry::symlink(&b"../\xff"[..]),
        )
        .unwrap()
        .make_directory(&Path::parse("empty/nested").unwrap())
        .unwrap();
    let probe = Probe::default();
    let mount = probe.mount(&tree).unwrap();
    let info = mount.info().unwrap();
    assert_eq!(info.origin, tree.root().into());
    assert_eq!(info.profile, Profile::CANDIDATE.to_string());
    assert_eq!(info.workspace_id, 0);
    assert!(!info.writable);
    let mut rows = mount.readdir(1, None, 2).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(probe.raw_gets(), [Cid32::from(Blake3::of(b"same"))]);
    let next = mount.readdir(1, Some(&rows[1].0), 2).unwrap();
    assert_eq!(next.len(), 2);
    rows.extend(next);
    assert!(mount.readdir(1, Some(b"\xff"), 2).unwrap().is_empty());
    assert!(mount.readdir(1, None, 0).unwrap().is_empty());
    let names: Vec<_> = rows.iter().map(|(name, _)| name.as_slice()).collect();
    assert_eq!(names, [&b"copy"[..], b"empty", b"link", b"\xff"]);
    for (name, hint) in &mut rows {
        assert_eq!(hint.ino, UNKNOWN_INODE);
        let node = mount.lookup(1, name).unwrap();
        assert_eq!((hint.kind, hint.size), (node.kind, node.size));
        assert_eq!(node, mount.getattr(node.ino).unwrap());
        *hint = node;
    }
    let copy = rows[0].1;
    let binary = rows[3].1;
    assert_eq!((binary.kind, binary.size), (Kind::File(true), 4));
    assert_eq!(copy.kind, Kind::File(false));
    assert_ne!(copy.ino, binary.ino);
    mount.open(binary.ino, false).unwrap();
    mount.close(binary.ino);
    assert_eq!(mount.lookup(1, b"\xff").unwrap(), binary);
    let link = rows[2].1;
    assert_eq!((link.kind, link.size), (Kind::Symlink, 4));
    assert_eq!(mount.readlink(link.ino).unwrap(), b"../\xff");
    check_errno(mount.readlink(copy.ino), libc::EINVAL);
    check_errno(mount.open(link.ino, false), libc::ELOOP);
    let empty = mount.lookup(rows[1].1.ino, b"nested").unwrap();
    assert_eq!(empty.kind, Kind::Directory);
    assert!(mount.readdir(empty.ino, None, 1).unwrap().is_empty());
    check_errno(mount.lookup(copy.ino, b"child"), libc::ENOTDIR);
    for name in [&b""[..], b".", b"..", b"a/b", b"x\0y"] {
        check_errno(mount.lookup(1, name), libc::EINVAL);
    }
    check_errno(mount.lookup(1, &[b'z'; 256]), libc::ENAMETOOLONG);
    check_errno(mount.getattr(0), libc::ESTALE);
}

#[test]
fn failed_block_reads_never_prove_absence_or_survive_revocation() {
    let tree = tree()
        .insert(&Path::parse("link").unwrap(), Entry::symlink("dest"))
        .unwrap();
    let probe = Probe::default();
    let mount = probe.mount(&tree).unwrap();
    let link = mount.lookup(1, b"link").unwrap();
    check_errno(mount.lookup(1, b"missing"), libc::ENOENT);
    for (fault, expected) in [
        (Fault::WrongFact, libc::EIO),
        (Fault::DamagedBytes, libc::EIO),
        (Fault::Fail(libc::ENOENT), libc::EIO),
        (Fault::Fail(libc::EACCES), libc::EACCES),
    ] {
        probe.fail(tree.root().into(), fault);
        check_errno(mount.read_info(), expected);
        check_errno(mount.lookup(1, b"missing"), expected);
        check_errno(mount.getattr(link.ino), expected);
        check_errno(mount.readdir(1, None, 1), expected);
        check_errno(mount.readlink(link.ino), expected);
        check_errno(probe.mount(&tree), expected);
    }
}

#[test]
fn warmed_shared_subtree_rechecks_each_mounts_grant() {
    let tree = tree()
        .write(&Path::parse("dir/file").unwrap(), b"ok", false)
        .unwrap();
    let target = tree
        .subtree(&Path::parse("dir").unwrap())
        .unwrap()
        .root()
        .into();
    let revoked = Arc::new(AtomicBool::new(false));
    let policy = {
        let revoked = revoked.clone();
        Arc::new(move |scope: &Scope, op: Operation, key: &Cid32| {
            if scope.principal() == "a" && *key == target && revoked.load(Ordering::SeqCst) {
                Err(CheckedError::Denied)
            } else {
                allow(scope, op, key)
            }
        })
    };
    let provider = Arc::new(Cache::new(
        Arc::new(Remote(Probe::default(), tree.cas().clone())),
        8,
        LIMIT,
    ));
    let view = View::new(scope("a"), policy, provider);
    let b = ReadOnly::new(tree.root().into(), view.with_scope(scope("b")), LIMIT).unwrap();
    let a = ReadOnly::new(tree.root().into(), view, LIMIT).unwrap();
    let mut held = Vec::new();
    for mount in [&a, &b] {
        let dir = mount.lookup(1, b"dir").unwrap();
        let file = mount.lookup(dir.ino, b"file").unwrap();
        mount.open(file.ino, false).unwrap();
        mount.forget(file.ino, 1);
        check_errno(mount.lookup(dir.ino, b"absent"), libc::ENOENT);
        assert_eq!(mount.read(file.ino, 0, 2).unwrap(), b"ok");
        held.push((dir.ino, file.ino));
    }
    revoked.store(true, Ordering::SeqCst);
    let (dir, file) = held[0];
    check_errno(a.lookup(dir, b"file"), libc::EACCES);
    check_errno(a.lookup(dir, b"absent"), libc::EACCES);
    check_errno(a.getattr(file), libc::EACCES);
    check_errno(a.read(file, 0, 2), libc::EACCES);
    assert_eq!(b.read(held[1].1, 0, 2).unwrap(), b"ok");
    revoked.store(false, Ordering::SeqCst);
    assert_eq!(a.read(file, 0, 2).unwrap(), b"ok");
    a.close(file);
    check_errno(a.getattr(file), libc::ESTALE);
}

#[test]
fn warmed_lookup_rechecks_intermediate_map_blocks_and_file_extent() {
    let base = tree();
    let empty = file::store(base.cas().as_ref(), Profile::CANDIDATE, &[]).unwrap();
    let entries = (0..1000).map(|i| {
        let path = Path::parse(format!("dir/{i:04}")).unwrap();
        (path, Entry::file(empty))
    });
    let tree = Tree::build(base.cas().clone(), Profile::CANDIDATE, entries).unwrap();
    let probe = Probe::default();
    let mount = probe.mount(&tree).unwrap();
    let dir = mount.lookup(1, b"dir").unwrap();
    let reads = || std::mem::take(&mut probe.0.lock().unwrap().gets);
    reads();
    let file = mount.lookup(dir.ino, b"0499").unwrap();
    assert!(
        mount
            .inodes
            .lock()
            .unwrap()
            .identity(file.ino)
            .unwrap()
            .0
            .resolved
            .is_some()
    );
    let first = reads();
    check_errno(mount.lookup(1, b"dir\x000499"), libc::EINVAL);
    assert!(
        first.len() >= 4,
        "expected a branched directory and file extent"
    );
    assert_eq!(first[0], tree.root().into());
    assert_eq!(first.last(), Some(&empty.link.cid().into()));
    assert_eq!(mount.lookup(dir.ino, b"0499").unwrap(), file);
    assert_eq!(reads(), first);

    for cid in first {
        probe.fail(cid, Fault::Fail(libc::EACCES));
        check_errno(mount.lookup(dir.ino, b"0499"), libc::EACCES);
        check_errno(mount.getattr(file.ino), libc::EACCES);
        probe.fail(cid, Fault::Fail(libc::ENOENT));
        check_errno(mount.lookup(dir.ino, b"0499"), libc::EIO);
        check_errno(mount.getattr(file.ino), libc::EIO);
        probe.fail(cid, Fault::WrongFact);
        check_errno(mount.getattr(file.ino), libc::EIO);
    }
    probe.0.lock().unwrap().fault = None;
    mount.forget(file.ino, 2);
    check_errno(mount.getattr(file.ino), libc::ESTALE);
    let again = mount.lookup(dir.ino, b"0499").unwrap();
    assert_eq!(
        (again.ino, again.generation),
        (file.ino, file.generation + 1)
    );
}

#[test]
fn held_attributes_survive_parent_slot_reuse_and_recheck_the_original_path() {
    let tree = tree()
        .write(&Path::parse("parent/file").unwrap(), b"original", false)
        .unwrap()
        .make_directory(&Path::parse("other").unwrap())
        .unwrap();
    let probe = Probe::default();
    let mount = probe.mount(&tree).unwrap();
    let parent = mount.lookup(1, b"parent").unwrap();
    let file = mount.lookup(parent.ino, b"file").unwrap();
    mount.open(file.ino, false).unwrap();
    mount.forget(file.ino, 1);
    mount.forget(parent.ino, 1);
    let other = mount.lookup(1, b"other").unwrap();
    assert_eq!(
        (other.ino, other.generation),
        (parent.ino, parent.generation + 1)
    );
    assert_eq!(mount.getattr(file.ino).unwrap(), file);

    let extent = Cid32::from(Blake3::of(b"original"));
    probe.fail(extent, Fault::Fail(libc::EACCES));
    check_errno(mount.getattr(file.ino), libc::EACCES);
    check_errno(mount.lookup(file.ino, b"below-file"), libc::ENOTDIR);
    mount.close(file.ino);
    check_errno(mount.getattr(file.ino), libc::ESTALE);
}

#[test]
fn long_lookup_paths_fall_back_to_checked_traversal() {
    let path = Path::parse("a/b/c/d/e/f/g/h/i/j/file").unwrap();
    let tree = tree().write(&path, b"data", false).unwrap();
    let probe = Probe::default();
    let mount = probe.mount(&tree).unwrap();
    let file = path
        .names()
        .fold(mount.getattr(1).unwrap(), |parent, name| {
            mount.lookup(parent.ino, name).unwrap()
        });
    assert!(
        mount
            .inodes
            .lock()
            .unwrap()
            .identity(file.ino)
            .unwrap()
            .0
            .resolved
            .is_none()
    );
    assert_eq!(mount.getattr(file.ino).unwrap(), file);
    probe.fail(tree.root().into(), Fault::Fail(libc::EACCES));
    check_errno(mount.getattr(file.ino), libc::EACCES);
}

#[test]
fn root_metadata_rechecks_its_leftmost_leaf_after_admission() {
    let base = tree();
    let content = file::store(base.cas().as_ref(), Profile::CANDIDATE, &[]).unwrap();
    let tree = Tree::build(
        base.cas().clone(),
        Profile::CANDIDATE,
        (0..1000).map(|i| {
            (
                Path::parse(format!("n{i:04}")).unwrap(),
                Entry::file(content),
            )
        }),
    )
    .unwrap();
    let probe = Probe::default();
    let mount = probe.mount(&tree).unwrap();
    let reads = mount.root_reads.get().unwrap();
    assert!(reads.len() > 1);
    let leaf = *reads.last().unwrap();
    mount.read_info().unwrap();
    probe.fail(leaf, Fault::Fail(libc::EACCES));
    check_errno(mount.info(), libc::EACCES);
    check_errno(mount.getattr(1), libc::EACCES);
    probe.fail(tree.root().into(), Fault::Fail(libc::EACCES));
    check_errno(mount.lookup(1, b"n0999"), libc::EACCES);
}

#[test]
fn a_matching_cid_does_not_prove_a_directory() {
    let bogus = Fact::<Blake3>::of("not a directory".into())
        .widen::<covalence_lib_cid::Packed32>()
        .with_codec(covalence_lib_cid::Multicodec::DAG_CBOR)
        .unwrap();
    let base = tree();
    let root = bogus.claim().cast().unwrap();
    base.cas().put_fact(bogus).unwrap();
    check_errno(Probe::default().mount(&base.at(root)), libc::EIO);
}

fn check_extent_error(mount: &ReadOnly, ino: Inode, declared: u64, code: i32) {
    check_errno(mount.lookup(1, b"file"), code);
    check_errno(mount.readdir(1, None, 1), code);
    check_errno(mount.getattr(ino), code);
    for (offset, size) in [(0, 1), (declared, 1), (u64::MAX, 1), (0, 0)] {
        check_errno(mount.read(ino, offset, size), code);
    }
}

#[test]
fn stat_and_read_require_matching_flat_and_manifest_extents() {
    let path = Path::parse("file").unwrap();
    for length in [2, Profile::CANDIDATE.chunk_size() as usize + 2] {
        let valid = tree().write(&path, &vec![7; length], false).unwrap();
        let content = valid.content(&path).unwrap();
        for size in [content.size - 1, content.size + 1] {
            let bad = valid
                .insert(&path, Entry::file(Content { size, ..content }))
                .unwrap();
            let mount = Probe::default().mount(&bad).unwrap();
            let (ino, _) = mount.acquire_lookup(path.clone(), None).unwrap();
            check_extent_error(&mount, ino, size, libc::EIO);
        }
        let probe = Probe::default();
        let mount = probe.mount(&valid).unwrap();
        let node = mount.lookup(1, b"file").unwrap();
        let extent_key = content.link.to_string().parse().unwrap();
        for (fault, code) in [
            (Fault::Fail(libc::ENOENT), libc::EIO),
            (Fault::Fail(libc::EACCES), libc::EACCES),
            (Fault::DamagedBytes, libc::EIO),
        ] {
            probe.fail(extent_key, fault);
            check_extent_error(&mount, node.ino, node.size, code);
        }
    }
}

#[test]
fn stat_and_eof_cannot_bypass_the_block_budget() {
    let path = Path::parse("file").unwrap();
    let valid = tree().write(&path, &[0; 4096], false).unwrap();
    let provider = Arc::new(Remote(Probe::default(), valid.cas().clone()));
    let view = View::new(scope("reader"), Arc::new(allow), provider);
    let mount = ReadOnly::new(valid.root().into(), view, 1024).unwrap();
    let (ino, _) = mount.acquire_lookup(path, None).unwrap();
    check_extent_error(&mount, ino, 4096, libc::EIO);
}

#[test]
fn revoking_only_the_root_grant_denies_the_live_control_engine() {
    use crate::control::{Engine, FRAME_SIZE, GET_INFO};

    let tree = tree()
        .write(&Path::parse("file").unwrap(), b"ok", false)
        .unwrap();
    let root = tree.root().into();
    let granted = Arc::new(AtomicBool::new(true));
    let state = granted.clone();
    let policy = move |scope: &Scope, op: Operation, key: &Cid32| {
        if *key == root && !state.load(Ordering::SeqCst) {
            return Err(CheckedError::Denied);
        }
        allow(scope, op, key)
    };
    let provider = Arc::new(Remote(Probe::default(), tree.cas().clone()));
    let view = View::new(
        scope("owner"),
        Arc::new(policy),
        Arc::new(Cache::new(provider, 8, LIMIT)),
    );
    let mount = Arc::new(ReadOnly::new(root, view, LIMIT).unwrap());
    let engine = Engine::new(12, 23, mount.clone());
    let mut frame = [0; FRAME_SIZE];
    frame[..2].copy_from_slice(&1u16.to_le_bytes());
    frame[2..4].copy_from_slice(&(FRAME_SIZE as u16).to_le_bytes());
    let info = || engine.dispatch(12, 23, GET_INFO, &frame);
    let initial = info().unwrap();
    assert_eq!(mount.read_info().unwrap().origin, root);
    granted.store(false, Ordering::SeqCst);
    check_errno(mount.info(), libc::EACCES);
    check_errno(mount.read_info(), libc::EACCES);
    assert_eq!(info(), Err(libc::EACCES));
    granted.store(true, Ordering::SeqCst);
    assert_eq!(info().unwrap(), initial);
}

#[test]
fn warm_facts_require_live_scoped_grants_and_only_good_evidence_is_cached() {
    let tree = tree()
        .write(&Path::parse("private").unwrap(), b"secret", false)
        .unwrap();
    let cid = Cid32::from(Blake3::of(b"secret"));
    let trace = Probe::default();
    let cache = Arc::new(Cache::new(
        Arc::new(Remote(trace.clone(), tree.cas().clone())),
        8,
        LIMIT,
    ));
    let granted = Arc::new(AtomicBool::new(true));
    let state = granted.clone();
    let policy = Arc::new(move |scope: &Scope, op: Operation, key: &Cid32| {
        if op == Operation::Read
            && (*key != cid || (scope.principal() == "owner" && state.load(Ordering::SeqCst)))
        {
            Ok(())
        } else {
            Err(CheckedError::Denied)
        }
    });
    let owner = View::new(scope("owner"), policy, cache);
    let other = owner.with_scope(scope("other"));
    let root = tree.root().into();
    let mount = ReadOnly::new(root, owner, LIMIT).unwrap();
    assert_eq!(mount.kernel_cache(), crate::backend::KernelCache::Off);
    trace.fail(cid, Fault::DamagedBytes);
    check_errno(mount.lookup(1, b"private"), libc::EIO);
    trace.0.lock().unwrap().fault = None;
    let file = mount.lookup(1, b"private").unwrap();
    assert_eq!(mount.read(file.ino, 0, 6).unwrap(), b"secret");
    assert_eq!(trace.raw_gets(), [cid, cid]);
    granted.store(false, Ordering::SeqCst);
    check_errno(mount.read(file.ino, 0, 6), libc::EACCES);
    let other = ReadOnly::new(root, other, LIMIT).unwrap();
    check_errno(other.lookup(1, b"private"), libc::EACCES);
    check_errno(mount.getattr(file.ino), libc::EACCES);
    check_errno(mount.read(file.ino, 6, 1), libc::EACCES);
    granted.store(true, Ordering::SeqCst);
    assert_eq!(mount.read(file.ino, 0, 6).unwrap(), b"secret");
    assert!(trace.raw_gets().is_empty());
}

#[test]
fn lazy_checked_ranges_are_all_or_error() {
    let chunk = Profile::CANDIDATE.chunk_size() as usize;
    let mut bytes = vec![1; chunk * 2 + 3];
    bytes[chunk..2 * chunk].fill(2);
    bytes[2 * chunk..].fill(3);
    let tree = tree()
        .write(&Path::parse("big").unwrap(), &bytes, false)
        .unwrap();
    let probe = Probe::default();
    let mount = probe.mount(&tree).unwrap();
    let file = mount.lookup(1, b"big").unwrap();
    let [first, second, last] = [
        &bytes[..chunk],
        &bytes[chunk..2 * chunk],
        &bytes[2 * chunk..],
    ]
    .map(|leaf| Cid32::from(Blake3::of(leaf)));
    assert!(probe.raw_gets().is_empty());
    assert_eq!(mount.read(file.ino, chunk as u64 + 7, 2).unwrap(), [2, 2]);
    assert_eq!(probe.raw_gets(), [second]);
    assert_eq!(mount.read(file.ino, file.size - 2, 9).unwrap(), [3, 3]);
    assert_eq!(probe.raw_gets(), [last]);
    assert!(mount.read(file.ino, u64::MAX, u32::MAX).unwrap().is_empty());
    assert!(mount.read(file.ino, 0, 0).unwrap().is_empty());
    assert!(probe.raw_gets().is_empty());
    assert_eq!(mount.read(file.ino, chunk as u64 - 1, 2).unwrap(), [1, 2]);
    assert_eq!(probe.raw_gets(), [first, second]);
    for fault in [
        Fault::WrongFact,
        Fault::DamagedBytes,
        Fault::Fail(libc::ENOENT),
    ] {
        probe.fail(second, fault);
        check_errno(mount.read(file.ino, chunk as u64 - 1, 2), libc::EIO);
        assert_eq!(probe.raw_gets(), [first, second]);
    }
}

#[test]
fn eof_tracks_the_pinned_file_version_and_short_evidence_is_not_eof() {
    let path = Path::parse("file").unwrap();
    let first = tree().write(&path, b"ab", false).unwrap();
    let next = first.write(&path, b"abcd", false).unwrap();
    let trace = Probe::default();
    let old_mount = trace.mount(&first).unwrap();
    let new_mount = trace.mount(&next).unwrap();
    let old_file = old_mount.lookup(1, b"file").unwrap().ino;
    let new_file = new_mount.lookup(1, b"file").unwrap().ino;
    assert_eq!(old_mount.read(old_file, 1, u32::MAX).unwrap(), b"b");
    assert!(old_mount.read(old_file, 2, u32::MAX).unwrap().is_empty());
    assert_eq!(new_mount.read(new_file, 2, u32::MAX).unwrap(), b"cd");
    trace.raw_gets();
    let cid = Cid32::from(Blake3::of(b"abcd"));
    for (fault, code) in [
        (Fault::Short, libc::EIO),
        (Fault::Bounds, libc::EIO),
        (Fault::Fail(libc::EACCES), libc::EACCES),
    ] {
        trace.fail(cid, fault);
        check_errno(new_mount.read(new_file, 2, u32::MAX), code);
        assert_eq!(trace.raw_gets(), [cid]);
    }
}

#[test]
fn only_a_miss_can_fall_back_to_a_second_provider() {
    let tree = tree()
        .write(&Path::parse("file").unwrap(), b"abcd", false)
        .unwrap();
    let first = Probe::default();
    let second = Probe::default();
    let mirror = Mirrored::new(
        Arc::new(Remote(first.clone(), tree.cas().clone())),
        Arc::new(Remote(second.clone(), tree.cas().clone())),
    );
    let view = View::new(scope("owner"), Arc::new(allow), Arc::new(mirror));
    let mount = ReadOnly::new(tree.root().into(), view, LIMIT).unwrap();
    let file = mount.lookup(1, b"file").unwrap();
    let cid = Cid32::from(Blake3::of(b"abcd"));
    assert_eq!(first.raw_gets(), [cid]);
    for (fault, code) in [
        (Fault::Short, libc::EIO),
        (Fault::Fail(libc::EIO), libc::EIO),
        (Fault::Fail(libc::EACCES), libc::EACCES),
    ] {
        first.fail(cid, fault);
        check_errno(mount.read(file.ino, 1, 99), code);
        assert_eq!(first.raw_gets(), [cid]);
        assert!(second.raw_gets().is_empty());
    }
    first.fail(cid, Fault::Fail(libc::ENOENT));
    assert_eq!(mount.read(file.ino, 1, 99).unwrap(), b"bcd");
    assert_eq!(second.raw_gets(), [cid]);
}

#[test]
fn all_mutations_fail_before_fetching_blocks() {
    let probe = Probe::default();
    let mount = probe.mount(&tree()).unwrap();
    probe.0.lock().unwrap().gets.clear();
    check_errno(mount.open(1, true), libc::EROFS);
    check_errno(
        mount.create(1, b"link", Kind::Symlink, Some(b"a"), None),
        libc::EROFS,
    );
    check_errno(mount.write(7, 0, b"x"), libc::EROFS);
    check_errno(mount.setattr(7, Some(2), Some(true)), libc::EROFS);
    check_errno(mount.rename(1, b"from", 1, b"to", false), libc::EROFS);
    check_errno(mount.unlink(1, b"absent", true), libc::EROFS);
    fn is_readonly<T>(reply: Result<T, ControlError>) -> bool {
        matches!(reply, Err(ControlError::Io(error)) if error.raw_os_error() == Some(libc::EROFS))
    }
    assert!(is_readonly(mount.apply(Apply {
        request_id: [1; 16],
        expected_revision: 0,
        edits: &[]
    })));
    assert!(is_readonly(mount.snapshot(Snapshot {
        request_id: [1; 16],
        basis: Basis::Both,
        durability: Durability::Local,
    })));
    assert!(probe.0.lock().unwrap().gets.is_empty());
}

#[test]
fn online_checked_range_matches_revocation_vectors() {
    use covalence_cas_checked::IrohProof;
    use covalence_lib_cid::range::IrohOutboard;
    use std::ops::Range;

    struct OnlineProvider {
        cas: Arc<dyn Cas>,
        corrupt: Arc<AtomicBool>,
    }

    impl Provider for OnlineProvider {
        fn read(&self, query: &Query<'_>) -> Result<Option<Evidence>, CheckedError> {
            Ok(self
                .cas
                .get_unchecked(&query.key())?
                .map(|bytes| Evidence::Vouched(Vouched(bytes))))
        }

        fn prove(
            &self,
            query: &Query<'_>,
            range: Range<u64>,
        ) -> Result<Option<IrohProof>, CheckedError> {
            let Some(bytes) = self.cas.get_unchecked(&query.key())? else {
                return Ok(None);
            };
            let fact = Fact::<Blake3>::of(bytes);
            let outboard = IrohOutboard::new(fact, LIMIT).map_err(|_| CheckedError::Corrupt)?;
            let mut proof = outboard
                .prove(range, query.max_bytes())
                .map_err(|_| CheckedError::Corrupt)?;
            if self.corrupt.load(Ordering::SeqCst) {
                let mut damaged = proof.bytes.to_vec();
                *damaged.last_mut().unwrap() ^= 1;
                proof.bytes = damaged.into();
            }
            Ok(Some(proof))
        }
    }

    let path = Path::parse("file").unwrap();
    let valid = tree().write(&path, b"01234567", false).unwrap();
    let content = valid.content(&path).unwrap();
    let mismatched = valid
        .insert(
            &path,
            Entry::file(Content {
                size: content.size - 1,
                ..content
            }),
        )
        .unwrap();

    let limits = Limits {
        inode_slots: 16,
        inode_path_bytes: 1024,
        read_bytes: 4,
        proof_bytes: LIMIT,
        record_bytes: LIMIT,
    };

    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../prototypes/cas-provider-laws/vectors/revocation-delivery.json"
    ))
    .unwrap();
    for row in vectors["checked_range"].as_array().unwrap() {
        let within_cap = row["within_cap"].as_bool().unwrap();
        let verified = row["verified"].as_bool().unwrap();
        let same_extent = row["same_extent"].as_bool().unwrap();
        let live = row["live"].as_bool().unwrap();
        let expected_errno = row["errno"].as_i64().unwrap() as i32;

        let tree_for_row = if same_extent { &valid } else { &mismatched };
        let granted = Arc::new(AtomicBool::new(true));
        let corrupt = Arc::new(AtomicBool::new(false));
        let policy = {
            let granted = granted.clone();
            Arc::new(move |_: &Scope, op: Operation, _: &Cid32| {
                if op == Operation::Read && granted.load(Ordering::SeqCst) {
                    Ok(())
                } else {
                    Err(CheckedError::Denied)
                }
            })
        };
        let provider = Arc::new(OnlineProvider {
            cas: tree_for_row.cas().clone(),
            corrupt: corrupt.clone(),
        });
        let view = View::new(scope("reader"), policy, provider);
        let mount = ReadOnly::online(tree_for_row.root().into(), view, LIMIT, limits).unwrap();
        let (ino, _) = mount.acquire_lookup(path.clone(), None).unwrap();

        corrupt.store(!verified, Ordering::SeqCst);
        granted.store(live, Ordering::SeqCst);
        let size = if within_cap { 4 } else { 5 };
        let result = mount.read(ino, 0, size);
        if expected_errno == 0 {
            assert_eq!(result.unwrap(), b"0123", "{row}");
        } else {
            check_errno(result, expected_errno);
        }
    }
}
