use std::{
    env, fs, io,
    path::{Path, PathBuf},
    sync::Barrier,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use covalence_lib_cid::{Blake3, Sha256};
use covalence_lib_data::Bytes;
use serde_json::json;

use crate::{segment::Segment, sqlite::Sqlite};

enum Store {
    Sqlite(Sqlite),
    Segment(Segment),
}

#[derive(Clone, Copy, Default)]
pub(super) struct Timing {
    pub(super) reader_wait_ns: u128,
    pub(super) writer_wait_ns: u128,
    pub(super) commit_ns: Option<u128>,
    pub(super) sync_ns: Option<u128>,
}

impl Store {
    fn open(arm: &str, path: &Path) -> Result<Self> {
        Ok(match arm {
            "segment-full" => Self::Segment(Segment::open(path)?),
            "sqlite-full-retain" | "sqlite-full" | "sqlite-normal" | "sqlite-normal-retain" => {
                Self::Sqlite(Sqlite::open(
                    path,
                    arm.contains("-full"),
                    arm.ends_with("-retain"),
                )?)
            }
            _ => anyhow::bail!("unknown arm: {arm}"),
        })
    }

    fn operation(
        &self,
        op: &str,
        keys: &[Blake3],
        bodies: &[Bytes],
        present: usize,
    ) -> Result<Timing> {
        match self {
            Self::Sqlite(store) => match op {
                "put" => store.put(keys, bodies),
                "get" => store.read(keys, bodies, present, true),
                "exists" => store.read(keys, bodies, present, false),
                _ => unreachable!(),
            },
            Self::Segment(store) => {
                let mut timing = Timing::default();
                match op {
                    "put" => {
                        let (got, t) = store.put(bodies)?;
                        ensure!(got == keys, "segment returned a different key");
                        timing.writer_wait_ns = t.wait_ns;
                        timing.sync_ns = t.sync_ns;
                    }
                    "get" if keys.len() == 1 => ensure!(
                        store.get(keys[0])?.as_ref() == bodies.first(),
                        "segment returned different bytes"
                    ),
                    "get" => ensure!(
                        store
                            .get_many(keys)?
                            .iter()
                            .zip(bodies)
                            .all(|(got, body)| got.as_ref() == Some(body)),
                        "segment returned a different batch"
                    ),
                    "exists" => ensure!(
                        store.missing(keys) == keys[present..],
                        "segment returned an unexpected presence result"
                    ),
                    _ => unreachable!(),
                }
                Ok(timing)
            }
        }
    }
}

// Same SplitMix64 fixture as the pinned W9 native and REAPI drivers.
fn payload(size: usize, seed: u64, i: usize) -> Bytes {
    let mut state = seed ^ ((i as u64 + 1).wrapping_mul(0xd1342543de82ef95));
    let mut bytes = vec![0; size];
    for chunk in bytes.chunks_mut(8) {
        state = state.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        chunk.copy_from_slice(&(z ^ (z >> 31)).to_le_bytes()[..chunk.len()]);
    }
    bytes.into()
}

struct Shape {
    size: usize,
    seed: u64,
    n: usize,
    workers: usize,
    present: usize,
    batch: usize,
    passes: usize,
    rate: u64,
}

fn size(path: impl AsRef<Path>) -> u64 {
    fs::metadata(path).map_or(0, |v| v.len())
}

fn files(path: &Path) -> (u64, u64) {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    (size(path), size(PathBuf::from(wal)))
}

fn workload(store: &Store, op: &str, s: &Shape) -> serde_json::Value {
    let mut bodies = Vec::new();
    let keys: Vec<_> = (0..s.n)
        .map(|i| {
            let bytes = payload(s.size, s.seed, i);
            let key = Blake3::of(&bytes);
            if op != "exists" {
                bodies.push(bytes);
            }
            key
        })
        .collect();
    let ready = Barrier::new(s.workers + 1);
    let origin = std::sync::OnceLock::new();
    let batches = s.n.div_ceil(s.batch);
    let count = batches * s.passes;
    let (wall, rows) = thread::scope(|scope| {
        let workers: Vec<_> = (0..s.workers)
            .map(|w| {
                let (keys, bodies, ready, origin) = (&keys, &bodies, &ready, &origin);
                scope.spawn(move || {
                    let mut rows = Vec::with_capacity(count.div_ceil(s.workers));
                    ready.wait();
                    let &start: &Instant = origin.wait();
                    for j in (w..count).step_by(s.workers) {
                        let scheduled = (s.rate != 0).then(|| {
                            start + Duration::from_nanos(j as u64 * 1_000_000_000 / s.rate)
                        });
                        if let Some(t) = scheduled {
                            let delay = t.saturating_duration_since(Instant::now());
                            if !delay.is_zero() {
                                thread::sleep(delay);
                            }
                        }
                        let i = (j % batches) * s.batch;
                        let end = (i + s.batch).min(s.n);
                        let bodies = if op == "exists" { &[] } else { &bodies[i..end] };
                        let at = Instant::now();
                        let response = store.operation(
                            op,
                            &keys[i..end],
                            bodies,
                            s.present.saturating_sub(i).min(end - i),
                        );
                        let done = Instant::now();
                        rows.push((
                            j,
                            (done - scheduled.unwrap_or(at)).as_nanos(),
                            (at - scheduled.unwrap_or(at)).as_nanos(),
                            (done - start).as_nanos(),
                            response,
                        ));
                    }
                    rows
                })
            })
            .collect();
        let start = Instant::now();
        origin.set(start).unwrap();
        ready.wait();
        let mut rows: Vec<_> = workers
            .into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect();
        let wall = start.elapsed();
        rows.sort_unstable_by_key(|r| r.0);
        (wall, rows)
    });
    let ns: Vec<_> = rows.iter().map(|r| r.1).collect();
    let enqueue_ns: Vec<_> = rows.iter().map(|r| r.2).collect();
    let first_sha: String = Sha256::of(&payload(s.size, s.seed, 0))
        .digest()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let mut waits = Vec::new();
    let mut commit = Vec::new();
    let mut sync = Vec::new();
    let mut errors = Vec::new();
    for (j, _, _, _, response) in &rows {
        match response {
            Ok(t) => {
                waits.push(if op == "put" {
                    t.writer_wait_ns
                } else {
                    t.reader_wait_ns
                });
                commit.extend(t.commit_ns);
                sync.extend(t.sync_ns);
            }
            Err(err) => errors.push(json!([j, format!("{err:#}")])),
        }
    }
    json!({"wall_ns":wall.as_nanos(), "last_completion_ns":rows.iter().map(|r| r.3).max(),
        "ns":ns, "errors":errors, "wait_ns":waits, "commit_ns":commit, "sync_ns":sync,
        "enqueue_ns":enqueue_ns, "offered_rpcs_per_s":s.rate,
        "extra":{"sha256_first_payload":first_sha}})
}

pub(super) fn run() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    let [arm, op, path, rest @ ..] = args.as_slice() else {
        anyhow::bail!(
            "sqlite-append-log ARM put|get|exists PATH SIZE SEED N WORKERS PRESENT BATCH PASSES RATE [hold]"
        );
    };
    let path = Path::new(path);
    let before = files(path);
    let at = Instant::now();
    let store = Store::open(arm, path)?;
    let open_ns = at.elapsed().as_nanos();
    let [
        size,
        seed,
        n,
        workers,
        present,
        batch,
        passes,
        rate,
        hold @ ..,
    ] = rest
    else {
        anyhow::bail!("expected workload dimensions");
    };
    let shape = Shape {
        size: size.parse()?,
        seed: seed.parse()?,
        n: n.parse()?,
        workers: workers.parse()?,
        present: present.parse()?,
        batch: batch.parse()?,
        passes: passes.parse()?,
        rate: rate.parse()?,
    };
    ensure!(
        shape.n > 0
            && shape.workers > 0
            && shape.batch > 0
            && shape.passes > 0
            && shape.present <= shape.n
    );
    ensure!(matches!(op.as_str(), "put" | "get" | "exists"));
    let mut row = workload(&store, op, &shape);
    row["open_ns"] = json!(open_ns);
    row["before_bytes"] = json!(before);
    row["pending_bytes"] = json!(files(path));
    if let Store::Sqlite(db) = &store
        && op == "put"
        && hold.is_empty()
    {
        let at = Instant::now();
        db.checkpoint()?;
        row["checkpoint_ns"] = json!(at.elapsed().as_nanos());
        row["checkpointed_bytes"] = json!(files(path));
    }
    println!("{row}");
    if !hold.is_empty() {
        // Process fixture can stop us after all reported operations, but before
        // shutdown/close performs any automatic WAL checkpoint.
        let mut release = String::new();
        io::stdin().read_line(&mut release)?;
    }
    drop(store);
    Ok(())
}
