//! Crash injection: the workspace dies at every durable transition, in this
//! process and as a real process abort, and recovers to the same receipts a
//! run without faults produces.

mod common;

use std::{path::Path as FsPath, process::Command, sync::Arc};

use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::Cas;
use covalence_cas_vfs::{Delta, Path, Profile, Tree, apply, closure};
use covalence_cas_workspace::{
    ApplyEdit, ApplyRequest, Basis, Durability, Error, Kind, Outcome, ROOT, Receipt,
    SnapshotRequest, Store, Workspace, WorkspaceId,
    fault::{Action, Faults, POINTS},
};

use common::{find, parent, read_all};

const ID: WorkspaceId = WorkspaceId([0x5a; 16]);

/// Serializes the tests of this file. A child process spawned by one test
/// briefly inherits every open file description of this process, workspace
/// locks included, until it execs; another test reopening a workspace in
/// that window would see it locked.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// The origin: a few files and directories, one of them over a chunk.
fn origin(store: &Store) -> covalence_cas_vfs::Tree {
    let big: Vec<u8> = (0..(1 << 20) + 4096).map(|i| (i % 251) as u8).collect();
    Tree::empty(store.cas().clone(), Profile::CANDIDATE)
        .unwrap()
        .write(
            &Path::parse("src/main.rs").unwrap(),
            b"fn main() {}\n",
            false,
        )
        .unwrap()
        .write(
            &Path::parse("src/lib.rs").unwrap(),
            b"pub fn f() {}\n",
            false,
        )
        .unwrap()
        .write(&Path::parse("data/big.bin").unwrap(), &big, false)
        .unwrap()
        .write(&Path::parse("docs/readme.md").unwrap(), b"# docs\n", false)
        .unwrap()
        .make_directory(&Path::parse("empty").unwrap())
        .unwrap()
}

/// Open the workspace, creating it over the origin on first use.
fn open(store: &Store) -> Result<Workspace, Error> {
    match store.open_workspace(ID) {
        Ok(workspace) => Ok(workspace),
        Err(Error::NotFound) => {
            let origin = origin(store).root();
            store.create(ID, Profile::CANDIDATE, origin, true)
        }
        Err(error) => Err(error),
    }
}

/// Write `data` at `offset` of the file at `path`, creating it, unless the
/// bytes are already there: so a step repeated after a crash records
/// nothing twice.
fn put(workspace: &Workspace, path: &[u8], offset: u64, data: &[u8]) -> Result<(), Error> {
    let ino = match find(workspace, path) {
        Some(attr) => attr.ino,
        None => {
            let (dir, name) = parent(workspace, path);
            let attr =
                workspace.create(dir, &name, Kind::File { executable: false }, None, None)?;
            attr.ino
        }
    };
    let have = workspace.read(ino, offset, data.len() as u32)?;
    if have != data {
        workspace.write(ino, offset, data)?;
    }
    Ok(())
}

fn snapshot(workspace: &Workspace, id: u8) -> Result<Receipt, Error> {
    match workspace.snapshot(SnapshotRequest {
        request_id: [id; 16],
        basis: Basis::Both,
        durability: Durability::Local,
    })? {
        Outcome::Committed(receipt) => Ok(receipt),
        Outcome::Pending(cut) => panic!("pending local snapshot {cut:?}"),
    }
}

/// The scripted session: edits, a snapshot, more edits including a rename
/// and a removal, a second snapshot, then edits after it. Every step can be
/// repeated after a crash.
fn script(workspace: &Workspace) -> Result<(Receipt, Receipt), Error> {
    put(workspace, b"src/main.rs", 0, b"fn main() { run() }\n")?;
    put(workspace, b"data/big.bin", 10, b"EDIT-NEAR-START")?;
    put(
        workspace,
        b"data/big.bin",
        (1 << 20) + 4000,
        b"EDIT-NEAR-END",
    )?;
    if find(workspace, b"new").is_none() {
        workspace.create(ROOT, b"new", Kind::Directory, None, None)?;
    }
    put(
        workspace,
        b"new/notes.txt",
        0,
        b"created in the workspace\n",
    )?;
    if find(workspace, b"attached").is_none() {
        // Attach the origin's large file by its content link: no bytes copied.
        let origin = workspace.info()?.origin;
        let link = Tree::open(workspace.cas().clone(), workspace.profile(), origin)
            .content(&Path::parse("data/big.bin").unwrap())?
            .link
            .cid();
        workspace.apply(ApplyRequest {
            request_id: [9; 16],
            expected_revision: workspace.info()?.revision,
            edits: vec![ApplyEdit::Attach {
                path: Path::parse("attached/big.orig.bin").unwrap(),
                link,
                executable: true,
            }],
        })?;
    }
    let first = snapshot(workspace, 1)?;
    if find(workspace, b"docs").is_some() {
        workspace.rename(ROOT, b"docs", ROOT, b"manual", false)?;
    }
    if let Some(attr) = find(workspace, b"src/lib.rs") {
        let lib = attr.ino;
        let src = find(workspace, b"src").unwrap().ino;
        workspace.unlink(src, b"lib.rs", false)?;
        workspace.forget(lib, u64::MAX);
    }
    put(workspace, b"manual/readme.md", 7, b"more\n")?;
    let second = snapshot(workspace, 2)?;
    put(
        workspace,
        b"after.txt",
        0,
        b"written after the second cut\n",
    )?;
    Ok((first, second))
}

/// Run the script to the end, reopening after each injected failure, as a
/// restarted daemon would.
fn run_to_end(dir: &FsPath, faults: Faults) -> (Receipt, Receipt) {
    for _ in 0..8 {
        let store = Store::open_with(dir, None, faults.clone()).unwrap();
        let workspace = match open(&store) {
            Ok(workspace) => workspace,
            Err(Error::Injected { .. }) => continue,
            Err(error) => panic!("open failed: {error}"),
        };
        match script(&workspace) {
            Ok(receipts) => return receipts,
            Err(Error::Injected { .. }) => continue,
            Err(error) => panic!("script failed: {error}"),
        }
    }
    panic!("the script did not finish");
}

/// What the receipts and live state must be.
fn check(dir: &FsPath, reference: &(Receipt, Receipt), got: &(Receipt, Receipt)) {
    assert_eq!(got, reference, "receipts differ from the fault-free run");
    let store = Store::open_with(dir, None, Faults::new()).unwrap();
    let workspace = open(&store).unwrap();
    // A retry of either request replays its receipt.
    assert_eq!(snapshot(&workspace, 1).unwrap(), reference.0);
    assert_eq!(snapshot(&workspace, 2).unwrap(), reference.1);
    // The edit after the second cut survived, outside both snapshots.
    let after = find(&workspace, b"after.txt").expect("post-cut edit survives");
    assert_eq!(
        read_all(&workspace, after.ino),
        b"written after the second cut\n"
    );
    let second = Tree::open(store.cas().clone(), Profile::CANDIDATE, reference.1.tree);
    assert_eq!(
        second.lookup(&Path::parse("after.txt").unwrap()).unwrap(),
        None
    );
    assert_eq!(
        second.lookup(&Path::parse("src/lib.rs").unwrap()).unwrap(),
        None
    );
    assert_eq!(
        second
            .read(&Path::parse("manual/readme.md").unwrap())
            .unwrap(),
        "# docs\nmore\n"
    );
    // Both overlays of both snapshots replay on their bases.
    restore_independently(store.cas(), &reference.0);
    restore_independently(store.cas(), &reference.1);
}

/// Restore `receipt` on a store that starts empty: copy the full tree, and
/// separately each basis plus its overlay's transfer, then replay.
fn restore_independently(cas: &Arc<dyn Cas>, receipt: &Receipt) {
    let fresh: Arc<dyn Cas> = MemoryCas::default().into_dyn();
    closure::copy(&**cas, &*fresh, [receipt.tree]).unwrap();
    Tree::open(fresh, receipt.profile, receipt.tree)
        .verify()
        .unwrap();
    for overlay in [receipt.origin, receipt.previous].into_iter().flatten() {
        let fresh: Arc<dyn Cas> = MemoryCas::default().into_dyn();
        closure::copy(&**cas, &*fresh, [overlay.basis]).unwrap();
        closure::delta_transfer(&**cas, &*fresh, overlay.delta).unwrap();
        let delta = Delta::load(&*fresh, overlay.delta).unwrap();
        let basis = Tree::open(fresh.clone(), receipt.profile, overlay.basis);
        assert_eq!(apply(&basis, &delta).unwrap().root(), receipt.tree);
    }
}

fn reference() -> (Receipt, Receipt) {
    let dir = tempfile::tempdir().unwrap();
    run_to_end(dir.path(), Faults::new())
}

#[test]
fn reference_run_is_deterministic() {
    let _serial = serial();
    let a = reference();
    let b = reference();
    assert_eq!(a, b);
    // The first previous basis is the origin.
    assert_eq!(a.0.origin, a.0.previous);
    assert_eq!(a.1.previous.unwrap().basis, a.0.tree);
    assert_eq!((a.1.previous_version, a.1.version), (1, 2));
}

/// Every fault point, as a failure in this process followed by a restart.
#[test]
fn every_boundary_fails_and_recovers_in_process() {
    let _serial = serial();
    let reference = reference();
    // The terminal writer cutoff has its own crash/reopen trace.
    for point in POINTS
        .into_iter()
        .filter(|p| !p.starts_with("writer_cutoff."))
    {
        let dir = tempfile::tempdir().unwrap();
        let faults = Faults::new();
        faults.set(point, Action::Fail);
        let got = run_to_end(dir.path(), faults.clone());
        assert!(!faults.armed(point), "{point} never fired");
        check(dir.path(), &reference, &got);
    }
}

/// The child side of `every_boundary_aborts_the_process`: run the script
/// with the fault from the environment, which aborts the process.
#[test]
fn crash_child() {
    let Ok(dir) = std::env::var("WORKSPACE_CRASH_DIR") else {
        return;
    };
    let store = Store::open(&dir, None).unwrap();
    let workspace = open(&store).unwrap();
    script(&workspace).unwrap();
    // The armed point was not reached: report it.
    std::process::exit(3);
}

/// Every fault point, as a real abort of a child process, then a restart in
/// this one.
#[test]
fn every_boundary_aborts_the_process() {
    let _serial = serial();
    let reference = reference();
    let exe = std::env::current_exe().unwrap();
    for point in POINTS
        .into_iter()
        .filter(|p| !p.starts_with("writer_cutoff."))
    {
        let dir = tempfile::tempdir().unwrap();
        let status = Command::new(&exe)
            .args(["--exact", "crash_child", "--nocapture", "--test-threads=1"])
            .env("WORKSPACE_CRASH_DIR", dir.path())
            .env("COVALENCE_WORKSPACE_FAULTS", format!("{point}=abort"))
            .output()
            .unwrap();
        assert!(
            !status.status.success() && status.status.code() != Some(3),
            "{point}: the child did not abort: {:?}",
            status.status
        );
        let got = run_to_end(dir.path(), Faults::new());
        check(dir.path(), &reference, &got);
    }
}

/// A child killed with SIGKILL at arbitrary moments of the script.
#[test]
fn sigkill_at_arbitrary_moments() {
    let _serial = serial();
    let reference = reference();
    let exe = std::env::current_exe().unwrap();
    // Delays from the child's start spread over its whole run: store and
    // workspace creation, edits, both snapshots and the edit after them.
    for delay_ms in [
        0u64, 2, 5, 10, 15, 20, 30, 40, 60, 80, 110, 150, 200, 300, 400,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut child = Command::new(&exe)
            .args(["--exact", "crash_child", "--nocapture", "--test-threads=1"])
            .env("WORKSPACE_CRASH_DIR", dir.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        let _ = child.kill();
        let _ = child.wait();
        let got = run_to_end(dir.path(), Faults::new());
        check(dir.path(), &reference, &got);
    }
}
