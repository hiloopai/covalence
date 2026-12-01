//! Shared-head numbering: concurrency, failure, outside publication, the
//! checked model's interleaving, and recovery after the process is killed.
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    num::NonZeroU64,
    sync::{Arc, Condvar, Mutex},
    thread,
};

#[cfg(feature = "retention")]
use std::{
    env, fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_object_index::{
    Attached, DomainId, Error, GroupStore, ObjectId, ObjectIndex, SharedHead,
};
#[cfg(feature = "retention")]
use covalence_cas_sqlite::SqliteCas;
use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Cid, O256};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use serde_json::json;

fn guid(n: u64) -> O256 {
    let mut id = [0; 32];
    id[24..].copy_from_slice(&n.to_be_bytes());
    O256::from_array(id)
}

fn object(n: u64) -> ObjectId {
    ObjectId(guid(n))
}

fn domain(n: u64) -> DomainId {
    DomainId(guid(n))
}

fn index(cas: Arc<dyn Cas>, objects: u64) -> Result<ObjectIndex, Error> {
    let mut index = ObjectIndex::empty(cas)?;
    for n in 1..=objects {
        index = index.put(object(n), &Value::Null)?;
    }
    Ok(index)
}

/// Holds each group commit until the test grants it, and records every head.
#[derive(Default)]
struct Gate {
    state: Mutex<GateState>,
    changed: Condvar,
}

#[derive(Default)]
struct GateState {
    auto: bool,
    permits: VecDeque<bool>,
    entered: usize,
    commits: Vec<(u64, Cid<Bdasl>, bool)>,
}

impl Gate {
    fn auto() -> Arc<Self> {
        let gate = Arc::new(Self::default());
        gate.state.lock().unwrap().auto = true;
        gate
    }

    fn allow(&self, ok: bool) {
        self.state.lock().unwrap().permits.push_back(ok);
        self.changed.notify_all();
    }

    fn wait_entered(&self, count: usize) {
        let mut state = self.state.lock().unwrap();
        while state.entered < count {
            state = self.changed.wait(state).unwrap();
        }
    }

    fn commits(&self) -> Vec<(u64, Cid<Bdasl>, bool)> {
        self.state.lock().unwrap().commits.clone()
    }

    /// Writes the blocks even when refusing, like a failure after a partial write.
    fn store(self: &Arc<Self>, cas: Arc<dyn Cas>) -> impl GroupStore + 'static {
        let gate = self.clone();
        move |blocks: &[Bytes], generation: u64, root: Cid<Bdasl>| -> Result<(), Error> {
            let ok = {
                let mut state = gate.state.lock().unwrap();
                state.entered += 1;
                gate.changed.notify_all();
                loop {
                    if state.auto {
                        break true;
                    }
                    if let Some(ok) = state.permits.pop_front() {
                        break ok;
                    }
                    state = gate.changed.wait(state).unwrap();
                }
            };
            for block in blocks {
                cas.put(block.clone())?;
            }
            gate.state
                .lock()
                .unwrap()
                .commits
                .push((generation, root, ok));
            if ok {
                Ok(())
            } else {
                Err(Error::MissingBlock { cid: root })
            }
        }
    }
}

fn pair(attached: &Attached) -> serde_json::Value {
    json!([attached.number.get(), attached.generation])
}

#[test]
fn hot_domain_numbers_are_dense_and_published_before_acknowledgment()
-> Result<(), Box<dyn std::error::Error>> {
    const THREADS: u64 = 16;
    const EACH: u64 = 150;
    let cas = MemoryCas::default().into_dyn();
    let gate = Gate::auto();
    let shared = SharedHead::new(
        index(cas.clone(), THREADS * EACH)?,
        0,
        gate.store(cas.clone()),
    );
    let results: Vec<(u64, Attached)> = thread::scope(|s| {
        let workers: Vec<_> = (0..THREADS)
            .map(|lane| {
                let shared = &shared;
                s.spawn(move || {
                    (0..EACH)
                        .map(|i| {
                            let n = 1 + lane + i * THREADS;
                            (n, shared.attach(domain(1), object(n)).unwrap())
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect()
    });

    let numbers: BTreeSet<u64> = results.iter().map(|(_, a)| a.number.get()).collect();
    assert_eq!(numbers, (1..=THREADS * EACH).collect());
    let (head, generation) = shared.head();
    let heads: BTreeMap<u64, Cid<Bdasl>> = gate
        .commits()
        .into_iter()
        .map(|(generation, root, ok)| {
            assert!(ok);
            (generation, root)
        })
        .collect();
    assert_eq!(heads.len() as u64, generation);
    assert_eq!(
        heads.keys().copied().collect::<Vec<_>>(),
        (1..=generation).collect::<Vec<_>>()
    );
    for (n, attached) in &results {
        // The head stored for the acknowledged generation already binds it.
        let stored = ObjectIndex::open(cas.clone(), heads[&attached.generation])?;
        assert_eq!(
            stored.identify(domain(1), attached.number)?,
            Some(object(*n))
        );
        assert_eq!(head.slot_for(domain(1), object(*n))?, Some(attached.number));
    }
    let next = NonZeroU64::new(THREADS * EACH + 1).unwrap();
    assert_eq!(head.identify(domain(1), next)?, None);
    Ok(())
}

#[test]
fn concurrent_writers_of_one_object_share_its_first_number()
-> Result<(), Box<dyn std::error::Error>> {
    let cas = MemoryCas::default().into_dyn();
    let gate = Gate::auto();
    let shared = SharedHead::new(index(cas.clone(), 2)?, 0, gate.store(cas));
    let numbers: Vec<u64> = thread::scope(|s| {
        let workers: Vec<_> = (0..16)
            .map(|_| s.spawn(|| shared.attach(domain(3), object(2)).unwrap().number.get()))
            .collect();
        workers.into_iter().map(|w| w.join().unwrap()).collect()
    });
    assert_eq!(numbers, vec![1; 16]);
    let (head, generation) = shared.head();
    assert_eq!(generation, 1);
    assert_eq!(head.slot_for(domain(3), object(1))?, None);
    assert_eq!(shared.attach(domain(3), object(1))?.number.get(), 2);
    assert!(matches!(
        shared.attach(domain(3), object(9)),
        Err(Error::UnknownObject { .. })
    ));
    Ok(())
}

#[test]
fn failed_group_fails_its_followers_and_leaves_no_gap() -> Result<(), Box<dyn std::error::Error>> {
    let cas = MemoryCas::default().into_dyn();
    let gate = Arc::new(Gate::default());
    let shared = SharedHead::new(index(cas.clone(), 3)?, 0, gate.store(cas));
    let (first, second) = thread::scope(|s| {
        let first = s.spawn(|| shared.attach(domain(5), object(1)));
        gate.wait_entered(1);
        let second = s.spawn(|| shared.attach(domain(5), object(2)));
        // Usually queued behind the failing group; either way it must not
        // see number 1 published by the failed group.
        thread::sleep(std::time::Duration::from_millis(50));
        gate.allow(false);
        let first = first.join().unwrap();
        gate.state.lock().unwrap().auto = true;
        gate.changed.notify_all();
        (first, second.join().unwrap())
    });
    assert!(matches!(first, Err(Error::MissingBlock { .. })));
    if let Err(error) = &second {
        assert!(matches!(error, Error::Aborted), "{error}");
    }
    let (head, _) = shared.head();
    assert_eq!(head.slot_for(domain(5), object(1))?, None);
    let second = match second {
        Ok(attached) => attached.number.get(),
        Err(_) => shared.attach(domain(5), object(2))?.number.get(),
    };
    assert_eq!(second, 1);
    assert_eq!(shared.attach(domain(5), object(1))?.number.get(), 2);
    assert_eq!(shared.attach(domain(5), object(3))?.number.get(), 3);
    Ok(())
}

#[test]
fn replay_lean_group_commit() -> Result<(), Box<dyn std::error::Error>> {
    let expected: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../prototypes/cas-provider-laws/vectors/arena-group-commit.json"
    ))?;
    let cas = MemoryCas::default().into_dyn();
    let base = index(cas.clone(), 8)?;
    let gate = Arc::new(Gate::default());
    let shared = SharedHead::new(base.clone(), 0, gate.store(cas.clone()));
    let a = domain(11);

    gate.allow(true);
    let first = shared.attach(a, object(1))?;
    assert_eq!(pair(&first), expected["first"]);

    let (visible, outside, owner, joined, third) = thread::scope(|s| {
        let owner = s.spawn(|| shared.attach(a, object(2)));
        gate.wait_entered(2);
        let (head, generation) = shared.head();
        let visible = head.slot_for(a, object(2)).unwrap();
        let outside = shared.publish(generation, base.root()).unwrap();
        let joined = s.spawn(|| shared.attach(a, object(2)));
        let third = s.spawn(|| shared.attach(a, object(3)));
        gate.allow(true);
        let owner = owner.join().unwrap().unwrap();
        let joined = joined.join().unwrap().unwrap();
        gate.allow(true);
        (
            visible,
            outside,
            owner,
            joined,
            third.join().unwrap().unwrap(),
        )
    });
    assert_eq!(
        json!(visible.map(NonZeroU64::get)),
        expected["pending_visible"]
    );
    assert_eq!(json!(outside.is_some()), expected["outside_while_pending"]);
    assert_eq!(pair(&owner), expected["owner"]);
    assert_eq!(pair(&joined), expected["joined"]);
    assert_eq!(pair(&third), expected["third"]);

    gate.allow(false);
    assert!(matches!(
        shared.attach(a, object(4)),
        Err(Error::MissingBlock { .. })
    ));
    let (_, refused, ok) = *gate.commits().last().unwrap();
    assert!(!ok);
    let failed = ObjectIndex::open(cas.clone(), refused)?.slot_for(a, object(4))?;
    assert_eq!(json!(failed.map(NonZeroU64::get)), expected["failed"]);
    assert_eq!(json!(shared.head().1), expected["failed_generation"]);
    gate.allow(true);
    assert_eq!(pair(&shared.attach(a, object(5))?), expected["renumbered"]);
    gate.allow(true);
    assert_eq!(pair(&shared.attach(a, object(4))?), expected["after"]);

    let (head, generation) = shared.head();
    let (left, detached_left) = head.attach(a, object(6))?;
    let (right, detached_right) = head.attach(a, object(7))?;
    assert_eq!(
        json!([detached_left.get(), detached_right.get()]),
        expected["detached"]
    );
    gate.allow(true);
    let won = shared.publish(generation, left.root())?;
    let lost = shared.publish(generation, right.root())?;
    assert_eq!(json!(won.is_some()), expected["won"]);
    assert_eq!(json!(lost.is_some()), expected["lost"]);
    gate.allow(true);
    assert_eq!(pair(&shared.attach(a, object(7))?), expected["replayed"]);

    // Crash with one group in flight: a new process starts from the last
    // recorded head and never sees the unpublished number.
    let (_, recorded, _) = *gate.commits().last().unwrap();
    let recorded_generation = shared.head().1;
    thread::scope(|s| -> Result<(), Box<dyn std::error::Error>> {
        let lost = s.spawn(|| shared.attach(a, object(8)));
        gate.wait_entered(gate.commits().len() + 1);
        let recovered = SharedHead::new(
            ObjectIndex::open(cas.clone(), recorded)?,
            recorded_generation,
            Gate::auto().store(cas.clone()),
        );
        assert_eq!(
            json!(recovered.attach(a, object(2))?.number.get()),
            expected["recovered"]
        );
        let fresh = recovered.attach(a, object(8))?;
        assert_eq!(pair(&fresh), expected["fresh"]);
        let (head, _) = recovered.head();
        let identities: Vec<_> = (1..=8)
            .map(|n| {
                let id = head.identify(a, NonZeroU64::new(n).unwrap()).unwrap();
                json!(id.map(|id| u64::from_be_bytes(id.0.as_bytes()[24..].try_into().unwrap())))
            })
            .collect();
        assert_eq!(json!(identities), expected["identities"]);
        gate.allow(false);
        assert!(lost.join().unwrap().is_err());
        let (_, unpublished, _) = *gate.commits().last().unwrap();
        let unpublished = ObjectIndex::open(cas.clone(), unpublished)?.slot_for(a, object(8))?;
        assert_eq!(
            json!(unpublished.map(NonZeroU64::get)),
            expected["unpublished"]
        );
        Ok(())
    })?;
    Ok(())
}

// Recovery after SIGKILL. A worker process numbers objects through SQLite
// group commits, records each published head in a file and reports every
// acknowledgment on stderr; the test kills it at varying points and checks
// the recorded head after each kill against every acknowledgment the worker
// completed. Reports avoid stdout: libtest writes `test shared_head_worker
// ... ` there without a newline, which would join the first report.

#[cfg(feature = "retention")]
const OBJECTS: u64 = 240;
#[cfg(feature = "retention")]
const KILL_DOMAIN: u64 = 77;

#[cfg(feature = "retention")]
fn head_file(dir: &Path) -> std::path::PathBuf {
    dir.join("head")
}

#[cfg(feature = "retention")]
fn read_head(dir: &Path, cas: Arc<dyn Cas>) -> Result<(ObjectIndex, u64), Error> {
    let text = fs::read_to_string(head_file(dir)).expect("recorded head");
    let (generation, root) = text.trim().split_once(' ').expect("generation and root");
    let root = Cid::<Bdasl>::from_bytes(&hex(root)).expect("root CID");
    Ok((ObjectIndex::open(cas, root)?, generation.parse().unwrap()))
}

#[cfg(feature = "retention")]
fn hex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

#[cfg(feature = "retention")]
fn write_head(dir: &Path, generation: u64, root: Cid<Bdasl>) -> std::io::Result<()> {
    let digits: String = root.to_bytes().iter().map(|b| format!("{b:02x}")).collect();
    let next = dir.join("head.next");
    fs::write(&next, format!("{generation} {digits}\n"))?;
    fs::rename(next, head_file(dir))
}

/// Run as a separate process: attach every object from eight threads.
#[cfg(feature = "retention")]
#[test]
fn shared_head_worker() -> Result<(), Box<dyn std::error::Error>> {
    let Some(dir) = env::var_os("COV_SHARED_HEAD_DIR") else {
        return Ok(());
    };
    let dir = Path::new(&dir).to_owned();
    let sqlite = Arc::new(SqliteCas::open(dir.join("blocks.db"))?);
    let cas: Arc<dyn Cas> = sqlite.clone();
    if !head_file(&dir).exists() {
        let base = index(cas.clone(), OBJECTS)?;
        write_head(&dir, 0, base.root())?;
    }
    let (head, generation) = read_head(&dir, cas)?;
    let target = dir.clone();
    let store = move |blocks: &[Bytes], generation: u64, root: Cid<Bdasl>| -> Result<(), Error> {
        for chunk in blocks.chunks(128) {
            sqlite.put_batch(chunk)?;
        }
        write_head(&target, generation, root).map_err(|_| Error::MissingBlock { cid: root })
    };
    let shared = SharedHead::new(head, generation, store);
    thread::scope(|s| {
        for lane in 0..8 {
            let shared = &shared;
            s.spawn(move || {
                for n in (1 + lane..=OBJECTS).step_by(8) {
                    let attached = shared.attach(domain(KILL_DOMAIN), object(n)).unwrap();
                    report(&format!(
                        "ack {n} {} {}\n",
                        attached.number, attached.generation
                    ));
                }
            });
        }
    });
    report("done\n");
    Ok(())
}

/// Write one report line to stderr in a single write, which a pipe keeps
/// whole, so a kill cannot split it.
#[cfg(feature = "retention")]
fn report(line: &str) {
    std::io::stderr().lock().write_all(line.as_bytes()).unwrap();
}

/// Parse one complete report line: an acknowledgment, or `None` for `done`.
///
/// Anything else fails the test, so no acknowledgment is skipped.
#[cfg(feature = "retention")]
fn parse_report(line: &str) -> Option<(u64, u64, u64)> {
    if line == "done" {
        return None;
    }
    let fields: Option<Vec<u64>> = line
        .strip_prefix("ack ")
        .and_then(|rest| rest.split(' ').map(|f| f.parse().ok()).collect());
    match fields.as_deref() {
        Some(&[n, number, generation]) => Some((n, number, generation)),
        _ => panic!("unexpected worker report {line:?}"),
    }
}

/// Parse a worker's whole report: its acknowledgments, and whether it finished.
///
/// A last line cut short by a kill was never completed and acknowledges
/// nothing; any other unterminated line fails the test.
#[cfg(feature = "retention")]
fn reports(bytes: &[u8], killed: bool) -> (Vec<(u64, u64, u64)>, bool) {
    let text = std::str::from_utf8(bytes).expect("UTF-8 reports");
    let (mut acks, mut finished) = (Vec::new(), false);
    for line in text.split_inclusive('\n') {
        let Some(line) = line.strip_suffix('\n') else {
            assert!(killed, "unterminated report {line:?}");
            break;
        };
        match parse_report(line) {
            Some(ack) => acks.push(ack),
            None => finished = true,
        }
    }
    (acks, finished)
}

/// Check a recorded head after a kill against every printed acknowledgment.
#[cfg(feature = "retention")]
fn check_recovered(
    dir: &Path,
    acks: &[(u64, u64, u64)],
) -> Result<u64, Box<dyn std::error::Error>> {
    let cas = SqliteCas::open(dir.join("blocks.db"))?.into_dyn();
    let (head, generation) = read_head(dir, cas)?;
    let mut seen = BTreeSet::new();
    let mut count = 0;
    while let Some(id) = head.identify(domain(KILL_DOMAIN), NonZeroU64::new(count + 1).unwrap())? {
        assert!(seen.insert(id), "object numbered twice");
        count += 1;
    }
    for &(n, number, acked_generation) in acks {
        assert!(
            acked_generation <= generation,
            "acknowledged an unrecorded head"
        );
        let number = NonZeroU64::new(number).unwrap();
        assert_eq!(head.identify(domain(KILL_DOMAIN), number)?, Some(object(n)));
        assert!(number.get() <= count);
    }
    Ok(count)
}

/// One worker run: every acknowledgment it completed, and how it ended.
#[cfg(feature = "retention")]
struct Run {
    acks: Vec<(u64, u64, u64)>,
    /// The worker reported `done`.
    finished: bool,
    /// The test's SIGKILL ended the worker.
    killed: bool,
}

/// Run a worker on `dir` and SIGKILL it once it has acknowledged `stop`
/// numbers, then read its reports to the end: acknowledgments written after
/// the `stop`th, before the kill landed, are checked too.
#[cfg(feature = "retention")]
fn run_worker(dir: &Path, stop: usize) -> Result<Run, Box<dyn std::error::Error>> {
    use std::os::unix::process::ExitStatusExt;
    let mut child = Command::new(env::current_exe()?)
        .args([
            "--exact",
            "shared_head_worker",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("COV_SHARED_HEAD_DIR", dir)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut lines = BufReader::new(child.stderr.take().unwrap());
    let (mut acks, mut finished, mut sent) = (Vec::new(), false, false);
    let mut line = String::new();
    while lines.read_line(&mut line)? > 0 {
        let Some(text) = line.strip_suffix('\n') else {
            // Cut short by the kill: never completed, so not an acknowledgment.
            assert!(sent, "unterminated report {line:?}");
            break;
        };
        match parse_report(text) {
            Some(ack) => acks.push(ack),
            None => finished = true,
        }
        if acks.len() == stop && !sent {
            child.kill()?;
            sent = true;
        }
        line.clear();
    }
    let status = child.wait()?;
    let killed = status.signal() == Some(9);
    assert!(
        (killed && sent) || (status.success() && finished),
        "{status:?}"
    );
    Ok(Run {
        acks,
        finished,
        killed,
    })
}

/// Run workers in turn on one directory, killing each after its `stops`
/// entry of acknowledgments (`usize::MAX` lets it finish), and check the
/// recorded head after every run against every acknowledgment so far. The
/// last run must finish. Returns how many runs the SIGKILL ended.
#[cfg(feature = "retention")]
fn kill_sequence(stops: &[usize]) -> Result<usize, Box<dyn std::error::Error>> {
    let dir = tempfile::TempDir::new()?;
    let mut acknowledged = Vec::new();
    let (mut killed, mut finished) = (0, false);
    for &stop in stops {
        let run = run_worker(dir.path(), stop)?;
        killed += usize::from(run.killed);
        finished = run.finished;
        if finished {
            // Every run attaches every object, so a finished run acknowledges each.
            assert_eq!(run.acks.len() as u64, OBJECTS);
        }
        acknowledged.extend(run.acks);
        let count = check_recovered(dir.path(), &acknowledged)?;
        if finished {
            assert_eq!(count, OBJECTS);
        }
    }
    assert!(finished, "the last run must finish");
    // A number acknowledged before a kill is the one every later run reports.
    let mut first = BTreeMap::new();
    for (n, number, _) in acknowledged {
        assert_eq!(*first.entry(n).or_insert(number), number);
    }
    assert_eq!(first.len() as u64, OBJECTS);
    Ok(killed)
}

#[cfg(feature = "retention")]
#[test]
fn sigkill_keeps_every_acknowledged_number() -> Result<(), Box<dyn std::error::Error>> {
    let killed = kill_sequence(&[1, 7, 30, 61, 113, usize::MAX])?;
    assert!(killed > 0, "no run ended in SIGKILL");
    Ok(())
}

/// Repeat kill sequences at seeded random points.
///
/// Runs `COV_SHARED_HEAD_KILL_LOOPS` sequences (default 8) of one to six
/// kills each, then a finishing run. `COV_SHARED_HEAD_KILL_SEED` replays the
/// seed the test prints.
#[cfg(feature = "retention")]
#[test]
fn sigkill_loop_keeps_every_acknowledged_number() -> Result<(), Box<dyn std::error::Error>> {
    let loops: usize = env::var("COV_SHARED_HEAD_KILL_LOOPS").map_or(Ok(8), |s| s.parse())?;
    let seed: u64 = match env::var("COV_SHARED_HEAD_KILL_SEED") {
        Ok(seed) => seed.parse()?,
        Err(_) => SystemTime::now()
            .duration_since(UNIX_EPOCH)?
            .subsec_nanos()
            .into(),
    };
    println!("seed {seed}");
    let mut state = seed;
    // SplitMix64.
    let mut next = |bound: u64| {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % bound
    };
    let mut killed = 0;
    for _ in 0..loops {
        // Past `OBJECTS` the worker finishes before the stop.
        let mut stops: Vec<usize> = (0..=next(5))
            .map(|_| usize::try_from(1 + next(OBJECTS + 8)).unwrap())
            .collect();
        stops.push(usize::MAX);
        killed += kill_sequence(&stops)?;
    }
    assert!(loops == 0 || killed > 0, "no run ended in SIGKILL");
    Ok(())
}

/// SIGKILL a worker at SQLite writes and syncs spread over a whole run, then
/// check the recorded head against its acknowledgments and finish the run.
/// Needs `strace`; run it with `--ignored`.
#[cfg(feature = "retention")]
#[test]
#[ignore = "needs strace"]
fn sigkill_at_sqlite_writes_keeps_acknowledged_numbers() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::process::ExitStatusExt;
    let seeded = tempfile::TempDir::new()?;
    {
        let cas = SqliteCas::open(seeded.path().join("blocks.db"))?.into_dyn();
        write_head(seeded.path(), 0, index(cas, OBJECTS)?.root())?;
    }
    let stride: usize = env::var("COV_SHARED_HEAD_STRIDE").map_or(Ok(7), |s| s.parse())?;
    let mut kills = 0;
    for syscall in ["pwrite64", "fdatasync", "fsync"] {
        for when in (1..).step_by(if syscall == "pwrite64" { stride } else { 1 }) {
            let dir = tempfile::TempDir::new()?;
            for entry in fs::read_dir(seeded.path())? {
                let entry = entry?;
                fs::copy(entry.path(), dir.path().join(entry.file_name()))?;
            }
            let db = dir.path().join("blocks.db");
            let mut wal = db.as_os_str().to_owned();
            wal.push("-wal");
            let output = Command::new("strace")
                .args(["-f", "-qq", "-o", "/dev/null", "-P"])
                .arg(&wal)
                .arg("-P")
                .arg(&db)
                .arg(format!("--trace={syscall}"))
                .arg(format!("--inject={syscall}:signal=KILL:when={when}"))
                .arg(env::current_exe()?)
                .args([
                    "--exact",
                    "shared_head_worker",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("COV_SHARED_HEAD_DIR", dir.path())
                .output()?;
            if output.status.signal() != Some(9) {
                assert!(output.status.success(), "{syscall} {when}: {output:?}");
                break;
            }
            kills += 1;
            let (mut acks, _) = reports(&output.stderr, true);
            check_recovered(dir.path(), &acks)?;
            let rerun = Command::new(env::current_exe()?)
                .args([
                    "--exact",
                    "shared_head_worker",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("COV_SHARED_HEAD_DIR", dir.path())
                .output()?;
            assert!(rerun.status.success(), "{rerun:?}");
            let before = acks.len();
            let (rerun_acks, finished) = reports(&rerun.stderr, false);
            assert!(finished && rerun_acks.len() as u64 == OBJECTS, "{rerun:?}");
            acks.extend(rerun_acks);
            assert_eq!(check_recovered(dir.path(), &acks)?, OBJECTS);
            let mut first = BTreeMap::new();
            for &(n, number, _) in &acks[..before] {
                first.insert(n, number);
            }
            for &(n, number, _) in &acks[before..] {
                assert_eq!(*first.entry(n).or_insert(number), number);
            }
        }
    }
    assert!(kills > 0);
    println!("{kills} SIGKILLs at SQLite writes and syncs recovered");
    Ok(())
}
