//! Process exit before every durable step of create, open, page listing,
//! lookup, fsync, snapshot and clean close.
//!
//! A child runs a fixed script of two workspace sessions and prints an
//! acknowledgement after each call returns. Under `strace`, the parent kills
//! it with SIGKILL on entry to the Nth call of each traced syscall, for every
//! N the uninterrupted script makes. After each kill it checks the journal
//! as the child left it, reopens the workspace, and checks that:
//!
//! - every acknowledged fsync and snapshot survived;
//! - the persisted fence never moved back, and the reopen advanced it past
//!   every fence a dead session held;
//! - a session acknowledged as open is marked dirty, and a clean mark comes
//!   with every revision synced;
//! - every acknowledged inode binding kept its number.
//!
//! This covers process exit, not power loss: the page cache survives.

#![cfg(target_os = "linux")]

use std::{
    collections::BTreeMap,
    fs,
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::Command,
    sync::Mutex,
};

use covalence_cas_vfs::{Path as TreePath, Profile, Tree};
use covalence_cas_workspace::{
    Basis, Durability, Error, Kind, Outcome, ROOT, Receipt, SnapshotRequest, Store, Workspace,
    WorkspaceId, fault::Faults,
};
use covalence_lib_sqlite::Connection;

const ID: WorkspaceId = WorkspaceId([0x6b; 16]);
const PROFILE: Profile = Profile::CANDIDATE;
const SIGKILL: i32 = 9;
/// Syscalls a kill is injected before, one class at a time.
const SYSCALLS: [&str; 8] = [
    "fdatasync",
    "fsync",
    "pwrite64",
    "write",
    "ftruncate",
    "rename",
    "unlink",
    "unlinkat",
];
static SERIAL: Mutex<()> = Mutex::new(());

fn origin(store: &Store) -> Tree {
    Tree::empty(store.cas().clone(), PROFILE)
        .unwrap()
        .write(
            &TreePath::parse("src/main.rs").unwrap(),
            b"fn main() {}\n",
            false,
        )
        .unwrap()
        .write(
            &TreePath::parse("src/lib.rs").unwrap(),
            b"pub fn f() {}\n",
            false,
        )
        .unwrap()
        .write(
            &TreePath::parse("docs/readme.md").unwrap(),
            b"# docs\n",
            false,
        )
        .unwrap()
}

fn snapshot(workspace: &Workspace, id: u8) -> Receipt {
    let request = SnapshotRequest {
        request_id: [id; 16],
        basis: Basis::Both,
        durability: Durability::Local,
    };
    match workspace.snapshot(request).unwrap() {
        Outcome::Committed(receipt) => receipt,
        outcome => panic!("expected a local receipt, got {outcome:?}"),
    }
}

/// The inode at `path`, by lookups from the root.
fn walk(workspace: &Workspace, path: &str) -> u64 {
    path.split('/').fold(ROOT, |dir, name| {
        workspace.lookup(dir, name.as_bytes()).unwrap().ino
    })
}

fn read(workspace: &Workspace, path: &str) -> Vec<u8> {
    workspace
        .read(walk(workspace, path), 0, 1 << 16)
        .unwrap()
        .to_vec()
}

/// Print one acknowledgement line; it reaches the parent's pipe before the
/// next step starts.
fn ack(line: String) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    writeln!(out, "ACK {line}").unwrap();
    out.flush().unwrap();
}

/// The child: two sessions, each opening, listing, binding, writing,
/// syncing, snapshotting and closing cleanly.
#[test]
fn exit_steps_child() {
    let Some(dir) = std::env::var_os("REVIEW_EXIT_STEPS_DIR") else {
        return;
    };
    let store = Store::open_with(Path::new(&dir), None, Faults::new()).unwrap();
    let root = origin(&store).root();
    let edits = [
        ("src/main.rs", "fn main() { one() }\n"),
        ("docs/readme.md", "# two\n"),
    ];
    for round in 1..=2u8 {
        let workspace = if round == 1 {
            store.create(ID, PROFILE, root, true).unwrap()
        } else {
            store.open_workspace(ID).unwrap()
        };
        ack(format!("open {}", workspace.check_fence().unwrap()));
        // One page binds every base entry of the root in one transaction.
        for (name, attr) in workspace.readdir(ROOT, None, 64).unwrap() {
            ack(format!(
                "bind {} {}",
                String::from_utf8(name.to_vec()).unwrap(),
                attr.ino
            ));
        }
        // A first lookup binds a base entry.
        let src = walk(&workspace, "src");
        let lib = workspace.lookup(src, b"lib.rs").unwrap();
        ack(format!("bind src/lib.rs {}", lib.ino));
        // An acknowledged edit of a base file and a new file.
        let (path, text) = edits[usize::from(round) - 1];
        let ino = walk(&workspace, path);
        workspace.setattr(ino, Some(0), None).unwrap();
        workspace.write(ino, 0, text.as_bytes()).unwrap();
        workspace.fsync(ino).unwrap();
        ack(format!("data {path} {text:?}"));
        let name = format!("new{round}.txt");
        let file = workspace
            .create(
                ROOT,
                name.as_bytes(),
                Kind::File { executable: false },
                None,
                Some(true),
            )
            .unwrap();
        let text = format!("round {round}\n");
        workspace.write(file.ino, 0, text.as_bytes()).unwrap();
        workspace.fsync(file.ino).unwrap();
        workspace.close(file.ino);
        ack(format!("data {name} {text:?}"));
        // An unacknowledged write, then a local snapshot.
        workspace
            .write(file.ino, text.len() as u64, b"tail\n")
            .unwrap();
        let receipt = snapshot(&workspace, round);
        ack(format!("snap {} {}", receipt.version, receipt.tree));
        // From here a clean mark may land before the acknowledgement.
        ack("closing".into());
        workspace.close_clean().unwrap();
        ack("closed".into());
    }
    ack("done".into());
}

/// What the child acknowledged, in order.
#[derive(Default, Debug)]
struct Acks {
    fences: Vec<u64>,
    binds: BTreeMap<String, u64>,
    data: BTreeMap<String, String>,
    snaps: Vec<(u64, String)>,
    /// Whether the last session event was an open (true), a finished clean
    /// close (false), or a close in progress (none).
    open: Option<bool>,
    done: bool,
}

fn parse(stdout: &str) -> Acks {
    let mut acks = Acks::default();
    for line in stdout.lines().filter_map(|line| line.strip_prefix("ACK ")) {
        let (kind, rest) = line.split_once(' ').unwrap_or((line, ""));
        match kind {
            "open" => {
                acks.fences.push(rest.parse().unwrap());
                acks.open = Some(true);
            }
            "bind" => {
                let (name, ino) = rest.rsplit_once(' ').unwrap();
                // A rebinding in a later session must keep the number.
                let ino: u64 = ino.parse().unwrap();
                if let Some(old) = acks.binds.insert(name.into(), ino) {
                    assert_eq!(old, ino, "{name} was renumbered between sessions");
                }
            }
            "data" => {
                let (path, text) = rest.split_once(' ').unwrap();
                let text: String = serde_json::from_str(text).unwrap();
                acks.data.insert(path.into(), text);
            }
            "snap" => {
                let (version, tree) = rest.split_once(' ').unwrap();
                acks.snaps.push((version.parse().unwrap(), tree.into()));
            }
            "closing" => acks.open = None,
            "closed" => acks.open = Some(false),
            "done" => acks.done = true,
            _ => panic!("unexpected acknowledgement {line}"),
        }
    }
    acks
}

/// Run the child under strace, killing it on entry to the `kill_at`th call
/// of `syscall` by any of its threads. Returns whether it was killed, its
/// output and the trace.
fn traced(dir: &Path, syscall: &str, kill_at: Option<usize>) -> (bool, String, String) {
    let log = dir.join("trace");
    let mut trace = Command::new("strace");
    trace.args(["-f", "-qq", "-e", &format!("trace={syscall}")]);
    if let Some(ordinal) = kill_at {
        trace.args([
            "-e",
            &format!("inject={syscall}:signal=SIGKILL:when={ordinal}"),
        ]);
    }
    let output = trace
        .arg("-o")
        .arg(&log)
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "exit_steps_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("REVIEW_EXIT_STEPS_DIR", dir.join("store"))
        .env_remove("COVALENCE_WORKSPACE_FAULTS")
        .current_dir(dir)
        .output()
        .expect("strace with syscall injection support");
    let killed = output.status.signal() == Some(SIGKILL) || output.status.code() == Some(137);
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        killed || output.status.success(),
        "child failed at {syscall}#{kill_at:?}: {}\n{stdout}\n{stderr}",
        output.status
    );
    let log = fs::read_to_string(log).unwrap_or_default();
    (killed, stdout, log)
}

/// The most calls of `syscall` any one thread made in `log`.
fn calls(log: &str, syscall: &str) -> usize {
    let mut per_thread: BTreeMap<&str, usize> = BTreeMap::new();
    for line in log.lines() {
        let Some((pid, call)) = line.split_once(' ') else {
            continue;
        };
        let call = call.trim_start();
        if call.starts_with(&format!("{syscall}(")) {
            *per_thread.entry(pid).or_default() += 1;
        }
    }
    per_thread.into_values().max().unwrap_or(0)
}

fn journal(store: &Path) -> PathBuf {
    store
        .join("workspaces")
        .join(ID.to_hex())
        .join("journal.sqlite")
}

/// Check the state a killed child left against what it acknowledged.
fn check(dir: &Path, step: &str, acks: &Acks) {
    let store_dir = dir.join("store");
    let journal = journal(&store_dir);
    let raw = if journal.exists() {
        let db = Connection::open(&journal).unwrap();
        db.query_one_with(
            "SELECT fence, clean, synced, revision FROM ws_state WHERE id = 1",
            (),
            |row| {
                Ok((
                    row.column::<i64>(0)? as u64,
                    row.column::<i64>(1)? != 0,
                    row.column::<i64>(2)? as u64,
                    row.column::<i64>(3)? as u64,
                ))
            },
        )
        .ok()
    } else {
        None
    };
    let store = Store::open_with(&store_dir, None, Faults::new()).unwrap();
    let (workspace, recovery) = match store.open_workspace_reporting(ID) {
        Ok(opened) => opened,
        Err(Error::NotFound) => {
            assert!(
                acks.fences.is_empty(),
                "{step}: an opened workspace vanished"
            );
            return;
        }
        Err(error) => panic!("{step}: reopen failed: {error}"),
    };
    let (fence, clean, synced, revision) =
        raw.unwrap_or_else(|| panic!("{step}: a reopenable journal had no state row"));
    let max_acked = acks.fences.iter().copied().max().unwrap_or(0);
    assert!(
        fence >= max_acked,
        "{step}: fence moved back from {max_acked} to {fence}"
    );
    if acks.open == Some(true) {
        assert!(
            !clean,
            "{step}: an acknowledged open session was not marked dirty"
        );
    }
    if clean {
        assert_eq!(
            synced, revision,
            "{step}: clean mark with unsynced revisions"
        );
        assert_eq!(
            recovery.dropped_writes, 0,
            "{step}: clean shutdown dropped writes"
        );
    }
    let reopened = workspace.check_fence().unwrap();
    assert!(
        reopened > fence && reopened > max_acked,
        "{step}: reopen took fence {reopened}, persisted {fence}, held {max_acked}"
    );
    for (path, text) in &acks.data {
        assert_eq!(
            String::from_utf8(read(&workspace, path))
                .unwrap()
                .get(..text.len()),
            Some(text.as_str()),
            "{step}: acknowledged data of {path} lost"
        );
    }
    for (path, ino) in &acks.binds {
        assert_eq!(
            walk(&workspace, path),
            *ino,
            "{step}: {path} was renumbered"
        );
    }
    let committed = workspace.committed_since(0).unwrap();
    for (version, tree) in &acks.snaps {
        assert!(
            committed
                .iter()
                .any(|receipt| receipt.version == *version && receipt.tree.to_string() == *tree),
            "{step}: acknowledged snapshot {version} lost: {committed:?}"
        );
    }
    // The recovered workspace still snapshots; the receipt's tree verifies.
    let receipt = snapshot(&workspace, 9);
    Tree::open(store.cas().clone(), PROFILE, receipt.tree)
        .verify()
        .unwrap();
    workspace.close_clean().unwrap();
}

/// Kill the child before every traced durable syscall in turn.
#[test]
#[ignore = "requires Linux strace syscall injection and ptrace access"]
fn exit_before_every_durable_step_recovers() {
    let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let mut kills = 0;
    for syscall in SYSCALLS {
        let control = tempfile::tempdir().unwrap();
        let (killed, stdout, log) = traced(control.path(), syscall, None);
        assert!(
            !killed && parse(&stdout).done,
            "uninterrupted run did not finish"
        );
        let total = calls(&log, syscall);
        eprintln!("{syscall}: {total} calls");
        for ordinal in 1..=total {
            let dir = tempfile::tempdir().unwrap();
            let (killed, stdout, _) = traced(dir.path(), syscall, Some(ordinal));
            let step = format!("{syscall}#{ordinal}");
            let acks = parse(&stdout);
            assert!(
                killed || acks.done,
                "{step}: child neither died nor finished"
            );
            check(dir.path(), &step, &acks);
            kills += usize::from(killed);
        }
    }
    eprintln!("{kills} kills checked");
    assert!(kills > 0);
}
