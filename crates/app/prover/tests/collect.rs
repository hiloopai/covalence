//! Collection needs the authority's directory to itself, across processes:
//! no other handle can outlive the store swap, and every acknowledged claim
//! reopens with its blocks and receipt.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use covalence_app_prover::{Authority, Error, Receipt, closure, put_text};
use covalence_cas_trait::Get;
use covalence_lib_cid::{Bdasl, Cid};

/// The root a child retains under `claim/K`.
fn payload(k: u64) -> Vec<u8> {
    format!("claim {k}: retained by a second process\n").into_bytes()
}

/// Runs only as a child of the tests below; a line protocol on stdin/stdout.
///
/// - `open`: open the authority; answers `OPEN`.
/// - `retain K`: retain a fresh root under `claim/K`; answers `ACK K`.
/// - `clone`: drop the authority but keep a store handle; answers `CLONE`.
/// - `cycle N`: N times open, retain `claim/K` for K in 0..N, answer `ACK K`
///   and drop, sleeping 1 ms in between; then answers `DONE`.
/// - EOF: exit.
#[test]
fn holder_child() {
    let Ok(dir) = std::env::var("PROVER_HOLDER_DIR") else {
        return;
    };
    let mut authority = None;
    let mut handle = None;
    let mut out = std::io::stdout();
    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            ["open"] => {
                authority = Some(Authority::open(&dir).unwrap());
                writeln!(out, "OPEN").unwrap();
            }
            ["retain", k] => {
                let a: &Authority = authority.as_ref().unwrap();
                let k: u64 = k.parse().unwrap();
                let root = put_text(&*a.cas(), &payload(k)).unwrap();
                a.retain(&format!("claim/{k}"), root).unwrap();
                writeln!(out, "ACK {k}").unwrap();
            }
            ["clone"] => {
                handle = Some(authority.take().unwrap().cas());
                writeln!(out, "CLONE").unwrap();
            }
            ["cycle", n] => {
                for k in 0..n.parse::<u64>().unwrap() {
                    let a = Authority::open(&dir).unwrap();
                    let root = put_text(&*a.cas(), &payload(k)).unwrap();
                    a.retain(&format!("claim/{k}"), root).unwrap();
                    drop(a);
                    writeln!(out, "ACK {k}").unwrap();
                    out.flush().unwrap();
                    std::thread::sleep(Duration::from_millis(1));
                }
                writeln!(out, "DONE").unwrap();
            }
            other => panic!("unknown command {other:?}"),
        }
        out.flush().unwrap();
    }
    drop(handle);
}

/// A child process running `holder_child`, read line by line on a thread.
struct Holder {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
}

impl Holder {
    fn spawn(dir: &Path) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "holder_child", "--nocapture", "--test-threads=1"])
            .env("PROVER_HOLDER_DIR", dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout: ChildStdout = child.stdout.take().unwrap();
        let (send, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        let stdin = child.stdin.take();
        Self {
            child,
            stdin,
            lines,
        }
    }

    fn send(&mut self, command: &str) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{command}").unwrap();
        stdin.flush().unwrap();
    }

    /// The next protocol reply, skipping the test harness's own output, which
    /// can share a line with the first reply.
    fn next(&self, timeout: Duration) -> Option<String> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.checked_duration_since(Instant::now())?;
            let line = self.lines.recv_timeout(left).ok()?;
            let words: Vec<&str> = line.split_whitespace().collect();
            if let Some(at) = words
                .iter()
                .position(|w| ["OPEN", "ACK", "CLONE", "DONE"].contains(w))
            {
                return Some(words[at..].join(" "));
            }
        }
    }

    fn expect(&self, want: &str) {
        let got = self.next(Duration::from_secs(60));
        assert_eq!(got.as_deref(), Some(want));
    }

    fn exit(mut self) {
        drop(self.stdin.take());
        assert!(self.child.wait().unwrap().success());
    }
}

/// Every acknowledged claim reopens with its root's blocks and its receipt.
fn assert_claims(dir: &Path, claims: impl IntoIterator<Item = u64>) {
    let authority = Authority::open(dir).unwrap();
    let cas = authority.cas();
    for k in claims {
        let name = format!("claim/{k}");
        let claim = authority.claim(&name).unwrap().expect("claimed");
        let expected = Cid::<Bdasl>::of(
            covalence_lib_cid::Codec::Raw,
            covalence_lib_cid::HashFn::Blake3,
            &payload(k),
        );
        assert_eq!(claim.root, expected, "{name}");
        assert_eq!(
            &cas.get(&claim.root.into()).unwrap().unwrap()[..],
            payload(k)
        );
        let receipt = Receipt::load(&*cas, claim.receipt).unwrap();
        assert_eq!((receipt.root, receipt.claim.as_str()), (claim.root, &*name));
        assert_eq!(
            closure(&*cas, claim.receipt).unwrap().0,
            2,
            "{name}: receipt and root"
        );
    }
}

#[test]
fn collection_refuses_while_another_process_holds_a_handle() {
    let dir = tempfile::tempdir().unwrap();
    let mut authority = Authority::open(dir.path()).unwrap();
    let garbage = put_text(&*authority.cas(), b"unreachable").unwrap();
    let mut holder = Holder::spawn(dir.path());
    holder.send("open");
    holder.expect("OPEN");
    holder.send("retain 1");
    holder.expect("ACK 1");

    // The other process's authority refuses collection; nothing changes.
    assert!(matches!(authority.collect(), Err(Error::Busy)));
    assert!(!dir.path().join("blocks.next.sqlite").exists());
    assert!(authority.cas().get(&garbage.into()).unwrap().is_some());
    // So does a bare store handle it keeps after dropping the authority.
    holder.send("clone");
    holder.expect("CLONE");
    assert!(matches!(authority.collect(), Err(Error::Busy)));
    assert!(authority.cas().get(&garbage.into()).unwrap().is_some());

    // A second handle in this process blocks collection too.
    let second = Authority::open(dir.path()).unwrap();
    holder.exit();
    assert!(matches!(authority.collect(), Err(Error::Busy)));
    drop(second);

    let collected = authority.collect().unwrap();
    assert!(collected.after.0 < collected.before.0);
    assert!(authority.cas().get(&garbage.into()).unwrap().is_none());
    drop(authority);
    assert_claims(dir.path(), [1]);
}

#[test]
fn open_waits_while_a_collection_holds_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    drop(Authority::open(dir.path()).unwrap());
    // Hold the lock as a collection does, then start another process.
    let lock = std::fs::File::options()
        .read(true)
        .write(true)
        .open(dir.path().join("authority.lock"))
        .unwrap();
    lock.lock().unwrap();
    let mut holder = Holder::spawn(dir.path());
    holder.send("open");
    assert_eq!(
        holder.next(Duration::from_millis(500)),
        None,
        "open must wait for the exclusive holder"
    );
    lock.unlock().unwrap();
    holder.expect("OPEN");
    holder.send("retain 7");
    holder.expect("ACK 7");
    holder.exit();
    assert_claims(dir.path(), [7]);
}

#[test]
fn acknowledged_claims_survive_collections_in_another_process() {
    let dir = tempfile::tempdir().unwrap();
    let mut authority = Authority::open(dir.path()).unwrap();
    let n = 40;
    let mut holder = Holder::spawn(dir.path());
    holder.send(&format!("cycle {n}"));
    let (mut acked, mut collected, mut busy) = (Vec::new(), 0, 0);
    loop {
        put_text(
            &*authority.cas(),
            format!("garbage {collected} {busy}").as_bytes(),
        )
        .unwrap();
        match authority.collect() {
            Ok(_) => collected += 1,
            Err(Error::Busy) => busy += 1,
            Err(e) => panic!("{e}"),
        }
        match holder.next(Duration::from_millis(1)).as_deref() {
            Some("DONE") => break,
            Some(line) => acked.push(line.strip_prefix("ACK ").unwrap().parse::<u64>().unwrap()),
            None => {}
        }
    }
    while let Some(line) = holder.next(Duration::from_millis(1)) {
        acked.push(line.strip_prefix("ACK ").unwrap().parse().unwrap());
    }
    holder.exit();
    authority.collect().unwrap();
    drop(authority);
    assert_eq!(acked, (0..n).collect::<Vec<_>>());
    assert!(collected + busy > 0);
    assert_claims(dir.path(), 0..n);
}
