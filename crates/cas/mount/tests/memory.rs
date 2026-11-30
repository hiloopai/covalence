#![cfg(all(target_os = "linux", feature = "fuse"))]

use std::fmt::Debug;
use std::io::Result;
use std::sync::{Arc, Barrier};
use std::thread;

use covalence_cas_mount::backend::{Backend, Basis, ControlError, Durability, Kind, Snapshot};
use covalence_cas_mount::memory::Memory;

const ROOT: u64 = 1;

fn errno<T: Debug>(result: Result<T>, expected: i32) {
    assert_eq!(result.unwrap_err().raw_os_error(), Some(expected));
}

#[test]
fn fixture_preserves_bytes_modes_and_empty_directories() -> Result<()> {
    let memory = Memory::fixture(false);
    let origin = memory.info()?.origin;
    let nested = memory.lookup(ROOT, b"nested")?;
    let empty = memory.lookup(nested.ino, b"empty")?;
    assert!(memory.readdir(empty.ino, None, 64)?.is_empty());
    let names: Vec<_> = memory
        .readdir(ROOT, None, 64)?
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(
        names,
        [b"large".as_slice(), b"link", b"nested", b"run", b"\xff"]
    );
    assert_eq!(memory.lookup(ROOT, b"run")?.kind, Kind::File(true));
    let link = memory.lookup(ROOT, b"link")?;
    memory.open(link.ino, false)?;
    assert_eq!(memory.readlink(link.ino)?, b"run");
    memory.close(link.ino);
    let large = memory.lookup(ROOT, b"large")?;
    assert_eq!(large.size, 2 * 1024 * 1024 + 1);
    assert_eq!(memory.read(large.ino, large.size - 2, 8)?, [0x5a; 2]);
    assert!(memory.read(large.ino, u64::MAX, u32::MAX)?.is_empty());
    errno(memory.open(large.ino, true), 30);
    errno(memory.write(large.ino, 0, b"x"), 30);
    errno(memory.create(ROOT, b"x", Kind::Directory, None, None), 30);
    errno(memory.unlink(ROOT, b"run", false), 30);
    errno(memory.rename(ROOT, b"link", ROOT, b"renamed", false), 30);
    errno(memory.setattr(large.ino, Some(0), Some(true)), 30);
    assert_eq!(memory.info()?.revision, 0);
    assert_eq!(origin, Memory::fixture(true).info()?.origin);
    Ok(())
}

#[test]
fn replaced_and_unlinked_inodes_survive_until_last_close() -> Result<()> {
    let memory = Memory::new(true);
    let src = memory.create(ROOT, b"\xfe", Kind::File(false), None, Some(true))?;
    let dst = memory.create(ROOT, b"\xff", Kind::File(true), None, None)?;
    memory.open(src.ino, false)?;
    memory.open(dst.ino, false)?;
    memory.write(dst.ino, 0, b"old")?;
    memory.rename(ROOT, b"\xfe", ROOT, b"\xff", false)?;
    errno(memory.lookup(ROOT, b"\xfe"), 2);
    assert_eq!(memory.lookup(ROOT, b"\xff")?, src);
    assert_eq!(memory.read(dst.ino, 0, 3)?, b"old");
    memory.unlink(ROOT, b"\xff", false)?;
    let fresh = memory.create(ROOT, b"\xff", Kind::File(false), None, None)?;
    assert_ne!(fresh.ino, src.ino);
    assert_ne!(fresh.ino, dst.ino);
    memory.close(src.ino);
    memory.forget(src.ino, 2);
    memory.write(src.ino, 2, b"new")?;
    assert_eq!(memory.read(src.ino, 0, 9)?, b"\0\0new");
    assert!(memory.read(fresh.ino, 0, 9)?.is_empty());
    assert_eq!(memory.getattr(src.ino)?.generation, src.generation);
    memory.close(src.ino);
    memory.close(dst.ino);
    memory.forget(dst.ino, 1);
    errno(memory.getattr(src.ino), 2);
    errno(memory.getattr(dst.ino), 2);
    Ok(())
}

#[test]
fn invalid_names_cycles_and_failed_replacements_leave_tree_unchanged() -> Result<()> {
    let memory = Memory::new(true);
    let parent = memory.create(ROOT, b"a", Kind::Directory, None, None)?;
    let child = memory.create(parent.ino, b"b", Kind::Directory, None, None)?;
    let empty = memory.create(ROOT, b"empty", Kind::Directory, None, None)?;
    let file = memory.create(ROOT, b"file", Kind::File(false), None, None)?;
    let before = memory.info()?.revision;
    for name in [b"".as_slice(), b".", b"..", b"a/b", b"x\0y"] {
        errno(memory.create(ROOT, name, Kind::Directory, None, None), 22);
    }
    errno(
        memory.create(ROOT, &[1; 256], Kind::Directory, None, None),
        36,
    );
    errno(
        memory.create(file.ino, b"x", Kind::Directory, None, None),
        20,
    );
    errno(memory.rename(ROOT, b"a", child.ino, b"cycle", false), 22);
    errno(memory.rename(ROOT, b"empty", ROOT, b"a", false), 39);
    errno(memory.rename(ROOT, b"file", ROOT, b"empty", false), 21);
    errno(memory.rename(ROOT, b"empty", ROOT, b"file", false), 20);
    errno(memory.rename(ROOT, b"a", ROOT, b"empty", true), 17);
    errno(memory.unlink(ROOT, b"a", true), 39);
    errno(memory.unlink(ROOT, b"empty", false), 21);
    errno(memory.unlink(ROOT, b"file", true), 20);
    assert_eq!(memory.info()?.revision, before);
    assert_eq!(memory.lookup(parent.ino, b"b")?, child);
    assert_eq!(memory.lookup(ROOT, b"empty")?, empty);
    memory.open(empty.ino, false)?;
    memory.rename(parent.ino, b"b", ROOT, b"empty", false)?;
    assert_eq!(memory.lookup(ROOT, b"empty")?, child);
    assert!(memory.readdir(parent.ino, None, 64)?.is_empty());
    errno(
        memory.create(empty.ino, b"orphan", Kind::File(false), None, None),
        2,
    );
    memory.close(empty.ino);
    Ok(())
}

#[test]
fn size_and_mode_changes_do_not_partially_apply() -> Result<()> {
    let memory = Memory::new(true);
    let file = memory.create(ROOT, b"file", Kind::File(false), None, None)?;
    memory.write(file.ino, 3, b"abc")?;
    let revision = memory.info()?.revision;
    errno(memory.setattr(file.ino, Some(u64::MAX), Some(true)), 27);
    errno(memory.write(file.ino, u64::MAX, b"x"), 27);
    assert_eq!(memory.write(file.ino, u64::MAX, b"")?, 0);
    assert_eq!(memory.info()?.revision, revision);
    assert_eq!(memory.getattr(file.ino)?.kind, Kind::File(false));
    assert_eq!(memory.read(file.ino, 0, 6)?, b"\0\0\0abc");
    assert_eq!(
        memory.setattr(file.ino, Some(4), Some(true))?.kind,
        Kind::File(true)
    );
    memory.setattr(file.ino, Some(6), None)?;
    assert_eq!(memory.read(file.ino, 0, 6)?, b"\0\0\0a\0\0");
    Ok(())
}

#[test]
fn sync_records_scope_and_failures_without_claiming_a_snapshot() -> Result<()> {
    let memory = Memory::new(true);
    let file = memory.create(ROOT, b"a", Kind::File(false), None, None)?;
    memory.write(file.ino, 0, b"bytes")?;
    memory.fsync(file.ino, false)?;
    assert_eq!(memory.last_sync(), Some((file.ino, false, 2)));
    memory.rename(ROOT, b"a", ROOT, b"b", false)?;
    errno(memory.fsync(ROOT, false), 21);
    errno(memory.fsync(file.ino, true), 20);
    memory.set_full(true);
    errno(memory.fsync(ROOT, true), 28);
    errno(memory.write(file.ino, 0, b"oops"), 28);
    assert_eq!(memory.read(file.ino, 0, 5)?, b"bytes");
    assert_eq!(memory.last_sync(), Some((file.ino, false, 2)));
    memory.set_full(false);
    memory.fsync(ROOT, true)?;
    assert_eq!(memory.last_sync(), Some((ROOT, true, 3)));
    for durability in [Durability::Local, Durability::Hosted] {
        let request = Snapshot {
            request_id: [1; 16],
            basis: Basis::Both,
            durability,
        };
        assert!(matches!(
            memory.snapshot(request),
            Err(ControlError::Unsupported)
        ));
        memory.set_authorized(false);
        assert!(
            matches!(memory.snapshot(request), Err(ControlError::Io(error)) if error.raw_os_error() == Some(13))
        );
        errno(memory.lookup(ROOT, b"absent"), 13);
        errno(memory.read(file.ino, 0, 5), 13);
        errno(memory.write(file.ino, 0, b"oops"), 13);
        errno(memory.fsync(file.ino, false), 13);
        memory.set_authorized(true);
    }
    assert_eq!(memory.info()?.revision, 3);
    Ok(())
}

#[test]
fn concurrent_exclusive_creates_have_a_single_winner() -> Result<()> {
    let memory = Memory::new(true);
    let barrier = Arc::new(Barrier::new(4));
    let created = thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let barrier = barrier.clone();
                let memory = &memory;
                scope.spawn(move || {
                    barrier.wait();
                    memory.create(ROOT, b"same", Kind::File(false), None, None)
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|handle| match handle.join().unwrap() {
                Ok(node) => Some(node),
                Err(error) => {
                    assert_eq!(error.raw_os_error(), Some(17));
                    None
                }
            })
            .collect::<Vec<_>>()
    });
    assert_eq!(created, [memory.lookup(ROOT, b"same")?]);
    assert_eq!(memory.info()?.revision, 1);
    Ok(())
}
#[test]
fn lookup_counts_and_atomic_create_open_outlive_the_name() -> Result<()> {
    let memory = Memory::new(true);
    let file = memory.create(ROOT, b"test", Kind::File(false), None, Some(false))?;
    for _ in 0..3 {
        assert_eq!(memory.lookup(ROOT, b"test")?, file);
    }
    errno(
        memory.create(ROOT, b"test", Kind::File(false), None, Some(true)),
        17,
    );
    memory.unlink(ROOT, b"test", false)?;
    memory.close(file.ino);
    memory.forget(file.ino, 3);
    assert_eq!(memory.getattr(file.ino)?, file);
    memory.set_authorized(false);
    memory.forget(file.ino, 1);
    memory.set_authorized(true);
    errno(memory.getattr(file.ino), 2);
    errno(
        memory.create(ROOT, b"bad", Kind::Directory, None, Some(true)),
        22,
    );
    errno(memory.lookup(ROOT, b"bad"), 2);
    Ok(())
}

#[test]
fn name_cursor_survives_deletion_without_pinning_list_entries() -> Result<()> {
    let memory = Memory::new(true);
    for name in [b"a", b"b", b"\xfe", b"\xff"] {
        let node = memory.create(ROOT, name, Kind::File(false), None, None)?;
        memory.forget(node.ino, 1);
    }
    assert!(memory.readdir(ROOT, None, 0)?.is_empty());
    let first = memory.readdir(ROOT, None, 2)?;
    assert_eq!(first.len(), 2);
    let (cursor, node) = &first[1];
    assert_eq!(cursor, b"b");
    memory.unlink(ROOT, cursor, false)?;
    errno(memory.getattr(node.ino), 2);
    memory.create(ROOT, b"aa", Kind::File(false), None, None)?;
    memory.create(ROOT, b"z", Kind::File(false), None, None)?;
    let names: Vec<_> = memory
        .readdir(ROOT, Some(cursor), 10)?
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(names, [b"z", b"\xfe", b"\xff"]);
    assert!(memory.readdir(ROOT, Some(b"\xff"), 1)?.is_empty());
    Ok(())
}
