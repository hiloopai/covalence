//! Demonstrate two local snapshots, a daemon crash and
//! restart, then two independent restores of each snapshot.
//!
//! ```sh
//! cargo run --release -p covalence-cas-workspace --example two_restores -- [DIR]
//! ```
//!
//! Each phase runs in its own process:
//!
//! 1. `edit`: build the workspace fixture origin, drive the edits of snapshot 1
//!    through file operations and an attach by existing CID, take a local
//!    `Both` snapshot, revert everything, take snapshot 2, then abort
//!    without a clean shutdown.
//! 2. `restart`: reopen the store and workspace (recovery), and retry both
//!    snapshot requests, which must replay the identical receipts.
//! 3. `restore`: from `blocks.sqlite` alone, restore each snapshot onto an
//!    empty store twice: from its full tree, and from each overlay replayed
//!    on its declared basis.

#[path = "../tests/common/mod.rs"]
mod common;

use std::{
    path::{Path as FsPath, PathBuf},
    process::Command,
    sync::Arc,
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_sqlite::SqliteCas;
use covalence_cas_trait::Cas;
use covalence_cas_vfs::{Delta, Tree, apply, closure, fixture::Scenario};
use covalence_cas_workspace::{Overlay, Receipt, Store, WorkspaceId, receipt};

use common::{apply_step, snapshot_both};

const ID: WorkspaceId = WorkspaceId([0x07; 16]);

fn main() {
    let mut args = std::env::args().skip(1);
    let first = args.next();
    match first.as_deref() {
        Some("--phase") => {
            let phase = args.next().expect("a phase");
            let dir = PathBuf::from(args.next().expect("a directory"));
            match phase.as_str() {
                "edit" => edit(&dir),
                "restart" => restart(&dir),
                "restore" => restore(&dir),
                other => panic!("unknown phase {other}"),
            }
        }
        dir => {
            let dir = match dir {
                Some(dir) => PathBuf::from(dir),
                None => std::env::temp_dir()
                    .join(format!("workspace-two-restores-{}", std::process::id())),
            };
            if dir.exists() {
                std::fs::remove_dir_all(&dir).unwrap();
            }
            std::fs::create_dir_all(&dir).unwrap();
            println!(
                "# Local workspace restore demonstration\n\nstate directory: {}\n",
                dir.display()
            );
            let exe = std::env::current_exe().unwrap();
            for phase in ["edit", "restart", "restore"] {
                let status = Command::new(&exe)
                    .args(["--phase", phase])
                    .arg(&dir)
                    .status()
                    .unwrap();
                let expected_abort = phase == "edit";
                if expected_abort {
                    assert!(!status.success(), "the edit phase must end in a crash");
                    println!("\n(edit process aborted: {status})\n");
                } else {
                    assert!(status.success(), "phase {phase} failed: {status}");
                }
            }
            println!("\nall restores match");
        }
    }
}

fn print_receipt(label: &str, receipt: &Receipt) {
    println!("{label}: request {}", hex(&receipt.request_id));
    println!("  tree      {}", receipt.tree);
    println!(
        "  cut       revision {}, cursor version {} -> {}, {:?}, pin {}",
        receipt.cut, receipt.previous_version, receipt.version, receipt.durability, receipt.pin
    );
    let show = |name: &str, overlay: Option<Overlay>| {
        if let Some(Overlay { basis, delta }) = overlay {
            println!("  {name:<9} basis {basis}\n            overlay {delta}");
        }
    };
    show("origin", receipt.origin);
    show("previous", receipt.previous);
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn save(dir: &FsPath, name: &str, receipt: &Receipt) {
    std::fs::write(dir.join(name), receipt::encode(receipt).unwrap()).unwrap();
}

fn load(dir: &FsPath, name: &str) -> Receipt {
    receipt::decode(&std::fs::read(dir.join(name)).unwrap()).unwrap()
}

/// Phase 1: edit, snapshot, revert, snapshot, crash.
fn edit(dir: &FsPath) {
    let store = Store::open(dir, None).unwrap();
    let scenario = Scenario::acceptance();
    let json = scenario.json().clone();
    let built = scenario.build(store.cas().clone()).unwrap();
    let origin = built.tree("origin").root();
    println!(
        "## edit (process {})\n\norigin    {origin}",
        std::process::id()
    );
    let workspace = store.create(ID, built.profile, origin, true).unwrap();
    let mut request = 100;
    apply_step(&workspace, &built, &json, "edit", &mut request);
    apply_step(&workspace, &built, &json, "restructure", &mut request);
    let first = snapshot_both(&workspace, 1);
    print_receipt("snapshot 1", &first);
    apply_step(&workspace, &built, &json, "revert", &mut request);
    let second = snapshot_both(&workspace, 2);
    print_receipt("snapshot 2", &second);
    save(dir, "receipt-1.drisl", &first);
    save(dir, "receipt-2.drisl", &second);
    // The filesystem golden results for the same scenario.
    assert_eq!(first.tree, built.tree("snapshot1").root());
    assert_eq!(
        first.origin.unwrap().delta,
        built.delta("origin_to_snapshot1").0
    );
    assert_eq!(second.tree, origin);
    assert_eq!(
        second.origin.unwrap().delta,
        built.delta("origin_to_snapshot2").0
    );
    assert_eq!(
        second.previous.unwrap().delta,
        built.delta("previous_to_snapshot2").0
    );
    println!("matches the directly built trees and deltas for the scenario");
    // A daemon crash: no clean shutdown.
    std::process::abort();
}

/// Phase 2: reopen after the crash and retry both requests.
fn restart(dir: &FsPath) {
    println!("## restart (process {})\n", std::process::id());
    let store = Store::open(dir, None).unwrap();
    let (workspace, recovery) = store.open_workspace_reporting(ID).unwrap();
    let info = workspace.info().unwrap();
    println!(
        "recovered: revision {}, cursor version {}, previous tree {}, writer fence {}, recovery {recovery:?}",
        info.revision, info.version, info.previous, info.fence
    );
    for (id, name) in [(1, "receipt-1.drisl"), (2, "receipt-2.drisl")] {
        let replayed = snapshot_both(&workspace, id);
        assert_eq!(
            replayed,
            load(dir, name),
            "request {id} replays its receipt"
        );
        println!(
            "retry of request {} replays the identical receipt",
            hex(&[id; 16])
        );
    }
    // The next snapshot after the restart compares with the committed root.
    let second = load(dir, "receipt-2.drisl");
    let third = snapshot_both(&workspace, 3);
    assert_eq!(third.previous.unwrap().basis, second.tree);
    assert_eq!((third.previous_version, third.version), (2, 3));
    print_receipt(
        "snapshot 3 (a new request after the restart, no edits)",
        &third,
    );
}

/// Phase 3: two independent restores of each snapshot, from the block
/// store alone.
fn restore(dir: &FsPath) {
    println!("## restore (process {})\n", std::process::id());
    let blocks: Arc<dyn Cas> = Arc::new(SqliteCas::open(dir.join("blocks.sqlite")).unwrap());
    for name in ["receipt-1.drisl", "receipt-2.drisl"] {
        let receipt = load(dir, name);
        print_receipt(name, &receipt);
        // Restore 1: the full tree onto an empty store.
        let fresh: Arc<dyn Cas> = MemoryCas::default().into_dyn();
        let copied = closure::copy(&*blocks, &*fresh, [receipt.tree]).unwrap();
        let tree = Tree::open(fresh.clone(), receipt.profile, receipt.tree);
        tree.verify().unwrap();
        let entries = tree.walk().unwrap().count();
        println!(
            "  restore from the full tree: {} ({entries} paths, {copied:?}), verified",
            tree.root()
        );
        // Restore 2: each overlay, replayed on its declared basis.
        for (label, overlay) in [("origin", receipt.origin), ("previous", receipt.previous)] {
            let Some(overlay) = overlay else { continue };
            let fresh: Arc<dyn Cas> = MemoryCas::default().into_dyn();
            closure::copy(&*blocks, &*fresh, [overlay.basis]).unwrap();
            let transfer = closure::delta_transfer(&*blocks, &*fresh, overlay.delta).unwrap();
            let delta = Delta::load(&*fresh, overlay.delta).unwrap();
            let edits = delta.edits(fresh.clone()).unwrap().count();
            let basis = Tree::open(fresh.clone(), receipt.profile, overlay.basis);
            let result = apply(&basis, &delta).unwrap();
            result.verify().unwrap();
            assert_eq!(result.root(), receipt.tree);
            println!(
                "  restore from the {label} overlay: {} + {} ({edits} edits, transfer {transfer:?}) -> {}, verified",
                overlay.basis,
                overlay.delta,
                result.root()
            );
        }
    }
}
