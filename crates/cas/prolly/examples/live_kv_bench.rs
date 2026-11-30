//! Benchmark historical reads, compaction, and promotion of Prolly snapshots.
use std::{
    collections::BTreeMap,
    env, fs,
    fs::{File, OpenOptions},
    hint::black_box,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::Instant,
};

use covalence_cas_prolly::live::{LiveKv, Mutation, PromotionTarget};
use covalence_cas_sqlite::SqliteCas;
use covalence_cas_trait::Cas;
use covalence_lib_cid::Blake3;
use covalence_lib_data::Bytes;
use covalence_lib_error::BoxError;
use covalence_lib_sqlite::Connection;
use serde_json::{Value, json};

const KEYS: u32 = 4096;
const COMMITS: u32 = 384;
const QUERIES: u32 = 200;
const AGES: [usize; 4] = [1, 32, 128, 256];

fn key(index: u32) -> Bytes {
    Bytes::copy_from_slice(&index.to_be_bytes())
}

fn value(index: u32, version: u32) -> Bytes {
    let id = [index.to_le_bytes(), version.to_le_bytes()].concat();
    let digest = Blake3::of(&id);
    let mut result = Vec::with_capacity(128);
    for part in 0..4_u8 {
        result.extend(Blake3::of(&[digest.digest().as_slice(), &[part]].concat()).digest());
    }
    result.into()
}

fn mix(mut n: u32) -> u32 {
    n ^= n >> 16;
    n = n.wrapping_mul(0x7feb352d);
    n ^= n >> 15;
    n = n.wrapping_mul(0x846ca68b);
    n ^ (n >> 16)
}

struct Commit {
    parent: usize,
    edits: Vec<Mutation>,
    branch: bool,
}

struct Fixture {
    commits: Vec<Commit>,
    main: Vec<usize>,
    forks: Vec<usize>,
}

impl Fixture {
    fn new() -> Self {
        let mut commits = vec![Commit {
            parent: 0,
            edits: (0..KEYS)
                .map(|i| Mutation::Put(key(i), value(i, 0)))
                .collect(),
            branch: false,
        }];
        let mut main = vec![0];
        let mut forks = Vec::new();
        for version in 1..=COMMITS {
            let branch = version % 8 == 0;
            let hash = mix(version);
            let age = 3 + (hash as usize % 30);
            let parent = if branch {
                main[main.len().saturating_sub(1 + age)]
            } else {
                *main.last().unwrap()
            };
            // Four hot ranges get most point mutations. The rest span all keys.
            let at = if version % 5 < 4 {
                (hash % 4) * 1024 + (hash >> 8) % 96
            } else {
                hash % (KEYS - 16)
            };
            let edits = if version % 6 == 0 {
                (0..8)
                    .map(|i| Mutation::Put(key(at + i), value(at + i, version)))
                    .chain((8..10).map(|i| Mutation::Delete(key(at + i))))
                    .collect()
            } else if version % 11 == 0 {
                vec![Mutation::Delete(key(at))]
            } else {
                vec![Mutation::Put(key(at), value(at, version))]
            };
            (if branch { &mut forks } else { &mut main }).push(version as usize);
            commits.push(Commit {
                parent,
                edits,
                branch,
            });
        }
        Self {
            commits,
            main,
            forks,
        }
    }

    fn head(&self) -> usize {
        *self.main.last().unwrap()
    }

    fn age(&self, age: usize) -> usize {
        self.main[self.main.len() - 1 - age]
    }

    fn expected(&self, mut version: usize, key: &[u8]) -> Option<&Bytes> {
        while version > 0 {
            let commit = &self.commits[version];
            for edit in &commit.edits {
                match edit {
                    Mutation::Put(k, v) if &k[..] == key => return Some(v),
                    Mutation::Delete(k) if &k[..] == key => return None,
                    _ => (),
                }
            }
            version = commit.parent;
        }
        let index = u32::from_be_bytes(key.try_into().unwrap()) as usize;
        let Mutation::Put(_, value) = &self.commits[0].edits[index] else {
            unreachable!()
        };
        Some(value)
    }

    fn logical_update_bytes(&self) -> usize {
        self.commits[1..]
            .iter()
            .flat_map(|c| &c.edits)
            .map(|edit| match edit {
                Mutation::Put(key, value) => key.len() + value.len(),
                Mutation::Delete(key) => key.len(),
            })
            .sum()
    }
}

#[derive(Clone, Copy)]
struct LogPin {
    offset: u64,
    end: u64,
}

struct OpLog {
    head: Option<LogPin>,
    map: BTreeMap<Bytes, Bytes>,
    file: File,
}

impl OpLog {
    fn open(path: &Path) -> Result<Self, BoxError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        Ok(Self {
            head: None,
            map: BTreeMap::new(),
            file,
        })
    }

    fn apply(
        &mut self,
        parent: Option<LogPin>,
        edits: &[Mutation],
        branch: bool,
    ) -> Result<LogPin, BoxError> {
        let mut frame = Vec::new();
        for edit in edits {
            let (key, value) = match edit {
                Mutation::Put(key, value) => (key, Some(value)),
                Mutation::Delete(key) => (key, None),
            };
            frame.extend(u32::try_from(key.len())?.to_le_bytes());
            frame.extend(value.map_or(u32::MAX, |v| v.len() as u32).to_le_bytes());
            frame.extend(&key[..]);
            if let Some(value) = value {
                frame.extend(&value[..]);
            }
        }
        let offset = self.file.seek(SeekFrom::End(0))?;
        let mut encoded = Vec::with_capacity(16 + frame.len());
        encoded.extend(parent.map_or(u64::MAX, |pin| pin.offset).to_le_bytes());
        encoded.extend((frame.len() as u64).to_le_bytes());
        encoded.extend(frame);
        self.file.write_all(&encoded)?;
        self.file.sync_data()?;
        let pin = LogPin {
            offset,
            end: offset + encoded.len() as u64,
        };
        if !branch {
            for edit in edits {
                match edit {
                    Mutation::Put(key, value) => {
                        self.map.insert(key.clone(), value.clone());
                    }
                    Mutation::Delete(key) => {
                        self.map.remove(key);
                    }
                }
            }
            self.head = Some(pin);
        }
        Ok(pin)
    }

    fn snapshot(&self) -> LogPin {
        self.head.expect("initialized")
    }

    fn get_at(&mut self, pin: LogPin, key: &[u8]) -> Result<Option<Bytes>, BoxError> {
        let mut at = pin.offset;
        let mut frame = Vec::new();
        while at != u64::MAX {
            self.file.seek(SeekFrom::Start(at))?;
            let mut header = [0; 16];
            self.file.read_exact(&mut header)?;
            at = u64::from_le_bytes(header[..8].try_into()?);
            let length = usize::try_from(u64::from_le_bytes(header[8..].try_into()?))?;
            frame.resize(length, 0);
            self.file.read_exact(&mut frame)?;
            let mut entries = frame.as_slice();
            while !entries.is_empty() {
                let key_len = u32::from_le_bytes(entries[..4].try_into()?) as usize;
                let value_len = u32::from_le_bytes(entries[4..8].try_into()?);
                let (name, rest) = entries[8..].split_at(key_len);
                let (value, next) = rest.split_at(if value_len == u32::MAX {
                    0
                } else {
                    value_len as usize
                });
                if name == key {
                    return Ok((value_len != u32::MAX).then(|| Bytes::copy_from_slice(value)));
                }
                entries = next;
            }
        }
        Ok(None)
    }
}

fn ns(start: Instant) -> u64 {
    start.elapsed().as_nanos() as u64
}

fn proc_value(path: &str, label: &str) -> Result<u64, BoxError> {
    let text = fs::read_to_string(path)?;
    let value = text
        .lines()
        .find_map(|line| line.strip_prefix(label))
        .and_then(|value| value.split_whitespace().next())
        .ok_or("missing /proc counter")?;
    Ok(value.parse()?)
}

fn io_written() -> Result<u64, BoxError> {
    proc_value("/proc/self/io", "write_bytes:")
}

fn rss() -> Result<Value, BoxError> {
    Ok(json!({
        "rss_bytes": proc_value("/proc/self/status", "VmRSS:")? * 1024,
        "peak_rss_bytes": proc_value("/proc/self/status", "VmHWM:")? * 1024,
    }))
}

fn sample_history(
    fixture: &Fixture,
    mut get: impl FnMut(usize, &[u8]) -> Result<Option<Bytes>, BoxError>,
) -> Result<Value, BoxError> {
    let mut data = BTreeMap::new();
    let mut results = Vec::new();
    for age in AGES.map(Some).into_iter().chain([None]) {
        let mut times = Vec::new();
        for i in 0..QUERIES {
            let random = mix(i ^ 0xa8201);
            let version = age.map_or_else(
                || fixture.forks[i as usize % fixture.forks.len()],
                |age| fixture.age(age),
            );
            let index = if i % 3 == 0 {
                (random % 4) * 1024 + (random >> 8) % 96
            } else {
                random % KEYS
            };
            let key = key(index);
            let start = Instant::now();
            let observed = get(version, &key)?;
            times.push(ns(start));
            assert_eq!(
                observed.as_ref(),
                fixture.expected(version, &key),
                "version {version}, key {index}"
            );
            results.push(u8::from(observed.is_some()));
            if let Some(value) = observed {
                results.extend(&value[..]);
            }
        }
        let name = age.map_or_else(|| "forks".into(), |age| format!("age_{age}"));
        data.insert(name, times);
    }
    Ok(json!({"lookup_ns": data, "result_digest": Blake3::of(&results).to_string()}))
}

fn log_run(fixture: &Fixture, dir: &Path) -> Result<Value, BoxError> {
    let path = dir.join("operations.log");
    let mut log = OpLog::open(&path)?;
    let first = log.apply(None, &fixture.commits[0].edits, false)?;
    let mut pins = vec![first];
    let mut write = Vec::new();
    let mut snapshot = Vec::new();
    let io_start = io_written()?;
    for commit in &fixture.commits[1..] {
        let start = Instant::now();
        let pin = log.apply(Some(pins[commit.parent]), &commit.edits, commit.branch)?;
        write.push(ns(start));
        if !commit.branch {
            let start = Instant::now();
            black_box(log.snapshot());
            snapshot.push(ns(start));
        }
        pins.push(pin);
    }
    let device_write_bytes = io_written()? - io_start;
    let memory = rss()?;
    let head = pins[fixture.head()];
    let earlier = pins[fixture.age(32)];
    let full_state_bytes: usize = 16
        + log
            .map
            .iter()
            .map(|(k, v)| 8 + k.len() + v.len())
            .sum::<usize>();
    let bytes = fs::metadata(path)?.len();
    let history = sample_history(fixture, |version, key| log.get_at(pins[version], key))?;
    Ok(json!({
        "write_ns": write, "snapshot_ns": snapshot,
        "record_bytes_written": bytes - first.end,
        "kernel_write_bytes": device_write_bytes,
        "memory": memory, "persistent_bytes": bytes, "history": history,
        "transfer": {
            "incremental_log_bytes": head.end - earlier.end,
            "full_log_bytes": head.end,
            "full_state_bytes": full_state_bytes,
        },
    }))
}

struct Target {
    cas: SqliteCas,
    db: Connection,
}

impl Target {
    fn open(path: &Path) -> Result<Self, BoxError> {
        let cas = SqliteCas::open(path)?;
        let db = Connection::open(path)?;
        db.execute_batch("PRAGMA synchronous = FULL")?;
        Ok(Self { cas, db })
    }
}

impl PromotionTarget for Target {
    fn cas(&self) -> &dyn Cas {
        &self.cas
    }

    fn persist(&self) -> Result<(), covalence_cas_trait::Error> {
        checkpoint(&self.db, "PRAGMA wal_checkpoint(FULL)")
            .map_err(|source| covalence_cas_trait::Error::Backend { source })
    }
}

fn checkpoint(db: &Connection, query: &str) -> Result<(), BoxError> {
    let busy: i64 = db.query_one_with(query, (), |row| row.column(0))?;
    if busy != 0 {
        return Err("checkpoint stayed busy".into());
    }
    Ok(())
}

fn file_bytes(path: &Path) -> Result<u64, BoxError> {
    checkpoint(&Connection::open(path)?, "PRAGMA wal_checkpoint(TRUNCATE)")?;
    Ok(fs::metadata(path)?.len())
}

fn read_delta(after: [u64; 17], before: [u64; 17]) -> Vec<u64> {
    after
        .into_iter()
        .zip(before)
        .map(|(after, before)| after - before)
        .collect()
}

fn prolly_run(fixture: &Fixture, dir: &Path, depth: Option<u8>) -> Result<Value, BoxError> {
    let path = dir.join("live.sqlite");
    let kv = match depth {
        Some(depth) => LiveKv::open(&path, depth)?,
        None => LiveKv::memory()?,
    };
    kv.apply(fixture.commits[0].edits.clone())?;
    let seeded = kv.pack_stats()?;
    let mut pins = vec![kv.snapshot()];
    let mut write = Vec::new();
    let mut snapshot = Vec::new();
    let io_start = io_written()?;
    for commit in &fixture.commits[1..] {
        let edits = commit.edits.clone();
        let pin = if commit.branch {
            let start = Instant::now();
            let pin = kv.fork(&pins[commit.parent], edits)?;
            write.push(ns(start));
            pin
        } else {
            let start = Instant::now();
            kv.apply(edits)?;
            write.push(ns(start));
            let start = Instant::now();
            let pin = kv.snapshot();
            snapshot.push(ns(start));
            pin
        };
        pins.push(pin);
    }
    let device_write_bytes = io_written()? - io_start;
    let memory = rss()?;
    let record_bytes_written = kv
        .pack_stats()?
        .zip(seeded)
        .map(|(current, seed)| current.inserted_record_bytes - seed.inserted_record_bytes);
    let collected = kv.gc()?;
    let historical = || {
        sample_history(fixture, |version, key| {
            Ok(kv.get_at(pins[version].root(), key)?)
        })
    };
    let stats = kv.pack_stats()?;
    let history = historical()?;
    let (persistent_bytes, compaction, traversed) = if let Some(stats) = &stats {
        let read_after = kv.pack_stats()?.unwrap().reads_by_depth;
        let traversed = read_delta(read_after, stats.reads_by_depth);
        let persistent_bytes = file_bytes(&path)?;
        let start = Instant::now();
        let moved = kv.compact()?.unwrap();
        let elapsed_ns = ns(start);
        let compacted_bytes = file_bytes(&path)?;
        let after_stats = kv.pack_stats()?.unwrap();
        let after_history = historical()?;
        let after_traversed = read_delta(
            kv.pack_stats()?.unwrap().reads_by_depth,
            after_stats.reads_by_depth,
        );
        assert_eq!(history["result_digest"], after_history["result_digest"]);
        assert_eq!(traversed, after_traversed);
        (
            persistent_bytes,
            json!({
                "elapsed_ns": elapsed_ns, "persistent_bytes": compacted_bytes,
                "retained_record_bytes": after_stats.record_bytes,
                "moved_blocks": moved.moved_blocks, "moved_bases": moved.moved_bases,
                "old_root_page": moved.old_root_page, "new_root_page": moved.new_root_page,
                "traversed_nodes_by_depth": after_traversed, "history": after_history,
            }),
            json!(traversed),
        )
    } else {
        (0, Value::Null, Value::Null)
    };
    let prior = Target::open(&dir.join("remote-incremental.sqlite"))?;
    let initial = kv.promote(pins[fixture.age(32)].root(), &prior)?;
    let incremental = kv.promote(pins[fixture.head()].root(), &prior)?;
    let full = kv.promote(
        pins[fixture.head()].root(),
        &Target::open(&dir.join("remote-full.sqlite"))?,
    )?;
    assert_eq!(incremental.closure_digest, full.closure_digest);
    assert_eq!(
        incremental.already_present + incremental.uploaded_blocks,
        full.uploaded_blocks
    );
    Ok(json!({
        "root": pins[fixture.head()].root().to_string(),
        "write_ns": write, "snapshot_ns": snapshot,
        "record_bytes_written": record_bytes_written, "kernel_write_bytes": device_write_bytes,
        "memory": memory, "persistent_bytes": persistent_bytes, "history": history,
        "retained_blocks": stats.as_ref().map(|s| s.blocks),
        "retained_record_bytes": stats.as_ref().map(|s| s.record_bytes),
        "collected_blocks": collected, "traversed_nodes_by_depth": traversed,
        "compaction": compaction,
        "transfer": {
            "incremental_blocks": incremental.uploaded_blocks,
            "incremental_bytes": incremental.uploaded_bytes,
            "already_present_blocks": incremental.already_present,
            "full_closure_blocks": full.uploaded_blocks,
            "full_closure_bytes": full.uploaded_bytes,
            "prior_closure_bytes": initial.uploaded_bytes,
            "closure_digest": full.closure_digest.to_string(),
        }
    }))
}

fn main() -> Result<(), BoxError> {
    let mut args = env::args_os().skip(1);
    let mode = args
        .next()
        .ok_or("usage: live_kv_bench MODE EMPTY_DIRECTORY")?;
    let dir = PathBuf::from(args.next().ok_or("missing work directory")?);
    if args.next().is_some() || fs::read_dir(&dir)?.next().is_some() {
        return Err("expected one empty work directory".into());
    }
    let mode = mode.to_str().ok_or("non-UTF8 mode")?;
    let fixture = Fixture::new();
    let run = match mode {
        "log" => log_run(&fixture, &dir)?,
        "memory" => prolly_run(&fixture, &dir, None)?,
        _ => prolly_run(&fixture, &dir, Some(mode.parse()?))?,
    };
    println!(
        "{}",
        serde_json::to_string(&json!({
            "classification": "MEASURED",
            "mode": mode, "initial_keys": KEYS, "value_bytes": 128, "commits": COMMITS,
            "branch_commits": fixture.forks.len(),
            "range_commits": COMMITS / 6,
            "logical_update_bytes": fixture.logical_update_bytes(),
            "queries_per_group": QUERIES, "run": run,
        }))?
    );
    Ok(())
}
