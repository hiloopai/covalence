#![cfg(target_os = "linux")]

use std::{
    env, fs, io,
    path::Path,
    process::Command,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use covalence_cas_mount::{
    backend::{Apply, Backend, Basis, ControlError, Durability, Edit, Kind, Outcome, Snapshot},
    control::{Engine, FRAME_SIZE, SNAPSHOT},
};
use covalence_cas_mount_workspace::Adapter;
use covalence_cas_vfs::{Profile, Tree};
use covalence_cas_workspace::{ROOT, Store, WorkspaceId};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn fresh(state: &Path) -> Result<(Store, Adapter)> {
    let store = Store::open(state, None)?;
    let root = Tree::empty(store.cas().clone(), Profile::CANDIDATE)?.root();
    let workspace = store.create(WorkspaceId::from_u64(1), Profile::CANDIDATE, root, true)?;
    Ok((store, Adapter::bind(workspace)?))
}

fn snapshot(id: u8) -> Snapshot {
    Snapshot {
        request_id: [id; 16],
        basis: Basis::Both,
        durability: Durability::Local,
    }
}

#[test]
fn a_spool_directory_barrier_failure_is_not_a_file_dir_or_snapshot_ack() -> Result {
    use covalence_cas_workspace::fault::{Action, Faults};

    for (index, mode) in ["file", "dir", "snapshot"].into_iter().enumerate() {
        let temp = tempfile::tempdir()?;
        let faults = Faults::new();
        let store = Store::open_with(temp.path(), None, faults.clone())?;
        let root = Tree::empty(store.cas().clone(), Profile::CANDIDATE)?.root();
        let workspace = store.create(WorkspaceId::from_u64(1), Profile::CANDIDATE, root, true)?;
        let adapter = Adapter::bind(workspace.clone())?;
        let file = adapter.create(ROOT, b"new", Kind::File(false), None, Some(true))?;
        adapter.write(file.ino, 0, b"from the new spool")?;
        faults.set("spool.dir", Action::Fail);
        let request = snapshot(60 + index as u8);
        if mode == "snapshot" {
            assert!(
                matches!(adapter.snapshot(request), Err(ControlError::Io(error)) if error.raw_os_error() == Some(libc::EIO))
            );
            assert!(workspace.cut(&request.request_id)?.is_none());
        } else {
            let (ino, directory) = if mode == "dir" {
                (ROOT, true)
            } else {
                (file.ino, false)
            };
            assert_eq!(
                adapter.fsync(ino, directory).unwrap_err().raw_os_error(),
                Some(libc::EIO)
            );
            adapter.fsync(ino, directory)?;
        }
        assert!(!faults.armed("spool.dir"));
        assert_eq!(workspace.info()?.version, 0);
        assert!(matches!(adapter.snapshot(request)?, Outcome::Sealed(_)));
        adapter.close(file.ino);
        adapter.forget(file.ino, 1);
    }
    Ok(())
}

#[test]
fn rmdir_after_unlink_preserves_the_remaining_basis_entry() -> Result {
    use covalence_cas_vfs::Path as TreePath;

    let temp = tempfile::tempdir()?;
    let store = Store::open(temp.path(), None)?;
    let basis = Tree::empty(store.cas().clone(), Profile::CANDIDATE)?
        .make_directory(&TreePath::parse(b"src")?)?
        .write(&TreePath::parse(b"src/.keep")?, b"", false)?
        .write(&TreePath::parse(b"src/lemma.lean")?, b"still here", false)?;
    let workspace = store.create(
        WorkspaceId::from_u64(1),
        Profile::CANDIDATE,
        basis.root(),
        true,
    )?;
    let adapter = Adapter::bind(workspace)?;
    let dir = adapter.lookup(ROOT, b"src")?;
    adapter.unlink(dir.ino, b".keep", false)?;
    assert_eq!(
        adapter
            .unlink(ROOT, b"src", true)
            .unwrap_err()
            .raw_os_error(),
        Some(libc::ENOTEMPTY)
    );
    let remaining = adapter.lookup(dir.ino, b"lemma.lean")?;
    assert_eq!(adapter.read(remaining.ino, 0, 10)?, b"still here");
    adapter.forget(remaining.ino, 1);
    adapter.forget(dir.ino, 1);
    Ok(())
}

fn wire(backend: &Arc<Adapter>) -> Result<[u8; FRAME_SIZE]> {
    let fence = backend.fence();
    let engine = Engine::new(65534, fence, backend.clone());
    wire_snapshot(&engine, fence).map_err(Into::into)
}

fn wire_snapshot(engine: &Engine, fence: u64) -> io::Result<[u8; FRAME_SIZE]> {
    let mut request = [0; FRAME_SIZE];
    request[0..2].copy_from_slice(&1u16.to_le_bytes());
    request[2..4].copy_from_slice(&(FRAME_SIZE as u16).to_le_bytes());
    request[8..24].fill(1);
    request[32..36].copy_from_slice(&3u32.to_le_bytes());
    request[36..40].copy_from_slice(&1u32.to_le_bytes());
    engine
        .dispatch(65534, fence, SNAPSHOT, &request)
        .map_err(io::Error::from_raw_os_error)
}

#[test]
fn rotating_only_the_persisted_fence_invalidates_a_cached_journal_receipt() -> Result {
    let temp = tempfile::tempdir()?;
    let (store, adapter) = fresh(temp.path())?;
    let fence = adapter.fence();
    let adapter = Arc::new(adapter);
    let engine = Engine::new(65534, fence, adapter.clone());
    let first = wire_snapshot(&engine, fence)?;
    assert_eq!(wire_snapshot(&engine, fence)?, first);
    let db = covalence_lib_sqlite::Connection::open(
        store
            .dir()
            .join("workspaces")
            .join(WorkspaceId::from_u64(1).to_hex())
            .join("journal.sqlite"),
    )?;
    assert_eq!(
        db.execute_changed("UPDATE ws_state SET fence = fence + 1 WHERE id = 1", ())?,
        1
    );
    assert_eq!(
        adapter.info().unwrap_err().raw_os_error(),
        Some(libc::ESTALE)
    );
    assert_eq!(
        wire_snapshot(&engine, fence).unwrap_err().raw_os_error(),
        Some(libc::ESTALE)
    );
    Ok(())
}

#[test]
#[ignore = "child process for the SIGKILL test"]
fn writer_child() -> Result {
    let Some(dir) = env::var_os("CASFS_RECOVERY_TEST_DIR") else {
        return Ok(());
    };
    let dir = Path::new(&dir);
    let (_store, backend) = fresh(&dir.join("state"))?;
    let backend = Arc::new(backend);
    let file = backend.create(ROOT, b"before", Kind::File(false), None, Some(true))?;
    backend.write(file.ino, 0, b"inside cut")?;
    backend.close(file.ino);
    backend.forget(file.ino, 1);
    let reply = wire(&backend)?;
    let after = backend.create(ROOT, b"tmp", Kind::File(true), None, Some(true))?;
    backend.write(after.ino, 0, b"outside cut")?;
    backend.fsync(after.ino, false)?;
    backend.rename(ROOT, b"tmp", ROOT, b"after", false)?;
    backend.fsync(ROOT, true)?;
    fs::write(dir.join("fence"), backend.fence().to_le_bytes())?;
    fs::write(dir.join("frame.tmp"), reply)?;
    fs::rename(dir.join("frame.tmp"), dir.join("frame"))?;
    loop {
        thread::park();
    }
}

#[test]
fn process_kill_replays_identical_frame_and_preserves_post_cut_sync() -> Result {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    let mut child = Command::new(env::current_exe()?)
        .args(["--ignored", "--exact", "writer_child", "--nocapture"])
        .env("CASFS_RECOVERY_TEST_DIR", dir)
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(30);
    while !dir.join("frame").is_file() {
        if let Some(status) = child.try_wait()? {
            return Err(format!("writer exited before cut + parent fsync: {status}").into());
        }
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            return Err("writer timeout".into());
        }
        thread::sleep(Duration::from_millis(10));
    }
    child.kill()?;
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(child.wait()?.signal(), Some(libc::SIGKILL));

    let store = Store::open(dir.join("state"), None)?;
    let backend = Arc::new(Adapter::bind(
        store.open_workspace(WorkspaceId::from_u64(1))?,
    )?);
    let fence = u64::from_le_bytes(fs::read(dir.join("fence"))?.try_into().unwrap());
    assert!(backend.fence() > fence);
    assert_eq!(&wire(&backend)?[..], fs::read(dir.join("frame"))?);
    let Outcome::Sealed(first) = backend.snapshot(snapshot(1))? else {
        panic!("unexpected pending local cut")
    };
    let at_cut = Tree::open(store.cas().clone(), Profile::CANDIDATE, first.tree.cast()?);
    assert!(
        at_cut
            .lookup(&covalence_cas_vfs::Path::parse("after")?)?
            .is_none()
    );
    assert_eq!(
        at_cut
            .read(&covalence_cas_vfs::Path::parse("before")?)?
            .as_ref(),
        b"inside cut"
    );
    let after = backend.lookup(ROOT, b"after")?;
    assert_eq!(backend.read(after.ino, 0, 32)?, b"outside cut");
    assert_eq!(
        backend.lookup(ROOT, b"tmp").unwrap_err().raw_os_error(),
        Some(libc::ENOENT)
    );
    backend.unlink(ROOT, b"before", false)?;
    backend.unlink(ROOT, b"after", false)?;
    let Outcome::Sealed(second) = backend.snapshot(snapshot(2))? else {
        panic!("unexpected pending local cut")
    };
    assert_eq!(second.tree, backend.info()?.origin);
    assert_eq!(second.previous.unwrap().basis, first.tree);
    assert_eq!(second.previous_version, first.version);
    assert_eq!(&wire(&backend)?[..], fs::read(dir.join("frame"))?);
    Ok(())
}

#[test]
fn unsupported_durability_and_edits_do_not_capture_or_advance() -> Result {
    let temp = tempfile::tempdir()?;
    let (_store, backend) = fresh(temp.path())?;
    for durability in [Durability::Hosted, Durability::Synthetic] {
        assert!(matches!(
            backend.snapshot(Snapshot {
                durability,
                ..snapshot(1)
            }),
            Err(ControlError::Unsupported)
        ));
    }
    let request = Apply {
        request_id: [5; 16],
        expected_revision: 0,
        edits: &[Edit::Mkdir(b"new"), Edit::Put(b"unsupported", b"bytes")],
    };
    assert!(matches!(
        backend.apply(request),
        Err(ControlError::Unsupported)
    ));
    assert_eq!(backend.info()?.revision, 0);
    assert_eq!(
        backend.lookup(ROOT, b"new").unwrap_err().raw_os_error(),
        Some(libc::ENOENT)
    );
    let request = Apply {
        request_id: [6; 16],
        expected_revision: 0,
        edits: &[Edit::Mkdir(b"\xff")],
    };
    assert_eq!(backend.apply(request)?, 1);
    assert_eq!(backend.apply(request)?, 1);
    assert!(matches!(
        backend.apply(Apply {
            edits: &[Edit::Mkdir(b"other")],
            ..request
        }),
        Err(ControlError::RequestMismatch)
    ));
    let Outcome::Sealed(receipt) = backend.snapshot(snapshot(1))? else {
        panic!("unexpected local ticket")
    };
    assert_eq!(receipt.version, 1);
    assert_eq!(receipt.cut, 1);
    Ok(())
}

#[test]
fn cut_keeps_unlinked_references_and_forwards_the_journals_actual_receipt() -> Result {
    use covalence_cas_mount::backend::{Retention, SOURCE_PROFILE};
    use covalence_cas_vfs::Delta;
    let temp = tempfile::tempdir()?;
    let store = Store::open(temp.path(), None)?;
    let origin = Tree::empty(store.cas().clone(), Profile::CANDIDATE)?;
    let workspace = store.create(
        WorkspaceId::from_u64(2),
        Profile::CANDIDATE,
        origin.root(),
        true,
    )?;
    let adapter = Adapter::bind(workspace.clone())?;
    for (id, hold_open) in [(3, true), (4, false)] {
        let old = adapter.create(ROOT, b"\xff", Kind::File(false), None, Some(true))?;
        adapter.write(old.ino, 0, b"detached data")?;
        assert_eq!(adapter.lookup(ROOT, b"\xff")?.ino, old.ino);
        adapter.unlink(ROOT, b"\xff", false)?;
        if hold_open {
            adapter.forget(old.ino, 2);
        } else {
            adapter.close(old.ino);
        }
        let new = adapter.create(ROOT, b"\xff", Kind::File(true), None, None)?;
        assert_ne!(old.ino, new.ino);
        adapter.write(new.ino, 0, &[id])?;
        let request = snapshot(id);
        let Outcome::Sealed(receipt) = adapter.snapshot(request)? else {
            panic!("unexpected pending local cut")
        };
        assert_eq!(adapter.read(old.ino, 0, 32)?, b"detached data");
        if hold_open {
            adapter.close(old.ino);
        } else {
            adapter.forget(old.ino, 2);
        }
        let raw = workspace
            .cut(&request.request_id)?
            .unwrap()
            .receipt
            .unwrap();
        assert_eq!(receipt.profile, raw.profile.to_string());
        assert_eq!(receipt.profile, SOURCE_PROFILE);
        assert_eq!(receipt.request_id, raw.request_id);
        assert_eq!(receipt.retention, Retention::Pin(raw.request_id));
        assert_eq!(receipt.tree, raw.tree.into());
        assert_eq!(
            (receipt.cut, receipt.version, receipt.previous_version),
            (raw.cut, raw.version, raw.previous_version)
        );
        for (overlay, recorded) in [
            (receipt.origin.unwrap(), raw.origin.unwrap()),
            (receipt.previous.unwrap(), raw.previous.unwrap()),
        ] {
            assert_eq!(overlay.basis, recorded.basis.into());
            assert_eq!(overlay.delta, recorded.delta.into());
            let basis = Tree::open(
                store.cas().clone(),
                Profile::CANDIDATE,
                overlay.basis.cast()?,
            );
            let delta = Delta::load(store.cas().as_ref(), overlay.delta.cast()?)?;
            let result = basis.apply(&delta)?;
            assert_eq!(result.root(), raw.tree);
            assert_eq!(
                result
                    .read(&covalence_cas_vfs::Path::parse(b"\xff")?)?
                    .as_ref(),
                [id]
            );
        }
        adapter.forget(new.ino, 1);
        adapter.unlink(ROOT, b"\xff", false)?;
    }
    Ok(())
}
