//! Local test runner for checked reads and offline copies.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use covalence_cas_checked::offline::{Archive, SourceInventory, Unreachable, copy};
use covalence_cas_checked::{
    Error, Evidence, Legacy, Operation, Prefetch, Provider, Query, Scope, View, WalkLimits,
};
use covalence_cas_sqlite::SqliteCas;
use covalence_cas_vfs::closure;
use covalence_lib_cid::{Blake3, Cid, Fact, Format, Multicodec};
use covalence_lib_error::BoxError;
use covalence_lib_sqlite::{Connection, rusqlite::OpenFlags};
use serde_json::{Value, json};

const MAX_BLOCK: usize = 64 * 1024 * 1024;
const COPY: WalkLimits = WalkLimits {
    blocks: 1_000_000,
    bytes: 2_000_000_000,
    depth: 64,
    references: 2_000_000,
};
const PREFETCH: WalkLimits = WalkLimits {
    blocks: 32,
    bytes: 16 * 1024 * 1024,
    depth: 4,
    references: 64,
};

fn children(fact: &Fact, visit: &mut dyn FnMut(Cid) -> Result<(), Error>) -> Result<(), Error> {
    for cid in closure::links(fact.claim().cast()?, fact.bytes()).map_err(|_| Error::Corrupt)? {
        visit(cid.into())?;
    }
    Ok(())
}

#[derive(Default)]
struct Counters {
    calls: usize,
    bytes: usize,
    prefetching: bool,
    prefetched: HashMap<Cid, usize>,
}

struct Metered {
    provider: Legacy,
    delay: Duration,
    counters: Mutex<Counters>,
}

impl Provider for Metered {
    fn read(&self, query: &Query<'_>) -> Result<Option<Evidence>, Error> {
        query.authorize_for(Operation::Read)?;
        if !self.delay.is_zero() {
            std::thread::sleep(self.delay);
        }
        let reply = self.provider.read(query)?;
        let mut stats = self.counters.lock().unwrap();
        stats.calls += 1;
        // The measured origin is the local legacy adapter, which returns unchecked bytes.
        if let Some(Evidence::Unchecked(bytes)) = &reply {
            let len = bytes.0.len();
            stats.bytes += len;
            if stats.prefetching {
                stats.prefetched.insert(query.key(), len);
            }
        }
        Ok(reply)
    }
}

fn view(provider: Arc<dyn Provider>) -> View {
    View::new(
        Scope::new(
            "local-bench".into(),
            "controls".into(),
            "v1".into(),
            1,
            Instant::now() + Duration::from_secs(600),
        ),
        Arc::new(|_: &Scope, _, _: &Cid| Ok(())),
        provider,
    )
}

fn ids(value: &Value) -> Result<Vec<Cid>, BoxError> {
    value
        .as_array()
        .ok_or("expected CID array")?
        .iter()
        .map(|v| Ok(v.as_str().ok_or("expected CID string")?.parse()?))
        .collect()
}

// The fixtures hold exclusively owned, quiescent SqliteCas files. The store
// keeps one blob per BLAKE3 digest, with no persisted codec. Use a raw BLAKE3
// CID as the physical inventory identity, not as the archive's logical key.
fn blob_identity(key: Cid) -> Option<Cid> {
    key.raw_blake3().map(Into::into)
}

fn blob_inventory(path: &str) -> Result<BTreeMap<Cid, usize>, BoxError> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut statement = db.prepare(
        "SELECT b.blobid, h.digest, CASE WHEN b.storage = '' AND typeof(b.data) = 'blob'
             THEN octet_length(b.data) END
         FROM blobs b LEFT JOIN hashes h ON h.blobid = b.blobid AND h.hashfn = ?1
         ORDER BY b.blobid",
    )?;
    let mut rows = statement.query([Multicodec::BLAKE3.0 as i64])?;
    let mut previous = None;
    let mut inventory = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let blobid: i64 = row.get(0)?;
        let digest: Vec<u8> = row.get(1)?;
        let len = usize::try_from(row.get::<_, i64>(2)?)?;
        let key = Blake3::new(Format::BLAKE3, &digest)?.into();
        if previous == Some(blobid) || inventory.insert(key, len).is_some() {
            return Err("duplicate physical identity in origin inventory".into());
        }
        previous = Some(blobid);
    }
    Ok(inventory)
}

fn omission_json(report: &Unreachable) -> Value {
    json!({"status": "not copied", "blocks": report.cids.len(), "bytes": report.bytes,
        "cids": report.cids.iter().map(ToString::to_string).collect::<Vec<_>>()})
}

fn quantiles(values: &[u128]) -> Value {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let at = |p: usize| sorted.get((sorted.len() * p).div_ceil(100).saturating_sub(1));
    json!({"count": values.len(), "first": values.first(), "p50": at(50), "p95": at(95), "p99": at(99)})
}

fn trace(
    origin: Arc<Metered>,
    input: &Value,
    mode: &str,
    path: &Path,
    cap: u64,
) -> Result<Value, BoxError> {
    let client = view(origin.clone());
    let client = if cap == 0 {
        client
    } else {
        client.with_disk_cache(path, cap)?
    };
    let policy = match mode {
        "closure" => Prefetch::Closure,
        "hinted" => Prefetch::Hinted,
        "none" => Prefetch::None,
        _ => return Err("unknown prefetch mode".into()),
    };
    let (mut prefetch_calls, mut prefetch_bytes, mut used, mut hits) = (0, 0, 0, 0);
    let mut latencies = Vec::new();
    let mut group_latencies = Vec::new();
    let mut first_result = None;
    let mut demand_bytes = 0;
    let before = Instant::now();
    for group in input["trace"].as_array().ok_or("expected trace")? {
        let started = Instant::now();
        let keys = if policy == Prefetch::Closure {
            ids(&group["roots"])?
        } else {
            ids(&group["hints"])?
        };
        let (calls, bytes) = {
            let mut stats = origin.counters.lock().unwrap();
            stats.prefetching = true;
            (stats.calls, stats.bytes)
        };
        client.prefetch(policy, &keys, PREFETCH, children, || true)?;
        {
            let mut stats = origin.counters.lock().unwrap();
            stats.prefetching = false;
            prefetch_calls += stats.calls - calls;
            prefetch_bytes += stats.bytes - bytes;
        }
        for key in ids(&group["demand"])? {
            let calls = origin.counters.lock().unwrap().calls;
            let t = Instant::now();
            let fact = client.get(key, MAX_BLOCK)?.ok_or(Error::Incomplete)?;
            latencies.push(t.elapsed().as_nanos());
            first_result.get_or_insert_with(|| before.elapsed().as_nanos());
            demand_bytes += fact.bytes().len();
            let mut stats = origin.counters.lock().unwrap();
            let prior = stats.prefetched.remove(&key).unwrap_or(0);
            if calls == stats.calls {
                hits += 1;
                used += prior;
            }
        }
        group_latencies.push(started.elapsed().as_nanos());
    }
    let stats = origin.counters.lock().unwrap();
    Ok(
        json!({"phase_ns": before.elapsed().as_nanos(), "first_result_ns": first_result,
        "demand_ns": quantiles(&latencies), "group_ns": quantiles(&group_latencies),
        "demand_bytes": demand_bytes, "demand_hits": hits, "origin_calls": stats.calls, "origin_bytes": stats.bytes,
        "prefetch_origin_calls": prefetch_calls, "prefetch_origin_bytes": prefetch_bytes,
        "prefetch_used_bytes": used, "prefetch_unused_bytes": prefetch_bytes - used,
        "cache_file_bytes": if cap == 0 { 0 } else { path.metadata()?.len() }}),
    )
}

fn io() -> Value {
    fs::read_to_string("/proc/self/io")
        .unwrap_or_default()
        .lines()
        .filter_map(|s| {
            let (field, value) = s.split_once(": ")?;
            Some((field.into(), json!(value.parse::<u64>().ok()?)))
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}

fn main() -> Result<(), BoxError> {
    let args: Vec<_> = env::args().skip(1).collect();
    let [op, db, input, path, option, extra] = args.as_slice() else {
        return Err("usage: controls OP ORIGIN_DB INPUT_JSON CACHE_OR_ARCHIVE OPTION EXTRA".into());
    };
    let input: Value = serde_json::from_str(&fs::read_to_string(input)?)?;
    let origin = Arc::new(Metered {
        provider: Legacy::local(Arc::new(SqliteCas::open(db)?)),
        delay: Duration::from_micros(if op == "trace" {
            trace_options(extra)?.0
        } else {
            0
        }),
        counters: Mutex::default(),
    });
    let start_io = io();
    let started = Instant::now();
    let result = match op.as_str() {
        "trace" => trace(
            origin,
            &input,
            option,
            Path::new(path),
            trace_options(extra)?.1,
        )?,
        "copy" => {
            let entries = blob_inventory(db)?;
            let hot: HashSet<_> = input["trace"]
                .as_array()
                .ok_or("expected trace")?
                .iter()
                .map(|g| ids(&g["demand"]))
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .flatten()
                .collect();
            let report = copy(
                &view(origin),
                &ids(&input["roots"])?,
                COPY,
                Some(SourceInventory {
                    entries: &entries,
                    key_for: blob_identity,
                }),
                children,
                |key| option == "zstd" && !hot.contains(key),
                path,
            )?;
            json!({"blocks": report.blocks, "original_bytes": report.original_bytes,
                "encoded_bytes": report.encoded_bytes, "compressed_blocks": report.compressed_blocks,
                "file_bytes": report.file_bytes,
                "unreachable": report.unreachable.as_ref().map(omission_json)})
        }
        "restore" => {
            let archive = view(Arc::new(Archive::open(path)?));
            let mut latencies = Vec::new();
            let mut bytes = 0;
            for key in ids(&input["restore"])? {
                let now = Instant::now();
                let fact = archive.get(key, MAX_BLOCK)?.ok_or(Error::Incomplete)?;
                latencies.push(now.elapsed().as_nanos());
                bytes += fact.bytes().len();
            }
            json!({"restore_ns": quantiles(&latencies), "restore_bytes": bytes})
        }
        "verify" => {
            let mut remaining = blob_inventory(db)?;
            let source_blocks = remaining.len();
            let source_bytes = remaining.values().sum::<usize>();
            let roots = ids(&input["roots"])?;
            let origin = view(origin);
            let archive = view(Arc::new(Archive::open(path)?));
            let mut source = origin.walk(&roots, COPY, children)?;
            let mut target = archive.walk(&roots, COPY, children)?;
            let (mut blocks, mut bytes) = (0, 0);
            let mut covered = HashSet::new();
            loop {
                match (source.next().transpose()?, target.next().transpose()?) {
                    (None, None) => break,
                    (Some(a), Some(b)) if a.claim() == b.claim() && a.bytes() == b.bytes() => {
                        let key = blob_identity(*a.claim()).ok_or(Error::Unsupported)?;
                        if covered.insert(key) && remaining.remove(&key) != Some(a.bytes().len()) {
                            return Err(Error::Corrupt.into());
                        }
                        blocks += 1;
                        bytes += b.bytes().len();
                    }
                    _ => return Err(Error::Corrupt.into()),
                }
            }
            // The walk checked distinct archive keys. Reject any extra row,
            // including misplaced source orphans, outside that exact key set.
            let archive_db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let archive_blocks: i64 =
                archive_db.query_row("SELECT count(*) FROM blocks", [], |r| r.get(0))?;
            if usize::try_from(archive_blocks)? != blocks {
                return Err(Error::Corrupt.into());
            }
            let unreachable = Unreachable {
                bytes: remaining.values().sum(),
                cids: remaining.into_keys().collect(),
            };
            json!({"exact_blocks": blocks, "exact_bytes": bytes,
                "source_blocks": source_blocks, "source_bytes": source_bytes,
                "unreachable": omission_json(&unreachable)})
        }
        _ => return Err("unknown controls operation".into()),
    };
    let end = io();
    let io = end
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| {
            (
                k.clone(),
                json!(
                    v.as_u64()
                        .unwrap_or(0)
                        .saturating_sub(start_io[k].as_u64().unwrap_or(0))
                ),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    println!(
        "{}",
        json!({"elapsed_ns": started.elapsed().as_nanos(), "result":result, "linux_proc_io":io})
    );
    Ok(())
}

fn trace_options(extra: &str) -> Result<(u64, u64), BoxError> {
    let (delay, cap) = extra.split_once(':').ok_or("expected RTT_US:CAP_BYTES")?;
    Ok((delay.parse()?, cap.parse()?))
}
