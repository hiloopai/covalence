//! Incremental snapshots on a sealed base: what one small edit costs, and
//! whether that cost depends on how many unrelated files the base holds.
//!
//! This measures an incremental snapshot: on a sealed base, overwrite one
//! small existing file, then repeat on a base with ten times as many
//! unrelated files, measuring the writer pause, the payload bytes read and
//! written and the directory nodes traversed. Unchanged payload must not be
//! rewritten, and the work must follow the changed data and its tree path
//! rather than walk the base.
//!
//! # Setup
//!
//! For each base size N, a base tree is built directly in an in-memory
//! store: N files of 180 to 220 bytes, 100 per directory under
//! `a###/b#/c#/`, one 3 MiB file per sample (three 1 MiB chunks under the
//! candidate profile `vc.cov.fs.x1.source.c20.f10`), and a 4 KiB scratch
//! file. The files the samples edit, and their directories, have the same
//! paths and bytes for every N; only the unrelated files differ.
//!
//! For each protocol and scenario, a fresh workspace store gets that base as
//! its upstream behind a `CountingCas`, so every read of a sealed block is
//! counted. A workspace is created over the base and takes an unmeasured
//! warm-up snapshot, so that the previous tree is not the origin. Then each
//! sample edits a different file and takes a `Basis::Both`,
//! `Durability::Local` snapshot as two timed calls:
//!
//! - `capture`: the writer pause.
//! - `commit`: the tree build, both overlays and the durable local receipt.
//!   Meanwhile another thread writes 4 KiB to the scratch file every 100 µs
//!   and records each write's latency. Those writes land in the next layer,
//!   which an unmeasured snapshot absorbs before the next sample.
//!
//! # Scenarios
//!
//! - `small-rewrite`: truncate a small file to 0 and write new bytes of the
//!   same length.
//! - `small-patch`: overwrite 8 bytes in the middle of a small file.
//! - `large-head`, `large-tail`: overwrite 16 bytes in the first or the last
//!   chunk of a 3 MiB file.
//! - `large-append`, `large-truncate`: append 4 KiB to a 3 MiB file, or
//!   truncate one by 4 KiB.
//! - `large-rewrite`: truncate a 3 MiB file to 0 and write 3 MiB of new
//!   bytes, as an editor saving it whole does.
//!
//! # Protocols
//!
//! - `cold`: before each sample the workspace is closed, every block of its
//!   `blocks.sqlite` is moved to the upstream, and the workspace is reopened
//!   with an empty `blocks.sqlite` and an empty node cache, as if every
//!   earlier snapshot had been sealed. Every read of a block that existed
//!   before the sample is counted, and every block the sample stores is a
//!   new row.
//! - `warm`: one open workspace serves every sample, as a running daemon
//!   would. Reads served by its node cache or by its own `blocks.sqlite` are
//!   not counted.
//!
//! # Counts per snapshot
//!
//! - Reads: blocks read from the upstream during `commit`, by kind. A block
//!   the snapshot stored and read back is not counted.
//! - Writes: the new rows of `blocks.sqlite`, by kind. Prolly nodes are
//!   split into directory nodes and change-map nodes (those reachable from
//!   the overlays' change maps). A non-empty raw block that the upstream
//!   already held is a rewrite of unchanged payload.
//! - Overlays: each overlay's traversal (`covalence_cas_vfs::changes`) is run
//!   again on its own with a cold cache, counting the directory nodes it
//!   reads.
//!
//! # Usage
//!
//! ```sh
//! cargo run --release -p covalence-cas-workspace --example incremental -- \
//!     --sizes 1000,10000 --samples 5 --work-dir /var/tmp
//! ```
//!
//! - `--sizes`: base sizes N, multiples of 100 (default `1000,10000`).
//! - `--samples`: snapshots per scenario, 1 to 40 (default 5).
//! - `--protocols`, `--scenarios`: comma-separated subsets (default all).
//! - `--out`: the JSON results (default
//!   `incremental-results.json`). A Markdown summary is
//!   written beside it as `results.md`.
//! - `--work-dir`: where the stores go (default the system's temporary
//!   directory). Fsyncs are timed on its file system.

use std::{
    collections::{BTreeMap, HashSet},
    error::Error as StdError,
    fmt::Write as _,
    fs,
    path::PathBuf,
    process::Command,
    sync::{
        Arc, Barrier,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error as CasError, Get, Put, ready};
use covalence_cas_vfs::{Delta, Entry, Path, Profile, Tree, changes, file};
use covalence_cas_workspace::{
    Basis, Commit, Durability, Ino, Outcome, Receipt, RequestId, SnapshotRequest, Store, Workspace,
    WorkspaceId,
    counting::{CountingCas, Counts, Tally},
};
use covalence_lib_cid::{Bdasl, Cid, Codec, Fact, HashFn};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_sqlite::Connection;
use serde_json::{Value as Json, json};

type Result<T, E = Box<dyn StdError>> = std::result::Result<T, E>;

/// The candidate profile: 1 MiB chunks, 1024 children per index node.
const PROFILE: Profile = Profile::CANDIDATE;
/// Small files per leaf directory.
const PER_DIR: usize = 100;
/// The length of each large file: three full chunks.
const LARGE: u64 = 3 << 20;
/// The file the concurrent writer overwrites.
const SCRATCH: &str = "scratch/latency.bin";
/// The scratch file's length, and the length of each concurrent write.
const SCRATCH_SIZE: usize = 4096;
/// The small file the warm-up snapshot rewrites. No sample edits it.
const WARM_UP: usize = 99;
/// The pause between two concurrent writes.
const WRITE_GAP: Duration = Duration::from_micros(100);
/// Writes timed with no snapshot running, for comparison.
const IDLE_WRITES: usize = 50;
/// The one workspace of each store.
const WORKSPACE: WorkspaceId = WorkspaceId([0x5a; 16]);
/// The `$type` prefix of Prolly nodes, and the types of file index nodes
/// and delta records.
const PROLLY: &str = "vc.cov.prolly.";
const INDEX: &str = "vc.cov.fs.x1.file";
const DELTA: &str = "vc.cov.fs.x1.delta";

fn main() {
    if let Err(error) = run() {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let args = Args::parse()?;
    let started = Instant::now();
    let work = match &args.work_dir {
        Some(dir) => {
            fs::create_dir_all(dir)?;
            tempfile::Builder::new()
                .prefix("incremental-")
                .tempdir_in(dir)?
        }
        None => tempfile::Builder::new().prefix("incremental-").tempdir()?,
    };
    eprintln!("stores under {}", work.path().display());
    let mut ids = Ids(0);
    let mut bases = Vec::new();
    let mut samples = Vec::new();
    for &n in &args.sizes {
        let base = build_base(n, args.samples)?;
        eprintln!(
            "N={n}: base of {} files, {} directory nodes, built in {:.0} ms",
            base.metrics.get("files"),
            base.metrics.get("dir_nodes"),
            base.metrics.get("build_ms"),
        );
        for &protocol in &args.protocols {
            for &scenario in &args.scenarios {
                let dir = work
                    .path()
                    .join(format!("n{n}-{}-{}", protocol.name(), scenario.name()));
                let found = run_session(&base, dir, protocol, scenario, args.samples, &mut ids)?;
                for sample in &found {
                    let m = &sample.metrics;
                    eprintln!(
                        "N={n} {} {} #{}: capture {:.2} ms, commit {:.2} ms, read {} dir nodes + {} B payload, wrote {} dir nodes + {} B payload",
                        protocol.name(),
                        scenario.name(),
                        sample.index,
                        m.get("capture_ms"),
                        m.get("commit_ms"),
                        m.get("read_dir_nodes"),
                        m.get("read_payload_bytes"),
                        m.get("write_dir_nodes"),
                        m.get("write_payload_bytes"),
                    );
                }
                samples.extend(found);
            }
        }
        bases.push(base);
    }
    let report = Report {
        args: &args,
        bases: &bases,
        samples: &samples,
        elapsed: started.elapsed(),
    };
    let (json, markdown) = report.render()?;
    if let Some(parent) = args.out.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&args.out, serde_json::to_string_pretty(&json)?)?;
    let summary = args.out.with_file_name("results.md");
    fs::write(&summary, &markdown)?;
    println!("{markdown}");
    eprintln!("wrote {} and {}", args.out.display(), summary.display());
    Ok(())
}

/// The command line.
struct Args {
    command: Vec<String>,
    sizes: Vec<usize>,
    samples: usize,
    protocols: Vec<Protocol>,
    scenarios: Vec<Scenario>,
    out: PathBuf,
    work_dir: Option<PathBuf>,
}

const USAGE: &str = "usage: incremental [--sizes 1000,10000] [--samples 5] \
    [--protocols cold,warm] [--scenarios small-rewrite,...] [--out results.json] [--work-dir DIR]";

impl Args {
    fn parse() -> Result<Self> {
        let command: Vec<String> = std::env::args().collect();
        let mut args = Args {
            command: command.clone(),
            sizes: vec![1_000, 10_000],
            samples: 5,
            protocols: vec![Protocol::Cold, Protocol::Warm],
            scenarios: Scenario::ALL.to_vec(),
            out: PathBuf::from("incremental-results.json"),
            work_dir: None,
        };
        let mut rest = command.iter().skip(1);
        while let Some(flag) = rest.next() {
            let mut value = || {
                rest.next()
                    .map(String::as_str)
                    .ok_or_else(|| format!("{flag} needs a value\n{USAGE}"))
            };
            match flag.as_str() {
                "--sizes" => {
                    args.sizes = value()?
                        .split(',')
                        .map(|size| size.replace('_', "").parse())
                        .collect::<Result<_, _>>()?;
                }
                "--samples" => args.samples = value()?.parse()?,
                "--protocols" => {
                    args.protocols = value()?
                        .split(',')
                        .map(Protocol::parse)
                        .collect::<Result<_>>()?;
                }
                "--scenarios" => {
                    args.scenarios = value()?
                        .split(',')
                        .map(Scenario::parse)
                        .collect::<Result<_>>()?;
                }
                "--out" => args.out = value()?.into(),
                "--work-dir" => args.work_dir = Some(value()?.into()),
                "-h" | "--help" => {
                    println!("{USAGE}");
                    std::process::exit(0);
                }
                other => return Err(format!("unknown argument {other}\n{USAGE}").into()),
            }
        }
        if args.sizes.is_empty() || args.sizes.iter().any(|&n| n < PER_DIR || n % PER_DIR != 0) {
            return Err(format!("sizes must be multiples of {PER_DIR}").into());
        }
        if !(1..=40).contains(&args.samples) {
            return Err("samples must be 1 to 40".into());
        }
        Ok(args)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Protocol {
    Cold,
    Warm,
}

impl Protocol {
    fn name(self) -> &'static str {
        match self {
            Protocol::Cold => "cold",
            Protocol::Warm => "warm",
        }
    }

    fn parse(text: &str) -> Result<Self> {
        [Protocol::Cold, Protocol::Warm]
            .into_iter()
            .find(|protocol| protocol.name() == text)
            .ok_or_else(|| format!("unknown protocol {text}").into())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Scenario {
    SmallRewrite,
    SmallPatch,
    LargeHead,
    LargeTail,
    LargeAppend,
    LargeTruncate,
    LargeRewrite,
}

impl Scenario {
    const ALL: [Scenario; 7] = [
        Scenario::SmallRewrite,
        Scenario::SmallPatch,
        Scenario::LargeHead,
        Scenario::LargeTail,
        Scenario::LargeAppend,
        Scenario::LargeTruncate,
        Scenario::LargeRewrite,
    ];

    fn name(self) -> &'static str {
        match self {
            Scenario::SmallRewrite => "small-rewrite",
            Scenario::SmallPatch => "small-patch",
            Scenario::LargeHead => "large-head",
            Scenario::LargeTail => "large-tail",
            Scenario::LargeAppend => "large-append",
            Scenario::LargeTruncate => "large-truncate",
            Scenario::LargeRewrite => "large-rewrite",
        }
    }

    fn parse(text: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|scenario| scenario.name() == text)
            .ok_or_else(|| format!("unknown scenario {text}").into())
    }
}

// ---------------------------------------------------------------------------
// The base: deterministic files at fixed paths.

/// The leaf directory `j`: `a###/b#/c#`, ten per `b#` and a hundred per
/// `a###`.
fn leaf_dir(j: usize) -> String {
    format!("a{:03}/b{}/c{}", j / 100, j / 10 % 10, j % 10)
}

/// The path of small file `i`, the `i % 100`th of leaf directory `i / 100`.
fn small_path(i: usize) -> String {
    format!("{}/f{i:06}.txt", leaf_dir(i / PER_DIR))
}

/// The path of large file `k`, in one of the first ten leaf directories.
fn large_path(k: usize) -> String {
    format!("{}/big{k:02}.bin", leaf_dir(k % 10))
}

/// SplitMix64: a fixed, well-mixed sequence for file contents.
fn mix(x: u64) -> u64 {
    let x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// The length of small file `i`: 180 to 220 bytes.
fn small_size(i: usize) -> usize {
    180 + (mix(i as u64) % 41) as usize
}

/// Version `version` of small file `i`: text lines, unique per file and
/// version, always `small_size(i)` bytes long.
fn small_content(i: usize, version: u64) -> Vec<u8> {
    let size = small_size(i);
    let mut bytes = format!("file {i} version {version}\n").into_bytes();
    let mut state = mix(((i as u64) << 16) ^ version);
    while bytes.len() < size {
        state = mix(state);
        bytes.push(if state.is_multiple_of(16) {
            b'\n'
        } else {
            b'a' + (state >> 8) as u8 % 26
        });
    }
    bytes
}

/// `len` pseudo-random bytes from `seed`.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(len + 8);
    let mut state = seed;
    while bytes.len() < len {
        state = mix(state);
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    bytes.truncate(len);
    bytes
}

/// The bytes of large file `k`.
fn large_content(k: usize) -> Vec<u8> {
    noise(0x1a_0000 + k as u64, LARGE as usize)
}

/// `bytes`, each changed.
fn flip(bytes: &[u8]) -> Vec<u8> {
    bytes.iter().map(|byte| byte ^ 0xa5).collect()
}

/// A sealed base tree in its own store.
struct Base {
    n: usize,
    store: Arc<MemoryCas>,
    root: Cid<Bdasl>,
    metrics: Metrics,
}

/// Build the base of `n` small files and `large` large ones, and count its
/// blocks.
fn build_base(n: usize, large: usize) -> Result<Base> {
    let store = Arc::new(MemoryCas::default());
    let cas: Arc<dyn Cas> = store.clone();
    let began = Instant::now();
    let mut entries = Vec::with_capacity(n + large + 1);
    for i in 0..n {
        let content = file::store(&*cas, PROFILE, &small_content(i, 0))?;
        entries.push((Path::parse(small_path(i))?, Entry::file(content)));
    }
    for k in 0..large {
        let content = file::store(&*cas, PROFILE, &large_content(k))?;
        entries.push((Path::parse(large_path(k))?, Entry::file(content)));
    }
    let content = file::store(&*cas, PROFILE, &[0; SCRATCH_SIZE])?;
    entries.push((Path::parse(SCRATCH)?, Entry::file(content)));
    let tree = Tree::build(cas.clone(), PROFILE, entries)?;
    let mut metrics = Metrics::default();
    metrics.ms("build_ms", began.elapsed());
    // A full check reads every block of the tree once.
    let counting = Arc::new(CountingCas::new(cas.clone()));
    Tree::open(counting.clone(), PROFILE, tree.root()).verify()?;
    reads(&mut metrics, "", &counting.counts());
    let (mut files, mut directories) = (0, 1);
    for item in tree.walk()? {
        match item?.1 {
            Entry::Directory { .. } => directories += 1,
            _ => files += 1,
        }
    }
    metrics.set("files", files as f64);
    metrics.set("directories", directories as f64);
    metrics.set("store_blocks", store.len() as f64);
    Ok(Base {
        n,
        store,
        root: tree.root(),
        metrics,
    })
}

// ---------------------------------------------------------------------------
// The upstream: the base, plus the blocks of earlier samples once sealed.

/// The sealed blocks of one session: the base, and what earlier samples
/// stored once they are moved here. Reads try both; writes go to `later`.
struct Sealed {
    base: Arc<MemoryCas>,
    later: MemoryCas,
}

impl Get for Sealed {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, CasError> {
        match Get::<Cid>::get_unchecked(&self.later, key)? {
            Some(bytes) => Ok(Some(bytes)),
            None => Get::<Cid>::get_unchecked(&*self.base, key),
        }
    }

    fn get_fact_unchecked(&self, key: &Cid) -> Result<Option<Fact>, CasError> {
        match Get::<Cid>::get_fact_unchecked(&self.later, key)? {
            Some(fact) => Ok(Some(fact)),
            None => Get::<Cid>::get_fact_unchecked(&*self.base, key),
        }
    }
}

impl AsyncGet for Sealed {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for Sealed {
    fn put(&self, bytes: Bytes) -> Result<Cid, CasError> {
        Put::<Cid>::put(&self.later, bytes)
    }
}

impl AsyncPut for Sealed {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for Sealed {
    fn has(&self, key: &Cid) -> Result<bool, CasError> {
        Ok(self.later.has(key)? || self.base.has(key)?)
    }
}

// ---------------------------------------------------------------------------
// A session: one workspace in its own store directory.

/// Request IDs, unique within a run.
struct Ids(u64);

impl Ids {
    fn next(&mut self) -> RequestId {
        self.0 += 1;
        let mut id = [0xa7; 16];
        id[8..].copy_from_slice(&self.0.to_be_bytes());
        id
    }
}

/// A `Both`, `Local` snapshot request.
fn request(id: RequestId) -> SnapshotRequest {
    SnapshotRequest {
        request_id: id,
        basis: Basis::Both,
        durability: Durability::Local,
    }
}

/// Take an unmeasured local snapshot.
fn snapshot(workspace: &Workspace, ids: &mut Ids) -> Result<Receipt> {
    match workspace.snapshot(request(ids.next()))? {
        Outcome::Committed(receipt) => Ok(receipt),
        Outcome::Pending(_) => Err("a local snapshot is pending".into()),
    }
}

/// One workspace over a sealed upstream, in its own store directory.
struct Session {
    dir: PathBuf,
    sealed: Arc<Sealed>,
    counting: Arc<CountingCas>,
    store: Store,
    workspace: Workspace,
    /// A connection of our own to `blocks.sqlite`, to list new rows.
    blocks: Connection,
}

impl Session {
    /// A store in `dir` over `base`, with a new workspace whose origin is
    /// `origin`.
    fn create(dir: PathBuf, base: &Arc<MemoryCas>, origin: Cid<Bdasl>) -> Result<Self> {
        let sealed = Arc::new(Sealed {
            base: base.clone(),
            later: MemoryCas::default(),
        });
        let counting = Arc::new(CountingCas::new(sealed.clone()));
        Self::open(dir, sealed, counting, Some(origin))
    }

    fn open(
        dir: PathBuf,
        sealed: Arc<Sealed>,
        counting: Arc<CountingCas>,
        origin: Option<Cid<Bdasl>>,
    ) -> Result<Self> {
        let store = Store::open(&dir, Some(counting.clone() as Arc<dyn Cas>))?;
        let workspace = match origin {
            Some(origin) => store.create(WORKSPACE, PROFILE, origin, true)?,
            None => store.open_workspace(WORKSPACE)?,
        };
        let blocks = Connection::open(dir.join("blocks.sqlite"))?;
        blocks.busy_timeout(Duration::from_secs(30))?;
        Ok(Session {
            dir,
            sealed,
            counting,
            store,
            workspace,
            blocks,
        })
    }

    /// The last row of `blocks.sqlite`.
    fn mark(&self) -> Result<i64> {
        Ok(self
            .blocks
            .query_one_with("SELECT COALESCE(MAX(blobid), 0) FROM blobs", (), |row| {
                row.column(0)
            })?)
    }

    /// The blocks stored after row `mark`.
    fn since(&self, mark: i64) -> Result<Vec<Vec<u8>>> {
        let mut statement = self
            .blocks
            .prepare("SELECT data FROM blobs WHERE blobid > ?1 ORDER BY blobid")?;
        let rows = statement.rows((mark,))?.map(|row| row.column::<Vec<u8>>(0));
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Close the workspace, move every block of `blocks.sqlite` to the
    /// sealed upstream, and reopen the workspace over an empty
    /// `blocks.sqlite`, with an empty node cache.
    fn reseal(self) -> Result<Self> {
        let Session {
            dir,
            sealed,
            counting,
            store,
            workspace,
            blocks,
        } = self;
        workspace.close_clean()?;
        drop(store);
        {
            let mut statement = blocks.prepare("SELECT data FROM blobs")?;
            let mut rows = statement.rows(())?;
            while let Some(mut row) = rows.next()? {
                sealed.put(Bytes::from(row.column::<Vec<u8>>(0)?))?;
            }
        }
        drop(blocks);
        for suffix in ["", "-wal", "-shm"] {
            let path = dir.join(format!("blocks.sqlite{suffix}"));
            if path.exists() {
                fs::remove_file(path)?;
            }
        }
        Self::open(dir, sealed, counting, None)
    }

    /// Close the workspace and delete the store.
    fn close(self) -> Result<()> {
        let Session {
            dir,
            store,
            workspace,
            blocks,
            ..
        } = self;
        workspace.close_clean()?;
        drop((store, blocks));
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}

/// One measured snapshot.
struct Sample {
    n: usize,
    protocol: Protocol,
    scenario: Scenario,
    index: usize,
    metrics: Metrics,
    /// Latencies of the writes made beside the commit, in milliseconds.
    beside: Vec<f64>,
    /// Latencies of writes with no snapshot running, in milliseconds.
    idle: Vec<f64>,
    record: Json,
}

/// Run `samples` measured snapshots of `scenario` in a new workspace over
/// `base`, in store directory `dir`.
fn run_session(
    base: &Base,
    dir: PathBuf,
    protocol: Protocol,
    scenario: Scenario,
    samples: usize,
    ids: &mut Ids,
) -> Result<Vec<Sample>> {
    let plans: Vec<Change> = (0..samples)
        .map(|sample| Change::plan(scenario, sample, base.n))
        .collect();
    let mut session = Session::create(dir, &base.store, base.root)?;
    let (scratch, inos) = {
        let workspace = &session.workspace;
        // Number every file the session edits now, so that no measured
        // edit reads the tree.
        let resolve =
            |path: &str| -> Result<Ino> { Ok(workspace.resolve(&Path::parse(path)?)?.ino) };
        let scratch = resolve(SCRATCH)?;
        let inos = plans
            .iter()
            .map(|change| resolve(&change.path))
            .collect::<Result<Vec<_>>>()?;
        // An unrelated edit, so the previous tree differs from the origin.
        let warm_up = resolve(&small_path(WARM_UP))?;
        workspace.setattr(warm_up, Some(0), None)?;
        workspace.write(warm_up, 0, &small_content(WARM_UP, 1))?;
        snapshot(workspace, ids)?;
        (scratch, inos)
    };
    let mut out = Vec::new();
    for (index, (change, &ino)) in plans.iter().zip(&inos).enumerate() {
        if protocol == Protocol::Cold {
            session = session.reseal()?;
        }
        let (metrics, beside, idle, receipt) = measure(&session, ids, change, ino, scratch)?;
        let record = json!({
            "n": base.n,
            "protocol": protocol.name(),
            "scenario": scenario.name(),
            "sample": index,
            "path": change.path,
            "bytes_before": change.before,
            "bytes_after": change.after,
            "metrics": metrics.json(),
            "latency_us": {
                "beside_commit": beside.iter().map(|ms| (ms * 1e3).round()).collect::<Vec<_>>(),
                "idle": idle.iter().map(|ms| (ms * 1e3).round()).collect::<Vec<_>>(),
            },
            "receipt": {
                "tree": receipt.tree.to_string(),
                "cut": receipt.cut,
                "version": receipt.version,
                "origin": receipt.origin.map(|overlay| overlay.delta.to_string()),
                "previous": receipt.previous.map(|overlay| overlay.delta.to_string()),
            },
        });
        out.push(Sample {
            n: base.n,
            protocol,
            scenario,
            index,
            metrics,
            beside,
            idle,
            record,
        });
        // Absorb the writes made beside the commit.
        snapshot(&session.workspace, ids)?;
    }
    session.close()?;
    Ok(out)
}

// ---------------------------------------------------------------------------
// One sample.

/// One sample's edit, and what its snapshot should store and read.
struct Change {
    path: String,
    /// The file's length before the edit.
    before: u64,
    /// Truncate to this length first.
    truncate: Option<u64>,
    /// Then write these bytes at this offset.
    write: Option<(u64, Vec<u8>)>,
    /// The file's length after the edit.
    after: u64,
    /// Bytes the edited file must hold, at an offset.
    check: (u64, Vec<u8>),
    /// The payload the snapshot should store: the edited file (small), or
    /// the chunks the edit touches (large), in blocks and bytes.
    payload_blocks: u64,
    payload_written: u64,
    /// The least payload the snapshot must read: the old bytes that the new
    /// blocks keep.
    payload_read: u64,
}

impl Change {
    /// The edit of sample `sample` of `scenario` on a base of `n` small
    /// files. Small files come from the first ten leaf directories, which
    /// every base of 1000 files or more has alike.
    fn plan(scenario: Scenario, sample: usize, n: usize) -> Change {
        let dirs = (n / PER_DIR).min(10);
        let chunk = PROFILE.chunk_size();
        match scenario {
            Scenario::SmallRewrite | Scenario::SmallPatch => {
                let rewrite = scenario == Scenario::SmallRewrite;
                let (shift, first) = if rewrite { (0, 10) } else { (5, 50) };
                let i = (sample + shift) % dirs * PER_DIR + first + sample / dirs;
                let original = small_content(i, 0);
                let size = original.len() as u64;
                let (truncate, at, bytes, read) = if rewrite {
                    (Some(0), 0, small_content(i, 1), 0)
                } else {
                    let at = original.len() / 2;
                    (None, at, flip(&original[at..at + 8]), size)
                };
                Change {
                    path: small_path(i),
                    before: size,
                    truncate,
                    write: Some((at as u64, bytes.clone())),
                    after: size,
                    check: (at as u64, bytes),
                    payload_blocks: 1,
                    payload_written: size,
                    payload_read: read,
                }
            }
            Scenario::LargeHead | Scenario::LargeTail => {
                let original = large_content(sample);
                let at = if scenario == Scenario::LargeHead {
                    100
                } else {
                    LARGE as usize - 116
                };
                let bytes = flip(&original[at..at + 16]);
                Change {
                    path: large_path(sample),
                    before: LARGE,
                    truncate: None,
                    write: Some((at as u64, bytes.clone())),
                    after: LARGE,
                    check: (at as u64, bytes),
                    payload_blocks: 1,
                    payload_written: chunk,
                    payload_read: chunk,
                }
            }
            Scenario::LargeAppend => {
                let bytes = noise(0xa99e_0000 + sample as u64, 4096);
                Change {
                    path: large_path(sample),
                    before: LARGE,
                    truncate: None,
                    write: Some((LARGE, bytes.clone())),
                    after: LARGE + 4096,
                    check: (LARGE, bytes),
                    payload_blocks: 1,
                    payload_written: 4096,
                    payload_read: 0,
                }
            }
            Scenario::LargeTruncate => {
                let after = LARGE - 4096;
                let original = large_content(sample);
                let tail = original[after as usize - 16..after as usize].to_vec();
                Change {
                    path: large_path(sample),
                    before: LARGE,
                    truncate: Some(after),
                    write: None,
                    after,
                    check: (after - 16, tail),
                    payload_blocks: 1,
                    payload_written: chunk - 4096,
                    payload_read: chunk,
                }
            }
            Scenario::LargeRewrite => {
                let bytes = noise(0x5a7e_0000 + sample as u64, LARGE as usize);
                Change {
                    path: large_path(sample),
                    before: LARGE,
                    truncate: Some(0),
                    write: Some((0, bytes.clone())),
                    after: LARGE,
                    check: (LARGE - 4096, bytes[bytes.len() - 4096..].to_vec()),
                    payload_blocks: LARGE / chunk,
                    payload_written: LARGE,
                    payload_read: 0,
                }
            }
        }
    }

    /// Whether the edit touches at most one chunk.
    fn one_chunk(&self) -> bool {
        self.payload_blocks == 1
    }

    /// Make the edit through file operations.
    fn apply(&self, workspace: &Workspace, ino: Ino) -> Result<()> {
        if let Some(size) = self.truncate {
            workspace.setattr(ino, Some(size), None)?;
        }
        if let Some((at, bytes)) = &self.write {
            workspace.write(ino, *at, bytes)?;
        }
        Ok(())
    }

    /// Check the snapshot's tree and its previous overlay.
    fn verify(&self, cas: &Arc<dyn Cas>, receipt: &Receipt) -> Result<()> {
        let tree = Tree::open(cas.clone(), PROFILE, receipt.tree);
        let path = Path::parse(&self.path)?;
        let size = tree.content(&path)?.size;
        ensure(size == self.after, || {
            format!("{} is {size} bytes, not {}", self.path, self.after)
        })?;
        let (at, bytes) = &self.check;
        let found = tree.read_at(&path, *at, bytes.len() as u64)?;
        ensure(found[..] == bytes[..], || {
            format!("{} holds other bytes at {at}", self.path)
        })?;
        let overlay = receipt.previous.ok_or("no previous overlay")?;
        let delta = Delta::load(&**cas, overlay.delta)?;
        let edits: Vec<_> = delta.edits(cas.clone())?.collect::<Result<_, _>>()?;
        ensure(edits.len() == 1 && edits[0].0 == path, || {
            format!("the previous overlay has {} edits", edits.len())
        })
    }
}

fn ensure(condition: bool, message: impl FnOnce() -> String) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(message().into())
    }
}

/// Edit, capture and commit one snapshot, and count what it read and
/// stored. Returns the metrics, the latencies of writes beside the commit
/// and with nothing running, and the receipt.
fn measure(
    session: &Session,
    ids: &mut Ids,
    change: &Change,
    ino: Ino,
    scratch: Ino,
) -> Result<(Metrics, Vec<f64>, Vec<f64>, Receipt)> {
    let workspace = &session.workspace;
    let counting = &session.counting;
    let mut m = Metrics::default();

    // The edit: journal and spool only.
    counting.reset();
    let began = Instant::now();
    change.apply(workspace, ino)?;
    m.ms("edit_ms", began.elapsed());
    m.set("edit_read_blocks", total_reads(&counting.counts()));

    // The writer pause.
    counting.reset();
    let before = session.mark()?;
    let id = ids.next();
    let began = Instant::now();
    workspace.capture(request(id))?;
    m.ms("capture_ms", began.elapsed());
    m.set("capture_read_blocks", total_reads(&counting.counts()));
    let captured = session.mark()?;
    m.set("capture_new_blocks", (captured - before) as f64);

    // The build, both overlays and the durable receipt, beside a writer.
    counting.reset();
    let (receipt, took, beside) = commit_beside_writes(workspace, &id, scratch)?;
    m.ms("commit_ms", took);
    m.set("snapshot_ms", m.get("capture_ms") + m.get("commit_ms"));
    reads(&mut m, "read_", &counting.counts());
    let rows = session.since(captured)?;
    let idle = idle_writes(workspace, scratch)?;
    let beside: Vec<f64> = beside.iter().map(|d| d.as_secs_f64() * 1e3).collect();
    let idle: Vec<f64> = idle.iter().map(|d| d.as_secs_f64() * 1e3).collect();
    let (median, max) = stats(beside.iter().copied());
    m.set("beside_writes", beside.len() as f64);
    m.set("beside_write_median_ms", median);
    m.set("beside_write_max_ms", max);
    let (median, max) = stats(idle.iter().copied());
    m.set("idle_write_median_ms", median);
    m.set("idle_write_max_ms", max);

    // What the snapshot stored.
    let cas = session.store.cas().clone();
    let maps = change_map_nodes(&*cas, &receipt)?;
    writes(&mut m, &rows, &*session.sealed, &maps)?;
    let written = m.get("write_payload_bytes");
    m.set("expected_payload_blocks", change.payload_blocks as f64);
    m.set("expected_payload_written", change.payload_written as f64);
    m.set("expected_payload_read", change.payload_read as f64);
    let flag = |ok: bool| f64::from(u8::from(ok));
    m.set(
        "payload_written_ok",
        flag(
            m.get("write_payload_blocks") == change.payload_blocks as f64
                && written == change.payload_written as f64,
        ),
    );
    m.set(
        "payload_read_ok",
        flag(m.get("read_payload_bytes") == change.payload_read as f64),
    );
    if change.one_chunk() {
        m.set(
            "payload_written_within_chunk",
            flag(written <= PROFILE.chunk_size() as f64),
        );
    }

    // Each overlay's traversal alone, with a cold cache.
    for (name, overlay) in [("origin", receipt.origin), ("previous", receipt.previous)] {
        if let Some(overlay) = overlay {
            let (edits, nodes) = traverse(&cas, overlay.basis, receipt.tree)?;
            m.set(&format!("{name}_edits"), edits as f64);
            m.set(&format!("{name}_traverse_dir_nodes"), nodes as f64);
        }
    }
    change.verify(&cas, &receipt)?;
    Ok((m, beside, idle, receipt))
}

/// Commit `id` while another thread writes to `scratch`. Returns the
/// receipt, the commit's duration, and the latency of each write that
/// started during it.
fn commit_beside_writes(
    workspace: &Workspace,
    id: &RequestId,
    scratch: Ino,
) -> Result<(Receipt, Duration, Vec<Duration>)> {
    let stop = Arc::new(AtomicBool::new(false));
    let start = Arc::new(Barrier::new(2));
    let writer = {
        let (workspace, stop, start) = (workspace.clone(), stop.clone(), start.clone());
        thread::spawn(move || {
            let mut block = vec![0; SCRATCH_SIZE];
            let mut writes = Vec::new();
            start.wait();
            let mut count = 0u64;
            while !stop.load(Ordering::Acquire) {
                count += 1;
                block[..8].copy_from_slice(&count.to_le_bytes());
                let began = Instant::now();
                workspace
                    .write(scratch, 0, &block)
                    .expect("a write beside the commit");
                writes.push((began, began.elapsed()));
                thread::sleep(WRITE_GAP);
            }
            writes
        })
    };
    start.wait();
    let began = Instant::now();
    let receipt = workspace.commit(id, Commit::Local);
    let took = began.elapsed();
    stop.store(true, Ordering::Release);
    let writes = writer.join().map_err(|_| "the writer thread panicked")?;
    let ended = began + took;
    let during = writes
        .into_iter()
        .filter(|&(at, _)| at >= began && at < ended)
        .map(|(_, latency)| latency)
        .collect();
    Ok((receipt?, took, during))
}

/// The latencies of writes to `scratch` with no snapshot running.
fn idle_writes(workspace: &Workspace, scratch: Ino) -> Result<Vec<Duration>> {
    let mut block = vec![0xee; SCRATCH_SIZE];
    let mut latencies = Vec::with_capacity(IDLE_WRITES);
    for count in 0..IDLE_WRITES as u64 {
        block[..8].copy_from_slice(&count.to_le_bytes());
        let began = Instant::now();
        workspace.write(scratch, 0, &block)?;
        latencies.push(began.elapsed());
        thread::sleep(WRITE_GAP);
    }
    Ok(latencies)
}

/// The edits from `basis` to `result`, walked alone with a cold cache, and
/// the directory nodes that read.
fn traverse(cas: &Arc<dyn Cas>, basis: Cid<Bdasl>, result: Cid<Bdasl>) -> Result<(usize, u64)> {
    let counting = Arc::new(CountingCas::new(cas.clone()));
    let store: Arc<dyn Cas> = counting.clone();
    let basis = Tree::open(store.clone(), PROFILE, basis);
    let result = Tree::open(store, PROFILE, result);
    let edits = changes(&basis, &result)?.collect::<Result<Vec<_>, _>>()?;
    Ok((edits.len(), counting.counts().directory_nodes_read()))
}

/// Every node of the change maps of `receipt`'s overlays.
fn change_map_nodes(cas: &dyn Cas, receipt: &Receipt) -> Result<HashSet<Cid<Bdasl>>> {
    let mut nodes = HashSet::new();
    for overlay in [receipt.origin, receipt.previous].into_iter().flatten() {
        let mut pending = vec![Delta::load(cas, overlay.delta)?.changes];
        while let Some(cid) = pending.pop() {
            if !nodes.insert(cid) {
                continue;
            }
            let bytes = cas
                .get(&cid.into())?
                .ok_or("a change-map node is missing")?;
            if let Ok(Value::Map(node)) = Value::decode(&bytes)
                && let Some(Value::List(children)) = node.get("children")
            {
                for child in children {
                    if let Value::List(fields) = child
                        && let Some(Value::Link(link)) = fields.get(2)
                    {
                        pending.push(*link);
                    }
                }
            }
        }
    }
    Ok(nodes)
}

/// The `$type` of the DRISL record in `bytes`, if it is one.
fn record_type(bytes: &[u8]) -> Option<String> {
    match Value::decode(bytes) {
        Ok(Value::Map(map)) => match map.get("$type") {
            Some(Value::String(kind)) => Some(kind.clone()),
            _ => None,
        },
        _ => None,
    }
}

/// Every block read, of any kind.
fn total_reads(counts: &Counts) -> f64 {
    let records: u64 = counts.records.values().map(|tally| tally.reads).sum();
    (counts.payload.reads + records) as f64
}

/// Record what `counts` read, by kind, under keys starting with `prefix`.
fn reads(m: &mut Metrics, prefix: &str, counts: &Counts) {
    let record = |kind: &str| counts.records.get(kind).copied().unwrap_or_default();
    let prolly = counts
        .records
        .iter()
        .filter(|(kind, _)| kind.starts_with(PROLLY))
        .fold(Tally::default(), |sum, (_, tally)| Tally {
            reads: sum.reads + tally.reads,
            read_bytes: sum.read_bytes + tally.read_bytes,
            ..sum
        });
    let bytes: u64 = counts.payload.read_bytes
        + counts
            .records
            .values()
            .map(|tally| tally.read_bytes)
            .sum::<u64>();
    let values = [
        ("payload_blocks", counts.payload.reads),
        ("payload_bytes", counts.payload.read_bytes),
        ("dir_nodes", prolly.reads),
        ("dir_bytes", prolly.read_bytes),
        ("file_index", record(INDEX).reads),
        ("delta", record(DELTA).reads),
        ("bytes", bytes),
    ];
    for (key, value) in values {
        m.set(&format!("{prefix}{key}"), value as f64);
    }
    m.set(&format!("{prefix}blocks"), total_reads(counts));
}

/// Record the blocks a snapshot stored, `rows`, by kind. A Prolly node is a
/// change-map node if it is in `change_maps`, and a directory node
/// otherwise; a non-empty raw block that `sealed` held is a rewrite.
fn writes(
    m: &mut Metrics,
    rows: &[Vec<u8>],
    sealed: &dyn Cas,
    change_maps: &HashSet<Cid<Bdasl>>,
) -> Result<()> {
    for key in [
        "payload_blocks",
        "payload_bytes",
        "empty_blocks",
        "rewritten_blocks",
        "rewritten_bytes",
        "dir_nodes",
        "dir_bytes",
        "change_map_nodes",
        "file_index",
        "delta",
        "other",
        "blocks",
        "bytes",
    ] {
        m.set(&format!("write_{key}"), 0.0);
    }
    for bytes in rows {
        let len = bytes.len() as f64;
        m.add("write_blocks", 1.0);
        m.add("write_bytes", len);
        match record_type(bytes) {
            None if bytes.is_empty() => m.add("write_empty_blocks", 1.0),
            None => {
                m.add("write_payload_blocks", 1.0);
                m.add("write_payload_bytes", len);
                let key: Cid = Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, bytes).into();
                if sealed.has(&key)? {
                    m.add("write_rewritten_blocks", 1.0);
                    m.add("write_rewritten_bytes", len);
                }
            }
            Some(kind) if kind.starts_with(PROLLY) => {
                let cid = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, bytes);
                if change_maps.contains(&cid) {
                    m.add("write_change_map_nodes", 1.0);
                } else {
                    m.add("write_dir_nodes", 1.0);
                    m.add("write_dir_bytes", len);
                }
            }
            Some(kind) if kind == INDEX => m.add("write_file_index", 1.0),
            Some(kind) if kind == DELTA => m.add("write_delta", 1.0),
            Some(_) => m.add("write_other", 1.0),
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Numbers and the report.

/// Named numbers of one sample or base.
#[derive(Clone, Default)]
struct Metrics(BTreeMap<String, f64>);

impl Metrics {
    fn set(&mut self, key: &str, value: f64) {
        self.0.insert(key.to_owned(), value);
    }

    fn add(&mut self, key: &str, value: f64) {
        *self.0.entry(key.to_owned()).or_default() += value;
    }

    /// The value of `key`, or NaN if it has none.
    fn get(&self, key: &str) -> f64 {
        self.0.get(key).copied().unwrap_or(f64::NAN)
    }

    fn ms(&mut self, key: &str, duration: Duration) {
        self.set(key, duration.as_secs_f64() * 1e3);
    }

    fn json(&self) -> Json {
        Json::Object(
            self.0
                .iter()
                .map(|(key, &value)| (key.clone(), number(value)))
                .collect(),
        )
    }
}

/// A JSON number: an integer if `value` is one.
fn number(value: f64) -> Json {
    if value.fract() == 0.0 && value.abs() < 9e15 {
        json!(value as i64)
    } else {
        json!((value * 1e4).round() / 1e4)
    }
}

/// The median and the maximum of `values`, ignoring NaN; NaN if none.
fn stats(values: impl Iterator<Item = f64>) -> (f64, f64) {
    let mut values: Vec<f64> = values.filter(|value| !value.is_nan()).collect();
    if values.is_empty() {
        return (f64::NAN, f64::NAN);
    }
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    let median = if values.len() % 2 == 1 {
        values[mid]
    } else {
        (values[mid - 1] + values[mid]) / 2.0
    };
    (median, values[values.len() - 1])
}

/// The samples of one base size, protocol and scenario.
struct Group<'a> {
    n: usize,
    protocol: Protocol,
    scenario: Scenario,
    samples: Vec<&'a Sample>,
}

impl Group<'_> {
    fn stats(&self, key: &str) -> (f64, f64) {
        stats(self.samples.iter().map(|sample| sample.metrics.get(key)))
    }

    fn median(&self, key: &str) -> f64 {
        self.stats(key).0
    }

    fn sum(&self, key: &str) -> f64 {
        self.samples
            .iter()
            .map(|sample| sample.metrics.get(key))
            .sum()
    }

    /// Median and maximum over every write of every sample.
    fn pooled(&self, idle: bool) -> (f64, f64, usize) {
        let all: Vec<f64> = self
            .samples
            .iter()
            .flat_map(|sample| if idle { &sample.idle } else { &sample.beside })
            .copied()
            .collect();
        let (median, max) = stats(all.iter().copied());
        (median, max, all.len())
    }

    /// Median and maximum of `key` as `median / max`.
    fn cell(&self, key: &str, format: fn(f64) -> String) -> String {
        let (median, max) = self.stats(key);
        format!("{} / {}", format(median), format(max))
    }
}

/// A count or a duration in milliseconds, briefly.
fn num(value: f64) -> String {
    if value.is_nan() {
        "-".to_owned()
    } else if value.fract() == 0.0 {
        format!("{}", value as i64)
    } else if value.abs() >= 100.0 {
        format!("{value:.0}")
    } else if value.abs() >= 10.0 {
        format!("{value:.1}")
    } else {
        format!("{value:.2}")
    }
}

/// A byte count, briefly.
fn size(value: f64) -> String {
    const KIB: f64 = 1024.0;
    if value.is_nan() {
        "-".to_owned()
    } else if value < 10.0 * KIB {
        format!("{} B", value as i64)
    } else if value < 10.0 * KIB * KIB {
        format!("{:.1} KiB", value / KIB)
    } else {
        format!("{:.1} MiB", value / KIB / KIB)
    }
}

struct Report<'a> {
    args: &'a Args,
    bases: &'a [Base],
    samples: &'a [Sample],
    elapsed: Duration,
}

impl Report<'_> {
    fn groups(&self) -> Vec<Group<'_>> {
        let mut groups: BTreeMap<(Protocol, Scenario, usize), Vec<&Sample>> = BTreeMap::new();
        for sample in self.samples {
            groups
                .entry((sample.protocol, sample.scenario, sample.n))
                .or_default()
                .push(sample);
        }
        groups
            .into_iter()
            .map(|((protocol, scenario, n), samples)| Group {
                n,
                protocol,
                scenario,
                samples,
            })
            .collect()
    }

    fn render(&self) -> Result<(Json, String)> {
        let groups = self.groups();
        let git = git();
        let (gate, gate_lines) = self.gate(&groups);
        let mut md = String::new();
        self.markdown(&mut md, &groups, &git, &gate_lines)?;
        let summary: Vec<Json> = groups
            .iter()
            .map(|group| {
                let keys: HashSet<&String> = group
                    .samples
                    .iter()
                    .flat_map(|sample| sample.metrics.0.keys())
                    .collect();
                let mut keys: Vec<&String> = keys.into_iter().collect();
                keys.sort();
                let metrics: serde_json::Map<String, Json> = keys
                    .into_iter()
                    .map(|key| {
                        let (median, max) = group.stats(key);
                        (
                            key.clone(),
                            json!({"median": number(median), "max": number(max)}),
                        )
                    })
                    .collect();
                let (beside_median, beside_max, beside) = group.pooled(false);
                let (idle_median, idle_max, idle) = group.pooled(true);
                json!({
                    "n": group.n,
                    "protocol": group.protocol.name(),
                    "scenario": group.scenario.name(),
                    "samples": group.samples.len(),
                    "metrics": metrics,
                    "writes_beside_commit": {"count": beside, "median_ms": number(beside_median), "max_ms": number(beside_max)},
                    "idle_writes": {"count": idle, "median_ms": number(idle_median), "max_ms": number(idle_max)},
                })
            })
            .collect();
        let started = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs())
            .saturating_sub(self.elapsed.as_secs());
        let json = json!({
            "harness": "crates/cas/workspace/examples/incremental.rs",
            "command": self.args.command,
            "git": git,
            "started_unix_s": started,
            "elapsed_s": number(self.elapsed.as_secs_f64()),
            "available_parallelism": thread::available_parallelism().map_or(0, |n| n.get()),
            "config": {
                "sizes": self.args.sizes,
                "samples": self.args.samples,
                "protocols": self.args.protocols.iter().map(|p| p.name()).collect::<Vec<_>>(),
                "scenarios": self.args.scenarios.iter().map(|s| s.name()).collect::<Vec<_>>(),
                "profile": PROFILE.to_string(),
                "files_per_directory": PER_DIR,
                "large_file_bytes": LARGE,
                "write_gap_us": WRITE_GAP.as_micros() as u64,
                "write_bytes": SCRATCH_SIZE,
                "idle_writes": IDLE_WRITES,
                "work_dir": self.args.work_dir.as_ref().map(|dir| dir.display().to_string()),
            },
            "bases": self.bases.iter().map(|base| json!({
                "n": base.n,
                "root": base.root.to_string(),
                "metrics": base.metrics.json(),
            })).collect::<Vec<_>>(),
            "gate": gate,
            "summary": summary,
            "samples": self.samples.iter().map(|sample| sample.record.clone()).collect::<Vec<_>>(),
        });
        Ok((json, md))
    }

    /// The gate's verdicts: as JSON, and as Markdown lines.
    fn gate(&self, groups: &[Group<'_>]) -> (Json, Vec<String>) {
        let mut lines = Vec::new();
        let rewrites: f64 = groups
            .iter()
            .map(|group| group.sum("write_rewritten_blocks"))
            .sum();
        let wrong_payload = self
            .samples
            .iter()
            .filter(|sample| sample.metrics.get("payload_written_ok") != 1.0)
            .count();
        let over_chunk = self
            .samples
            .iter()
            .filter(|sample| sample.metrics.get("payload_written_within_chunk") == 0.0)
            .count();
        lines.push(format!(
            "- Unchanged payload rewritten: {rewrites} blocks over {} snapshots: **{}**.",
            self.samples.len(),
            verdict(rewrites == 0.0)
        ));
        lines.push(format!(
            "- Payload written is exactly the edited file (small) or the chunks the edit touches (large): {} of {} snapshots: **{}**. Edits of one chunk that stored more than one chunk: {over_chunk}.",
            self.samples.len() - wrong_payload,
            self.samples.len(),
            verdict(wrong_payload == 0 && over_chunk == 0)
        ));
        // Reads beyond the old bytes that the new blocks keep: not a gate
        // failure, but work the edit did not need.
        let mut extra = Vec::new();
        for group in groups {
            let over = group
                .samples
                .iter()
                .filter(|sample| sample.metrics.get("payload_read_ok") != 1.0)
                .count();
            if over > 0 && group.protocol == Protocol::Cold {
                extra.push(json!({
                    "scenario": group.scenario.name(),
                    "n": group.n,
                    "snapshots": over,
                    "read_median": number(group.median("read_payload_bytes")),
                    "least_median": number(group.median("expected_payload_read")),
                }));
                lines.push(format!(
                    "- Note: `{}` at N={} read {} of payload where {} suffices ({over} of {} snapshots).",
                    group.scenario.name(),
                    group.n,
                    size(group.median("read_payload_bytes")),
                    size(group.median("expected_payload_read")),
                    group.samples.len()
                ));
            }
        }
        let mut walks = Vec::new();
        let (smallest, largest) = (
            self.args.sizes.iter().min().copied(),
            self.args.sizes.iter().max().copied(),
        );
        if let (Some(smallest), Some(largest)) = (smallest, largest)
            && smallest < largest
        {
            for scenario in &self.args.scenarios {
                let find = |n: usize| {
                    groups.iter().find(|group| {
                        group.protocol == Protocol::Cold
                            && group.scenario == *scenario
                            && group.n == n
                    })
                };
                let (Some(low), Some(high)) = (find(smallest), find(largest)) else {
                    continue;
                };
                let (low_reads, high_reads) =
                    (low.median("read_dir_nodes"), high.median("read_dir_nodes"));
                let ratio = high_reads / low_reads.max(1.0);
                let commit = high.median("commit_ms") / low.median("commit_ms");
                let base_nodes = self
                    .bases
                    .iter()
                    .find(|base| base.n == largest)
                    .map_or(f64::NAN, |base| base.metrics.get("dir_nodes"));
                let pass = high_reads <= (1.5 * low_reads).max(low_reads + 2.0);
                let mut sizes = self.args.sizes.clone();
                sizes.sort_unstable();
                let per_size: Vec<(usize, f64)> = sizes
                    .into_iter()
                    .filter_map(|n| find(n).map(|group| (n, group.median("read_dir_nodes"))))
                    .collect();
                let listed: Vec<String> = per_size
                    .iter()
                    .map(|(n, reads)| format!("{} at N={n}", num(*reads)))
                    .collect();
                lines.push(format!(
                    "- No base walk, `{}` (cold): directory nodes read, median {} (x{:.2}; the largest base has {} directory nodes); commit time x{:.2}: **{}**.",
                    scenario.name(),
                    listed.join(", "),
                    ratio,
                    num(base_nodes),
                    commit,
                    verdict(pass)
                ));
                let medians: serde_json::Map<String, Json> = per_size
                    .iter()
                    .map(|(n, reads)| (n.to_string(), number(*reads)))
                    .collect();
                walks.push(json!({
                    "scenario": scenario.name(),
                    "dir_nodes_read_median": medians,
                    "ratio_largest_to_smallest": number(ratio),
                    "commit_ms_ratio_largest_to_smallest": number(commit),
                    "base_dir_nodes_at_largest": number(base_nodes),
                    "pass": pass,
                }));
            }
        }
        let json = json!({
            "unchanged_payload_rewrites": number(rewrites),
            "snapshots": self.samples.len(),
            "payload_written_not_as_expected": wrong_payload,
            "payload_written_over_one_chunk": over_chunk,
            "payload_read_above_least": extra,
            "no_base_walk": walks,
        });
        (json, lines)
    }

    fn markdown(
        &self,
        md: &mut String,
        groups: &[Group<'_>],
        git: &Json,
        gate: &[String],
    ) -> std::fmt::Result {
        writeln!(md, "# Incremental snapshots on a sealed base\n")?;
        writeln!(md, "- Command: `{}`", self.args.command.join(" "))?;
        writeln!(
            md,
            "- Commit: `{}`{}",
            git["commit"].as_str().unwrap_or("unknown"),
            if git["dirty"].as_bool() == Some(true) {
                " (with uncommitted changes in the working tree)"
            } else {
                ""
            }
        )?;
        writeln!(
            md,
            "- Profile `{PROFILE}`; {} samples per scenario, each editing a different file; `Both`, `Local` snapshots after a warm-up snapshot. Cells are `median / max` over samples.",
            self.args.samples
        )?;
        writeln!(md, "- Elapsed: {:.1} s.\n", self.elapsed.as_secs_f64())?;

        writeln!(md, "## Gate\n")?;
        for line in gate {
            writeln!(md, "{line}")?;
        }
        writeln!(md)?;

        writeln!(md, "## Bases\n")?;
        table(
            md,
            &[
                "N",
                "files",
                "directories",
                "directory nodes",
                "file index nodes",
                "payload blocks",
                "payload",
                "build",
            ],
            self.bases
                .iter()
                .map(|base| {
                    let m = &base.metrics;
                    vec![
                        base.n.to_string(),
                        num(m.get("files")),
                        num(m.get("directories")),
                        num(m.get("dir_nodes")),
                        num(m.get("file_index")),
                        num(m.get("payload_blocks")),
                        size(m.get("payload_bytes")),
                        format!("{} ms", num(m.get("build_ms"))),
                    ]
                })
                .collect(),
        )?;

        writeln!(
            md,
            "## Time (ms)\n\nThe writer pause is `capture`. `commit` builds the tree and both overlays, syncs the block store and records the receipt. Writes beside the commit: 4 KiB every 100 µs from another thread, pooled over samples (count, median / max).\n"
        )?;
        table(
            md,
            &[
                "protocol",
                "scenario",
                "N",
                "edit",
                "writer pause",
                "commit",
                "writes beside commit",
                "idle writes",
            ],
            groups
                .iter()
                .map(|group| {
                    let (beside_median, beside_max, beside) = group.pooled(false);
                    let (idle_median, idle_max, _) = group.pooled(true);
                    vec![
                        group.protocol.name().to_owned(),
                        group.scenario.name().to_owned(),
                        group.n.to_string(),
                        group.cell("edit_ms", num),
                        group.cell("capture_ms", num),
                        group.cell("commit_ms", num),
                        format!("{beside}: {} / {}", num(beside_median), num(beside_max)),
                        format!("{} / {}", num(idle_median), num(idle_max)),
                    ]
                })
                .collect(),
        )?;

        writeln!(
            md,
            "## Blocks per snapshot\n\nReads are blocks that existed before the snapshot (cold: all of them; warm: those not in the node cache or the local store). Writes are new rows of the local block store. Directory nodes and change-map nodes are Prolly nodes; the empty file's block, stored by every build, is not counted as payload. Index and delta columns are medians.\n"
        )?;
        table(
            md,
            &[
                "protocol",
                "scenario",
                "N",
                "payload read",
                "payload written",
                "dir nodes read",
                "dir nodes written",
                "change-map nodes written",
                "index nodes read / written",
                "delta records written",
                "blocks read",
                "blocks written",
                "unchanged payload rewritten",
            ],
            groups
                .iter()
                .map(|group| {
                    vec![
                        group.protocol.name().to_owned(),
                        group.scenario.name().to_owned(),
                        group.n.to_string(),
                        group.cell("read_payload_bytes", size),
                        group.cell("write_payload_bytes", size),
                        group.cell("read_dir_nodes", num),
                        group.cell("write_dir_nodes", num),
                        group.cell("write_change_map_nodes", num),
                        format!(
                            "{} / {}",
                            num(group.median("read_file_index")),
                            num(group.median("write_file_index"))
                        ),
                        num(group.median("write_delta")),
                        group.cell("read_blocks", num),
                        group.cell("write_blocks", num),
                        num(group.sum("write_rewritten_blocks")),
                    ]
                })
                .collect(),
        )?;

        writeln!(
            md,
            "## Overlays alone (cold cache)\n\nEach overlay's traversal run again on its own, counting every directory node it reads. The origin overlay holds every edit since the origin: the warm-up, the scratch file and the earlier samples.\n"
        )?;
        table(
            md,
            &[
                "protocol",
                "scenario",
                "N",
                "origin edits",
                "origin dir nodes read",
                "previous edits",
                "previous dir nodes read",
            ],
            groups
                .iter()
                .filter(|group| group.protocol == Protocol::Cold)
                .map(|group| {
                    vec![
                        group.protocol.name().to_owned(),
                        group.scenario.name().to_owned(),
                        group.n.to_string(),
                        group.cell("origin_edits", num),
                        group.cell("origin_traverse_dir_nodes", num),
                        group.cell("previous_edits", num),
                        group.cell("previous_traverse_dir_nodes", num),
                    ]
                })
                .collect(),
        )?;
        Ok(())
    }
}

fn verdict(pass: bool) -> &'static str {
    if pass { "PASS" } else { "FAIL" }
}

/// A Markdown table.
fn table(md: &mut String, header: &[&str], rows: Vec<Vec<String>>) -> std::fmt::Result {
    writeln!(md, "| {} |", header.join(" | "))?;
    writeln!(md, "|{}|", vec![" --- "; header.len()].join("|"))?;
    for row in rows {
        writeln!(md, "| {} |", row.join(" | "))?;
    }
    writeln!(md)
}

/// The commit this example was built from, and whether the working tree
/// had uncommitted changes to tracked files when it ran.
fn git() -> Json {
    let dir = env!("CARGO_MANIFEST_DIR");
    let output = |args: &[&str]| {
        Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    let commit = output(&["rev-parse", "HEAD"]);
    let status = output(&["status", "--porcelain", "--untracked-files=no"]);
    json!({
        "commit": commit,
        "dirty": status.as_ref().map(|status| !status.is_empty()),
        "changed": status.map(|status| status.lines().map(str::to_owned).collect::<Vec<_>>()),
    })
}
