//! Lake outputs by input hash, shared by every host: what one host's Lake
//! built, any other takes instead of building.
//!
//! `put` publishes each output Lake built itself, committed or not; `get`
//! and `build` point the bundled overlay's Lake at this executable, which
//! answers each lookup of an input its cache lacks (stock Lake never asks).
//! The process that ran Lake answers for a bucket, over a socket
//! ([`Service`]); Lake's stand-in answers for a local pool itself
//! ([`respond`]).
//!
//! Layout, under `lake/<os>-<arch>/<toolchain scope>/`:
//!
//! - `out/<package>/<input>.json`: one input's [`Entry`]: Lake's output record
//!   and the content ID of each artifact it names.
//! - `cas/sha2-256/…`: the artifacts, in the pool's one store.

use std::{
    borrow::Cow,
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufRead, BufReader, BufWriter, Read, Seek, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, LazyLock, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    time::Instant,
};

use covalence_kv_trait::Kv;
use covalence_lib_cid::Sha256;
use covalence_lib_data::Bytes;
use covalence_lib_serde::{Deserialize, Serialize};

use crate::{
    error::{Error, IoResult, Result, encode, invalid, json},
    local::Directory,
    mapping,
    project::Project,
    restore::{IndexCache, Request},
    storage,
};

mod normalized;
pub(crate) mod prefetch;
mod workers;

pub(crate) fn key(scope: &str, package: &str, input: &str) -> Result<String> {
    validate_key(scope, package, input)?;
    Ok(key_parts(scope, package, input).concat())
}

// Call after validation. Reports can reuse a single key buffer for all rows.
fn key_parts<'a>(scope: &'a str, package: &'a str, input: &'a str) -> [&'a str; 7] {
    ["lake/", scope, "/out/", package, "/", input, ".json"]
}

fn validate_key(scope: &str, package: &str, input: &str) -> Result<()> {
    for name in [scope, package] {
        mapping::segment_path(name)?;
    }
    if !mapping::hex(input, 16) {
        return Err(invalid("an output is keyed by a 16-digit input hash"));
    }
    Ok(())
}

/// What a build made from one input: Lake's output record, as Lake wrote it to
/// its cache's `outputs/<package>/<input>.json`, and the content ID of each
/// artifact it names.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
pub(crate) struct Entry {
    pub record: serde_json::Value,
    pub artifacts: BTreeMap<String, String>,
}

/// What Lake built itself in this checkout since its last `put` read Lake's
/// outputs, or before any, since its first `get` or `build` (all of it
/// before either): the output record of each
/// input a trace under one of its packages' build folders names, by package
/// and input, when the record was written since. Lake's cache is the host's,
/// shared by every checkout on it, so only this checkout's traces say which
/// of its records this checkout's runs used. Records a restore installed
/// name the service they came from, and ones a seed or a lookup installed are
/// dated before any run ([`installed`]); ones Lake wrote after building name
/// no service.
pub(crate) type Built = Vec<(String, String, serde_json::Value)>;

pub(crate) fn built(project: &Project) -> Result<Built> {
    let since = fs::metadata(started_marker(project))
        .and_then(|marker| marker.modified())
        .ok();
    let served = served(&served_list(project))?;
    let builds = project
        .packages()?
        .into_iter()
        .map(|package| {
            let build = project.root.join(&package.dir).join(".lake/build");
            (package.name, build)
        })
        .collect::<Vec<_>>();
    records(
        &project.cache_dir()?.join("outputs"),
        &builds,
        since,
        served,
    )
}

/// Lists the outputs the pool served this checkout's Lake since its last
/// `put` read Lake's outputs, one `<package>\t<input>` line each. Lake
/// rewrites some records it took, as when it unpacks or packs a module's
/// archive, which dates them like its own builds; the pool already holds
/// those.
pub(crate) fn served_list(project: &Project) -> PathBuf {
    project.record.join("served")
}

// Capture the log before scanning builds. Keep just its text until we
// know which inputs the checkout actually traced.
fn served(path: &Path) -> Result<String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(source) => Err(Error::Io {
            operation: format!("read {}", path.display()),
            source,
        }),
    }
}

// Fixed-width lowercase hex sorts in numeric order. Require that exact
// spelling on both sides: e.g. uppercase in the log must not hide a build.
fn input_hash(input: &str) -> Option<u64> {
    mapping::hex(input, 16).then(|| u64::from_str_radix(input, 16).expect("validated Lake hash"))
}

/// The inputs the traces under each package's build folder name, of the
/// traces written since `since`.
fn traced(
    builds: &[(String, PathBuf)],
    since: Option<std::time::SystemTime>,
) -> Result<BTreeMap<&str, BTreeSet<u64>>> {
    let mut inputs = BTreeMap::new();
    for (package, build) in builds {
        let traces = crate::project::files(build, "trace")?;
        // Siblings arrive together. Never split a directory across workers:
        // its handle must still match the path after reading the last trace.
        let groups: Vec<_> = traces.chunk_by(|a, b| a.parent() == b.parent()).collect();
        let mut workers = if traces.len() >= 256 && groups.len() > 1 {
            std::thread::available_parallelism()
                .map_or(1, usize::from)
                .min(4)
        } else {
            1
        };
        let hashes = inputs.entry(package.as_str()).or_insert_with(BTreeSet::new);
        let mut remaining = groups.as_slice();
        if workers > 1 && since.is_some() && !storage::on_tmpfs(build) {
            // Metadata-only scans can contend on disk. Probe one directory
            // before fanning out, without checking any trace twice.
            let (first, rest) = remaining.split_at(1);
            let sample = trace_inputs(first, since)?;
            if sample.is_empty() {
                workers = 1;
            }
            hashes.extend(sample);
            remaining = rest;
        }
        if workers == 1 {
            hashes.extend(trace_inputs(remaining, since)?);
        } else {
            let batches: Vec<_> = remaining
                .chunks(remaining.len().div_ceil(workers))
                .collect();
            // Keep read errors as ordered results: report the same first
            // failing trace even when another batch finishes earlier.
            for batch in storage::parallel_with(workers, &batches, |_, batch| {
                Ok(trace_inputs(batch, since))
            })? {
                hashes.extend(batch?);
            }
        }
    }
    Ok(inputs)
}

fn trace_inputs(groups: &[&[PathBuf]], since: Option<std::time::SystemTime>) -> Result<Vec<u64>> {
    let mut bytes = Vec::new();
    let mut inputs = Vec::new();
    for &group in groups {
        let parent = group[0].parent().expect("build entry has a parent");
        let dir = Directory::new(parent.to_owned(), group.len());
        for trace in group {
            let name = trace.file_name().expect("build entry has a name");
            let error = |source| Error::Io {
                operation: format!("read {}", trace.display()),
                source,
            };
            let written = dir.modified(name).map_err(error)?;
            if since.is_some_and(|since| written < since) {
                continue;
            }
            dir.read(name, &mut bytes).map_err(error)?;
            if let Some(input) = crate::modules::trace::input_bytes(&bytes)
                && let Some(hash) = input_hash(&input)
            {
                inputs.push(hash);
            }
        }
        if !dir.current() {
            return Err(invalid("build directory changed while reading Lake traces"));
        }
    }
    Ok(inputs)
}

/// The output records under `outputs` of the inputs `builds` traced, written
/// since `since`, that Lake built itself: none the pool `served`.
fn records(
    outputs: &Path,
    builds: &[(String, PathBuf)],
    since: Option<std::time::SystemTime>,
    served: String,
) -> Result<Built> {
    let mut found = Vec::new();
    let mut unfinished = 0;
    // The log can include an entire restored snapshot, not just this
    // build's traces. Subtract it directly instead of indexing every row.
    let mut pending = traced(builds, since)?;
    for line in served.lines() {
        if let Some((package, input)) = line.split_once('\t')
            && let Some(hashes) = pending.get_mut(package)
            && !hashes.is_empty()
            && let Some(hash) = input_hash(input)
        {
            hashes.remove(&hash);
        }
    }
    drop(served);
    let mut bytes = Vec::new();
    for (package, hashes) in pending {
        if hashes.is_empty() {
            continue;
        }
        let folder = outputs.join(package);
        let dir = Directory::new(folder.clone(), hashes.len());
        for hash in hashes {
            let input = format!("{hash:016x}");
            let name = format!("{input}.json");
            let operation = || format!("read {}", folder.join(&name).display());
            let io_error = |source| Error::Io {
                operation: operation(),
                source,
            };
            let written = match dir.modified(&name) {
                Ok(written) => written,
                // A trace of a target Lake keeps no output record of.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(source) => return Err(io_error(source)),
            };
            if since.is_some_and(|since| written < since) {
                continue;
            }
            dir.read(&name, &mut bytes).map_err(io_error)?;
            let record: serde_json::Value = match serde_json::from_slice(&bytes) {
                Ok(record) => record,
                // Lake writes a record in place, and every checkout on a host
                // shares its cache: one that ends early is another build's, still
                // being written, which that build's `put` publishes.
                Err(error) if error.is_eof() => {
                    unfinished += 1;
                    continue;
                }
                Err(source) => {
                    return Err(Error::Json {
                        operation: operation(),
                        source,
                    });
                }
            };
            // Lake writes `"service": null` for what it built itself, and packs no
            // archive when it builds: an output naming one is a module Lake
            // unpacked from an archive it was given, which the pool holds.
            if record["service"].is_string() || names_an_archive(&record["data"]) {
                continue;
            }
            found.push((package.to_owned(), input, record));
        }
        if !dir.current() {
            return Err(invalid(
                "output directory changed while reading Lake records",
            ));
        }
    }
    if unfinished > 0 {
        println!(
            "Lake cache: left {unfinished} output records another build is still writing to it"
        );
    }
    Ok(found)
}

/// Whether a Lake output descriptor is a module archive, or names one
/// beside the files Lake unpacked from it (`l`).
fn names_an_archive(data: &serde_json::Value) -> bool {
    data.as_str().is_some_and(|name| name.ends_with(".ltar")) || data.get("l").is_some()
}

/// What publishing one output did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Published {
    /// The pool took this host's output.
    Created,
    /// The pool held equal content.
    Held,
    /// This host lacks an artifact the output names, which another build
    /// supplies: nothing of it is published.
    Incomplete,
    /// The pool holds other bytes for this input, which it keeps: Lean writes
    /// a module's server and private data differently from build to build.
    Conflict(String),
}

/// The identifiers and result needed after the snapshot consumes the records.
pub(crate) type Outcome = (String, String, Published);

/// The exact pool entry and measured file lengths for the snapshot. Captured
/// during publication so building the root needs no more artifact or key reads.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Resolved {
    pub package: String,
    pub input: String,
    pub record: serde_json::Value,
    /// Each verified file's Lake name, content ID and byte length.
    pub artifacts: Box<[(String, String, u64)]>,
}

// Independent outputs hide bucket latency. In a directory pool the same
// fanout contends on shared directories for every probe, create and rename.
// Keep enough writers to overlap file I/O with hashing and compression.
const BUCKET_PUBLISHERS: usize = 3 * storage::WORKERS;
const DIRECTORY_PUBLISHERS: usize = 4;
const BUFFER_BYTES: u64 = 64 * 1024;

// The per-output buffer limits what we keep for normalization, not what
// can share an upload slot. Even if all 48 publishers upload 256 KiB at
// once, their 12 MiB leaves 4 MiB for Zstandard framing in one 16 MiB
// share. Larger streams and output commits each need a share of their own.
const SHARED_UPLOAD_BYTES: u64 = 256 * 1024;
const LARGE_TRANSFERS: usize = storage::WORKERS - 1;

#[derive(Default)]
struct LargeTransfers {
    busy: Mutex<usize>,
    ready: Condvar,
}

struct TransferSlot<'a>(&'a LargeTransfers);

impl LargeTransfers {
    fn for_stream(&self, len: u64) -> Option<TransferSlot<'_>> {
        (len > SHARED_UPLOAD_BYTES).then(|| self.acquire())
    }

    fn acquire(&self) -> TransferSlot<'_> {
        let mut busy = self
            .ready
            .wait_while(self.busy.lock().unwrap(), |n| *n >= LARGE_TRANSFERS)
            .unwrap();
        *busy += 1;
        TransferSlot(self)
    }
}

impl Drop for TransferSlot<'_> {
    fn drop(&mut self) {
        *self.0.busy.lock().unwrap() -= 1;
        self.0.ready.notify_one();
    }
}

// Sample the first two files as before, then learn from each buffered
// file's position in Lake hash order across this bucket batch. Cover a
// module's usual fanout without growing with arbitrary output descriptors.
fn bucket_probes() -> [AtomicBool; 16] {
    std::array::from_fn(|index| AtomicBool::new(index < 2))
}

#[derive(Default)]
struct Transfers {
    local: BTreeMap<String, (u64, Option<Vec<u8>>)>,
    artifacts: BTreeMap<String, String>,
}

// A streamed constituent can be read three times: to publish it and to
// normalize both the candidate and the incumbent. Keep the read buffer
// between passes and outputs on a publisher, never the open file.
thread_local! {
    static READER: Cell<Option<BufReader<Constituent>>> = const { Cell::new(None) };
}

struct Constituent(Option<fs::File>);

impl Read for Constituent {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.as_mut().expect("attached constituent").read(buf)
    }
}

impl Seek for Constituent {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.0.as_mut().expect("attached constituent").seek(pos)
    }
}

fn with_artifact_reader<T>(
    file: fs::File,
    len: u64,
    bucket: bool,
    read: impl FnOnce(&mut BufReader<Constituent>) -> Result<T>,
) -> Result<T> {
    // Size the buffer, not the stream: every pass must see trailing bytes.
    // At most 48 × 32 KiB in a bucket, or four × 128 KiB locally.
    let limit = if bucket { 32 * 1024 } else { 128 * 1024 };
    let size = (len.clamp(8 * 1024, limit) as usize).next_power_of_two();
    // Take before calling the store so nested operations are independent.
    let mut reader = READER
        .try_with(Cell::take)
        .unwrap_or_default()
        .filter(|r| (size..=limit as usize).contains(&r.capacity()))
        .unwrap_or_else(|| BufReader::with_capacity(size, Constituent(None)));
    reader.get_mut().0 = Some(file);
    let result = read(&mut reader)?;
    // An early return can leave read-ahead from this file. Never let a
    // subsequent pass consume it, even if the operation succeeded.
    if reader.buffer().is_empty() {
        reader.get_mut().0 = None;
        let _ = READER.try_with(|slot| slot.set(Some(reader)));
    }
    Ok(result)
}

impl Transfers {
    /// Use one snapshot for hashing, conditional upload and both
    /// normalization passes. Stream larger files, always with a probe.
    fn upload(
        &mut self,
        cache: &Path,
        blobs: &crate::blobs::Blobs,
        names: Vec<String>,
        large: Option<&LargeTransfers>,
        probes: &[AtomicBool],
    ) -> Result<bool> {
        let mut remaining = BUFFER_BYTES;
        let mut saw_hit = false;
        for (index, name) in names.into_iter().enumerate() {
            let path = cache.join("artifacts").join(&name);
            let Some(meta) = path.metadata().ok().filter(fs::Metadata::is_file) else {
                return Ok(false);
            };
            let file = fs::File::open(&path).operation("open output constituent")?;
            let len = meta.len();
            let (cid, hit, kept) = if len <= remaining {
                let mut bytes = Vec::with_capacity(len as usize + 1);
                file.take(len + 1)
                    .read_to_end(&mut bytes)
                    .operation("read output constituent")?;
                remaining -= len;
                // Only a hint: racing updates can cost a HEAD or one
                // losing conditional PUT. After any hit, probe the rest
                // of this output even if another worker is still cold.
                // Do not train on that warm suffix: the next output
                // reaching this position without a hit may be cold.
                let hint = probes.get(index).filter(|_| !saw_hit);
                let probe = saw_hit || hint.map_or(index < 2, |p| p.load(Ordering::Relaxed));
                let reader = std::io::Cursor::new(&bytes);
                let (cid, hit) = blobs.publish_artifact(&name, reader, len, probe, || ())?;
                if let Some(next) = hint {
                    next.store(hit, Ordering::Relaxed);
                }
                (cid, hit, Some(bytes))
            } else {
                // A HEAD carries no upload payload. Let other publishers
                // use the transfer slots while we hash and probe this file.
                let (cid, hit) = with_artifact_reader(file, len, large.is_some(), |reader| {
                    blobs.publish_artifact(&name, reader, len, true, || {
                        large.and_then(|slots| slots.for_stream(len))
                    })
                })?;
                (cid, hit, None)
            };
            saw_hit |= hit;
            self.local.insert(name.clone(), (len, kept));
            self.artifacts.insert(name, cid.to_string());
        }
        Ok(true)
    }

    fn load(&self, cache: &Path, name: &str, writer: &mut dyn Write, bucket: bool) -> Result<()> {
        let (len, kept) = self
            .local
            .get(name)
            .ok_or_else(|| invalid(format!("unmeasured output constituent {name}")))?;
        if let Some(bytes) = kept {
            return writer.write_all(bytes).operation("hash output constituent");
        }
        let file = fs::File::open(cache.join("artifacts").join(name))
            .operation("open output constituent")?;
        with_artifact_reader(file, *len, bucket, |reader| {
            std::io::copy(reader, writer).operation("read output constituent")?;
            Ok(())
        })
    }
}

/// Publish what `built` found: each input's record and the artifacts the
/// pool lacks. An output whose input the pool holds other bytes for keeps
/// the pool's and is counted, never an error: the incumbent never changes,
/// so failing on it would fail every later put of the checkout.
pub(crate) fn publish(
    cache: &Path,
    kv: Arc<dyn Kv>,
    scope: &str,
    found: Built,
) -> Result<(Vec<Outcome>, Vec<Resolved>)> {
    let started = Instant::now();
    let bucket = storage::local_pool()?.is_none();
    let blobs = crate::pool::blobs(kv.clone(), scope)?;
    let large = bucket.then(LargeTransfers::default);
    let probes = bucket.then(bucket_probes);
    let losses = bucket.then(AtomicUsize::default);
    // Move each record into its pool entry. Only names and outcomes are
    // needed for the report after the snapshot consumes those entries.
    let publish_one = |(package, input, record): (String, String, serde_json::Value)| {
        let key = key(scope, &package, &input)?;
        let mut files = Transfers::default();
        if !files.upload(
            cache,
            &blobs,
            mapping::names(&record["data"])?,
            large.as_ref(),
            // A directory probe is cheap; keep sampling each output.
            probes.as_ref().map_or(&[], |hints| hints.as_slice()),
        )? {
            return Ok(((package, input, Published::Incomplete), None));
        }
        let entry = Entry {
            record,
            artifacts: std::mem::take(&mut files.artifacts),
        };
        // Include unbounded incumbent reads in the same limit as streams.
        let _slot = large.as_ref().map(LargeTransfers::acquire);
        let (outcome, entry) = publish_entry(
            kv.as_ref(),
            &blobs,
            &key,
            &input,
            entry,
            losses.as_ref(),
            |name, writer| files.load(cache, name, writer, bucket),
        )?;
        let resolved = entry.map(|entry| Resolved {
            package: package.clone(),
            input: input.clone(),
            record: entry.record,
            // Keep one row per measured artifact, not two name-keyed
            // trees per output until all the publishers have finished.
            artifacts: entry
                .artifacts
                .into_iter()
                .map(|(name, cid)| {
                    let len = files.local[&name].0;
                    (name, cid, len)
                })
                .collect(),
        });
        Ok(((package, input, outcome), resolved))
    };
    let width = if bucket {
        BUCKET_PUBLISHERS
    } else {
        DIRECTORY_PUBLISHERS
    };
    let results = storage::parallel_owned(width, found, |_, job| publish_one(job))?;
    let mut published = Vec::with_capacity(results.len());
    let mut entries = Vec::with_capacity(results.len());
    let mut created = 0;
    let mut conflicts = 0;
    for (output, resolved) in results {
        match &output.2 {
            Published::Created => created += 1,
            Published::Conflict(key) => {
                println!("Lake cache: kept the pool's other output for {key}");
                conflicts += 1;
            }
            Published::Held | Published::Incomplete => {}
        }
        published.push(output);
        entries.extend(resolved);
    }
    println!(
        "Lake cache: published {created} of the {} outputs this host built in {:.1} s",
        published.len(),
        started.elapsed().as_secs_f64()
    );
    if conflicts > 0 {
        println!("Lake cache: {conflicts} outputs conflicted with the pool's, which keeps its own");
    }
    Ok((published, entries))
}

/// What `put` did with one output, in its [`report`].
#[derive(Deserialize, Serialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct Reported<'a> {
    package: &'a str,
    input: &'a str,
    /// The pool key of the output's entry.
    #[serde(borrow)]
    key: Cow<'a, str>,
    outcome: &'a str,
}

/// Where `put` writes what it did with each output it found.
fn report_path(project: &Project) -> PathBuf {
    project.record.join("outputs.json")
}

/// Forget the last `put`'s [`report`], so that a `put` that fails leaves
/// none.
pub(crate) fn forget_report(project: &Project) -> Result<()> {
    match fs::remove_file(report_path(project)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).operation("remove the last outputs report")
        }
        _ => Ok(()),
    }
}

/// Write what [`publish`] did with each output, in input order,
/// to the build record's `outputs.json`: `{"outputs": [{"package", "input",
/// "key", "outcome"}]}`, where `outcome` is `created`, `held`, `conflict` or
/// `incomplete` ([`Published`]). The pool holds a complete output under
/// `key` for every outcome but `incomplete`; after `conflict` it is another
/// build's.
pub(crate) fn report(project: &Project, scope: &str, published: &[Outcome]) -> Result<()> {
    // Check even the final input before creating the report directory.
    for (package, input, _) in published {
        validate_key(scope, package, input)?;
    }
    fs::create_dir_all(&project.record).operation("create build record folder")?;
    crate::atomic::write_with(&report_path(project), "write outputs report", |file| {
        let mut writer = BufWriter::with_capacity(128 * 1024, file);
        writer.write_all(br#"{"outputs":["#)?;
        let mut key = String::new();
        for (i, (package, input, published)) in published.iter().enumerate() {
            if i != 0 {
                writer.write_all(b",")?;
            }
            key.clear();
            key.extend(key_parts(scope, package, input));
            let row = Reported {
                package,
                input,
                key: Cow::Borrowed(&key),
                outcome: match published {
                    Published::Created => "created",
                    Published::Held => "held",
                    Published::Incomplete => "incomplete",
                    Published::Conflict(_) => "conflict",
                },
            };
            // Keep serde_json's object key order, but only build one row at a time.
            serde_json::to_writer(&mut writer, &serde_json::to_value(row)?)?;
        }
        writer.write_all(b"]}")?;
        writer.flush()
    })
}

/// Return the immutable winner's bytes, or `None` if we created it.
/// After a full window of lost creates, try reading first until a create
/// succeeds. This avoids extra GETs on most mixed batches. Racing updates
/// affect request order only; the count is never evidence about a key.
fn create_or_read(
    kv: &dyn Kv,
    key: &str,
    entry: &Entry,
    losses: Option<&AtomicUsize>,
) -> Result<Option<Bytes>> {
    let read = || {
        kv.get(key.as_bytes())
            .map_err(store_error("read incumbent output"))
    };
    // A bucket can deny GET on an absent key. If the speculative read
    // cannot supply a winner, use the ordinary conditional protocol.
    if losses.is_some_and(|n| n.load(Ordering::Relaxed) >= LARGE_TRANSFERS)
        && let Ok(Some(bytes)) = read()
    {
        return Ok(Some(bytes));
    }
    let created = kv
        .put_new(key.as_bytes(), encode(entry)?.into())
        .map_err(store_error("create output"))?;
    if created {
        if let Some(n) = losses {
            n.store(0, Ordering::Relaxed);
        }
        return Ok(None);
    }
    if let Some(n) = losses {
        n.fetch_add(1, Ordering::Relaxed);
    }
    // A publisher may have won after our probe. This read is mandatory.
    let winner = read()?.ok_or_else(|| {
        invalid(format!(
            "output {key} disappeared after conditional creation"
        ))
    })?;
    Ok(Some(winner))
}

/// Atomically retain the first output. A losing publisher resolves actual
/// constituents before accepting an idempotent retry; conflicts never replace
/// the incumbent, including its diagnostics and routing record.
fn publish_entry(
    kv: &dyn Kv,
    blobs: &crate::blobs::Blobs,
    key: &str,
    input: &str,
    entry: Entry,
    losses: Option<&AtomicUsize>,
    mut load: impl FnMut(&str, &mut dyn Write) -> Result<()>,
) -> Result<(Published, Option<Entry>)> {
    let candidate = normalized::entry(&entry, input, &mut load)?;
    let Some(bytes) = create_or_read(kv, key, &entry, losses)? else {
        return Ok((Published::Created, Some(entry)));
    };
    let incumbent: Entry = json(&bytes)?;
    // Retain only small records for the exact-retry allocation shortcut.
    let comparison = (bytes.len() <= BUFFER_BYTES as usize).then_some(bytes);
    // A constituent whose content ID equals the candidate's is the same
    // bytes, which this host already holds.
    let existing = normalized::entry(&incumbent, input, |name, writer| {
        if incumbent.artifacts.get(name) == entry.artifacts.get(name) {
            return load(name, writer);
        }
        let cid: Sha256 = incumbent.artifacts[name]
            .parse()
            .map_err(|_| invalid("incumbent output names an invalid CID"))?;
        blobs
            .get_to(&cid, writer)?
            .ok_or_else(|| invalid(format!("incumbent constituent {name} is missing")))?;
        Ok(())
    })?;
    if candidate != existing {
        return Ok((Published::Conflict(key.to_owned()), None));
    }
    // Preserve the first publisher's diagnostics. Equivalent archive
    // packings need not share our measured files: leave those to demand.
    let measured = incumbent.record["service"].is_null() && incumbent.artifacts == entry.artifacts;
    if !measured {
        return Ok((Published::Held, None));
    }
    // On exact retries keep the tree already allocated by discovery. Let
    // workers reuse their incumbent allocations instead of retaining them
    // until the snapshot. Compare the decoded winner's full encoding: even
    // numerically equal diagnostics (e.g. signed zero) can differ on wire.
    let exact = comparison.is_some_and(|bytes| {
        crate::snapshot::matches_encoding(&bytes, &entry)
            && crate::snapshot::matches_encoding(&bytes, &incumbent)
    });
    Ok((Published::Held, Some(if exact { entry } else { incumbent })))
}

fn store_error(
    operation: &'static str,
) -> impl FnOnce(covalence_kv_trait::Error) -> crate::error::Error {
    move |source| crate::error::Error::Store {
        operation: operation.into(),
        source,
    }
}

// Eight 2 MiB buffers for the whole process, not one per transfer.
// Borrow only when decoded bytes overflow the small writer, never while
// waiting for the first response. A busy pool just means spilling as usual.
const SCRATCH_BYTES: usize = 2 * 1024 * 1024;
const SCRATCH_SLOTS: usize = 8;
type Buffers = Mutex<Vec<Vec<u8>>>;
static SCRATCH: LazyLock<Buffers> = LazyLock::new(buffers);

fn buffers() -> Buffers {
    Mutex::new(vec![Vec::new(); SCRATCH_SLOTS])
}

struct Scratch<'a> {
    bytes: Vec<u8>,
    pool: &'a Buffers,
}

impl<'a> Scratch<'a> {
    fn take(pool: &'a Buffers) -> Option<Self> {
        let mut bytes = pool.lock().ok()?.pop()?;
        bytes.reserve_exact(SCRATCH_BYTES);
        Some(Self { bytes, pool })
    }
}

impl Drop for Scratch<'_> {
    fn drop(&mut self) {
        if let Ok(mut idle) = self.pool.lock() {
            self.bytes.clear();
            idle.push(std::mem::take(&mut self.bytes));
        }
    }
}

// A snapshot can outlive thousands of individual blobs. Don't create and
// unlink a temporary file in the same directory for every empty-handed GET.
struct ArtifactFile<'a> {
    dir: &'a Path,
    pool: Option<&'a Buffers>,
    scratch: Option<Scratch<'a>>,
    file: Option<tempfile::NamedTempFile>,
}

impl<'a> ArtifactFile<'a> {
    fn new(dir: &'a Path, pool: Option<&'a Buffers>) -> Self {
        Self {
            dir,
            pool,
            scratch: None,
            file: None,
        }
    }

    fn create(dir: &Path) -> std::io::Result<tempfile::NamedTempFile> {
        // Only the creating descriptor can write. No stat/chmod pair.
        tempfile::Builder::new()
            .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o400))
            .tempfile_in(dir)
    }

    fn file(&mut self) -> std::io::Result<&mut tempfile::NamedTempFile> {
        Ok(match self.file {
            Some(ref mut file) => file,
            None => self.file.insert(Self::create(self.dir)?),
        })
    }

    fn drain(&mut self) -> std::io::Result<()> {
        if let Some(mut scratch) = self.scratch.take() {
            self.file()?.write_all(&scratch.bytes)?;
            scratch.bytes.clear();
            self.scratch = Some(scratch);
        }
        Ok(())
    }

    fn finish(mut self, name: &str, len: u64, tail: &[u8]) -> Result<tempfile::NamedTempFile> {
        // Lake seeds its hash with the decoded length, known only after
        // the CAS reader has finished checking the digest. Read only the
        // spilled part back, then include both unflushed buffers in order.
        let buffered = self
            .scratch
            .as_ref()
            .map_or(&[][..], |s| s.bytes.as_slice());
        let mut file = if let Some(mut file) = self.file.take() {
            file.rewind().operation("rewind staged artifact")?;
            let bytes = file.as_file_mut().chain(buffered).chain(tail);
            let hash = crate::lake_hash::hash_file(bytes, len, &mut std::io::sink())
                .operation("read staged artifact")?;
            crate::lake_hash::expect(name, hash)?;
            file
        } else {
            let mut hash = crate::lake_hash::Hasher::new(len);
            hash.update(buffered);
            hash.update(tail);
            crate::lake_hash::expect(name, hash.finish())?;
            Self::create(self.dir).operation("stage artifact")?
        };
        file.write_all(buffered)
            .operation("write staged artifact")?;
        file.write_all(tail).operation("write staged artifact")?;
        Ok(file)
    }
}

impl Write for ArtifactFile<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.scratch.is_none() && self.file.is_none() {
            self.scratch = self.pool.and_then(Scratch::take);
        }
        if self
            .scratch
            .as_ref()
            .is_some_and(|s| s.bytes.len() == SCRATCH_BYTES)
        {
            self.drain()?;
        }
        if let Some(scratch) = &mut self.scratch {
            let n = bytes.len().min(SCRATCH_BYTES - scratch.bytes.len());
            scratch.bytes.extend_from_slice(&bytes[..n]);
            return Ok(n);
        }
        self.file()?.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.drain()?;
        match &mut self.file {
            Some(file) => file.flush(),
            None => Ok(()),
        }
    }
}

// Keep just the allocation between downloads on a worker. Take it out
// before calling the store: a nested download needs its own buffer.
thread_local! {
    static TAIL: Cell<Vec<u8>> = const { Cell::new(Vec::new()) };
}

struct Download<'a> {
    staging: ArtifactFile<'a>,
    tail: Vec<u8>,
    limit: usize,
}

impl Download<'_> {
    fn spill(&mut self) -> std::io::Result<()> {
        self.staging.write_all(&self.tail)?;
        self.tail.clear();
        Ok(())
    }
}

impl Write for Download<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        // Like BufWriter, pass large writes straight through. Keep the
        // threshold independent of any previous download on this worker.
        if bytes.len() > self.limit - self.tail.len() {
            self.spill()?;
        }
        if bytes.len() >= self.limit {
            return self.staging.write(bytes);
        }
        // Allocate only for buffered writes. A growing Vec could otherwise
        // overshoot the per-reader limit on the last short chunk.
        if bytes.len() > self.tail.capacity() - self.tail.len() {
            self.tail.reserve_exact(self.limit - self.tail.len());
        }
        self.tail.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.spill()?;
        self.staging.flush()
    }
}

/// Stage one CAS-checked download and verify its Lake name before publication.
/// Long-lived readers can share extra scratch; one-shot readers skip it.
pub(crate) fn stage_download(
    dir: &Path,
    name: &str,
    capacity: usize,
    reuse: bool,
    read: impl FnOnce(&mut dyn Write) -> Result<Option<u64>>,
) -> Result<Option<tempfile::NamedTempFile>> {
    let staging = ArtifactFile::new(dir, if reuse { Some(&SCRATCH) } else { None });
    let mut output = Download {
        staging,
        tail: if reuse {
            TAIL.try_with(Cell::take).unwrap_or_default()
        } else {
            Vec::new()
        },
        limit: capacity,
    };
    // Never flush an unchecked prefix on error or absence. Only the bytes
    // from this download can enter the final length and Lake hash check.
    let result = match read(&mut output) {
        Ok(Some(len)) => output.staging.finish(name, len, &output.tail).map(Some),
        Ok(None) => Ok(None),
        Err(error) => Err(error),
    };
    if reuse {
        output.tail.clear();
        let _ = TAIL.try_with(|slot| slot.set(output.tail));
    }
    result
}

// Unlike demand reads, snapshots give us the decoded length up front.
// Large artifacts can be hashed as the decoder writes to disk, without
// having to rewind and read the entire spilled prefix back.
struct SnapshotDownload<'a> {
    staging: ArtifactFile<'a>,
    hash: crate::lake_hash::Hasher,
}

impl Write for SnapshotDownload<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let n = self.staging.file()?.write(bytes)?;
        self.hash.update(&bytes[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.staging.flush()
    }
}

/// Immutable state shared by the readers of one output. Only the request
/// thread installs the staged files, in order.
pub(crate) struct Staging {
    key: String,
    artifacts: PathBuf,
    blobs: crate::blobs::Blobs,
    archives: BTreeMap<String, Vec<u8>>,
}

impl Staging {
    pub fn plain(artifacts: PathBuf, blobs: crate::blobs::Blobs) -> Self {
        Self {
            key: "build snapshot".into(),
            artifacts,
            blobs,
            archives: BTreeMap::new(),
        }
    }

    /// Stage a loose snapshot artifact, checking its CID, length and Lake name.
    pub fn stage_snapshot(
        &self,
        name: &str,
        cid: &Sha256,
        len: u64,
    ) -> Result<Option<tempfile::NamedTempFile>> {
        let read = |output: &mut dyn Write| {
            let actual = crate::demand::body(|| self.blobs.read_to(cid, output, None))?;
            if actual.is_some_and(|n| n != len) {
                return Err(invalid("wrong-length snapshot artifact"));
            }
            Ok(actual)
        };
        // Keep small artifacts in the worker's reusable tail. This returns
        // decoder scratch to the shared pool before creating the file.
        const TAIL_BYTES: usize = 16 * 1024;
        if len < TAIL_BYTES as u64 {
            return stage_download(&self.artifacts, name, TAIL_BYTES, true, read);
        }
        let mut output = SnapshotDownload {
            staging: ArtifactFile::new(&self.artifacts, None),
            hash: crate::lake_hash::Hasher::new(len),
        };
        if read(&mut output)?.is_none() {
            return Ok(None);
        }
        crate::lake_hash::expect(name, output.hash.finish())?;
        Ok(output.staging.file)
    }

    pub fn stage(
        &self,
        name: &str,
        cid: &str,
        batch: Option<(&covalence_kv_s3::S3Kv, &AtomicUsize)>,
    ) -> Result<Option<tempfile::NamedTempFile>> {
        let cid: Sha256 = cid
            .parse()
            .map_err(|_| invalid(format!("output {} names an invalid CID", self.key)))?;
        if let Some(bytes) = self.archives.get(name) {
            crate::lake_hash::check(name, bytes)?;
            let mut pending = ArtifactFile::create(&self.artifacts).operation("stage artifact")?;
            pending
                .write_all(bytes)
                .operation("stage checked archive")?;
            return Ok(Some(pending));
        }

        stage_download(
            &self.artifacts,
            name,
            16 * 1024,
            batch.is_some(),
            |output| crate::demand::body(|| self.blobs.read_to(&cid, output, batch)),
        )
    }
}

/// Serve Lake's request for the outputs of `input`: from the pool, with each
/// artifact the entry names placed in Lake's `artifacts` folder first,
/// written to `path`, Lake's own outputs file for it. `false` on a miss,
/// which can leave verified artifacts but does not write the record.
fn serve(
    pool: Pool<'_>,
    scope: &str,
    package: &str,
    input: &str,
    path: &Path,
    artifacts: &Path,
) -> Result<bool> {
    let key = key(scope, package, input)?;
    let started = Instant::now();
    let kv = pool.store();
    let response = if matches!(pool, Pool::Prefetch(_)) {
        // Don't buffer an unbounded record per speculative worker. Never
        // parse a prefix: a full range might still have bytes after it.
        const LIMIT: u64 = 64 * 1024;
        kv.get_range(key.as_bytes(), 0, LIMIT)
            .map(|reply| reply.filter(|bytes| bytes.len() < LIMIT as usize))
    } else {
        kv.get(key.as_bytes())
    };
    crate::demand::lookup(started.elapsed());
    let Some(bytes) = response.map_err(store_error("read output"))? else {
        return Ok(false);
    };
    let entry: Entry = json(&bytes)?;
    let names = mapping::names(&entry.record["data"])?;
    if names.iter().collect::<BTreeSet<_>>() != entry.artifacts.keys().collect::<BTreeSet<_>>() {
        return Err(invalid(format!(
            "output {key} names other artifacts than it lists"
        )));
    }
    // Archive preflight can hold a whole module in memory. Leave those
    // entries to the usual on-demand path, not the wider prefetch.
    if matches!(pool, Pool::Prefetch(_)) && names.iter().any(|n| n.ends_with(".ltar")) {
        return Ok(false);
    }
    let blobs = crate::pool::blobs(kv, scope)?;
    // Check archives before installing any of this entry's artifacts or its
    // output record. Warm local archive hits need the same check as downloads.
    let mut archives = BTreeMap::new();
    for (name, cid) in &entry.artifacts {
        if !name.ends_with(".ltar") {
            continue;
        }
        let target = artifacts.join(name);
        let bytes = if target.is_file() {
            fs::read(&target).operation(format!("read {}", target.display()))?
        } else {
            let cid: Sha256 = cid
                .parse()
                .map_err(|_| invalid(format!("output {key} names an invalid CID")))?;
            let mut bytes = Vec::new();
            if crate::demand::body(|| blobs.get_to(&cid, &mut bytes))?.is_none() {
                return Ok(false);
            }
            bytes
        };
        crate::archives::validate_input(&bytes, name, input)?;
        archives.insert(name.clone(), bytes);
    }
    let staging = Arc::new(Staging {
        key,
        artifacts: artifacts.to_owned(),
        blobs,
        archives,
    });
    let install = |name: &str, staged: Option<tempfile::NamedTempFile>| -> Result<bool> {
        let Some(pending) = staged else {
            return Ok(false);
        };
        if let Err(error) = pending.persist_noclobber(artifacts.join(name))
            && error.error.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(error.error).operation("place artifact");
        }
        Ok(true)
    };

    let mut local = 0;
    let mut missing = entry
        .artifacts
        .iter()
        .filter(|(name, _)| {
            let present = artifacts.join(name).is_file();
            local += usize::from(present);
            !present
        })
        .peekable();
    while let Some((first, first_cid)) = missing.next() {
        // Only plain socket hits can read ahead. Keep archive and offline
        // handling serial, including validation before the first install.
        let complete = if staging.archives.is_empty()
            && let Pool::Socket(socket) = pool
            && missing.peek().is_some()
        {
            // Count the caller first. No helper can become the last reader
            // and start parallel ranges while we are still adding helpers.
            let readers = Arc::new(AtomicUsize::new(1));
            let mut helpers = Vec::new();
            while helpers.len() < READ_AHEAD
                && let Some(&(name, cid)) = missing.peek()
                && let Some((slot, kv)) = socket.helper()
            {
                readers.fetch_add(1, Ordering::Relaxed);
                let (send, worker) = mpsc::sync_channel(1);
                let staging = staging.clone();
                let active = readers.clone();
                let file = name.clone();
                let cid = cid.clone();
                if workers::dispatch(move || {
                    let result = staging.stage(&file, &cid, Some((&kv, &active)));
                    // Keep the slot until the caller takes this result,
                    // even if a slower, earlier file is still in flight.
                    let _ = send.send((slot, result));
                })
                .is_err()
                {
                    readers.fetch_sub(1, Ordering::Relaxed);
                    break;
                }
                missing.next();
                helpers.push((name, worker));
            }
            // Drain even after an error, but install only the verified
            // prefix in order. A failed spawn left its file for later.
            let mut result = staging
                .stage(first, first_cid, Some((&socket.kv, &readers)))
                .and_then(|file| install(first, file));
            for (name, worker) in helpers {
                let staged = worker.recv();
                if let Ok(true) = result {
                    result = match staged {
                        Ok((_slot, file)) => file.and_then(|file| install(name, file)),
                        Err(_) => Err(Error::Worker),
                    };
                }
            }
            result?
        } else {
            install(first, staging.stage(first, first_cid, None)?)?
        };
        if !complete {
            return Ok(false);
        }
    }
    let placed = install_record(
        path,
        &encode(&entry.record)?,
        matches!(pool, Pool::Prefetch(_)),
    )?;
    if placed {
        crate::demand::installed(entry.artifacts.len(), local);
    }
    Ok(placed)
}

// Snapshot restores usually create both directories before the first output.
// Try the actual create first, saving a mkdir and a stat per existing parent.
// Retry only the open, never a write or a no-clobber commit.
fn create_in<T>(
    parent: &Path,
    mkdir: &str,
    operation: &str,
    create: impl Fn() -> std::io::Result<T>,
) -> Result<T> {
    match create() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(parent).operation(mkdir)?;
            create().operation(operation)
        }
        result => result.operation(operation),
    }
}

/// Publish a complete JSON record atomically. Speculative readers never replace
/// a record written by Lake or a concurrent restore.
pub(crate) fn install_record(path: &Path, bytes: &[u8], speculative: bool) -> Result<bool> {
    let parent = path
        .parent()
        .ok_or_else(|| invalid("outputs file has no folder"))?;
    let mut pending = create_in(
        parent,
        "create Lake outputs folder",
        "stage Lake outputs",
        || tempfile::NamedTempFile::new_in(parent),
    )?;
    pending.write_all(bytes).operation("write Lake outputs")?;
    installed(pending.as_file())?;
    if speculative {
        if let Err(error) = pending.persist_noclobber(path) {
            if error.error.kind() == std::io::ErrorKind::AlreadyExists {
                return Ok(false);
            }
            return Err(error.error).operation("place prefetched Lake outputs");
        }
    } else {
        pending
            .persist(path)
            .map_err(|error| error.error)
            .operation("place Lake outputs")?;
    }
    Ok(true)
}

/// Date a record this tool installs, from a seed or a lookup, before any
/// run: `put` takes a record written since the run started for one this
/// host's Lake built, and Lake writes its own with the current time.
pub(crate) fn installed(file: &fs::File) -> Result<()> {
    file.set_modified(std::time::SystemTime::UNIX_EPOCH)
        .operation("date an installed Lake record")
}

/// The socket of this process's [`Service`], for the `curl` stand-ins Lake
/// runs.
const SOCKET: &str = "COVALENCE_LAKE_OUTPUTS_SOCKET";

/// This checkout's [`served_list`], for the `curl` stand-ins that answer
/// from a local pool themselves.
const SERVED: &str = "COVALENCE_LAKE_SERVED";

/// Answers every request of this process's Lake runs that a bucket serves,
/// outputs lookups and artifact downloads, over pooled connections, in this
/// process: Lake and the lakefiles it runs hold no AWS credentials. Lake asks
/// through a `curl` stand-in process each time, which hands its arguments
/// here ([`respond`]). A module's lookup waits for its imports' builds, so
/// lookups add up along the build's longest chain: a stand-in that opened its
/// own store paid a client start, credential load and TLS handshake every
/// time. Each one now costs a local socket round trip and one pooled request.
struct Service {
    socket: PathBuf,
    requests: Arc<Socket>,
    /// This checkout's [`served_list`].
    served: PathBuf,
    // Holds the socket's folder for the process's life.
    _folder: tempfile::TempDir,
}

/// What [`Service`] answers a stand-in: curl's exit status, and what curl
/// would have written to its stderr.
#[derive(Debug, Deserialize, Serialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
struct Answer {
    code: u8,
    stderr: String,
}

static SERVICE: Mutex<Option<&'static Service>> = Mutex::new(None);

// One wave fits a module's three olean parts, ilean, IR signature, IR and C.
const READ_AHEAD: usize = 6;
// Keep 8 MiB ranges for the caller and four full waves of helpers. Spend
// the remaining 64 MiB of the 256 MiB helper range budget on 32 smaller
// readers so concurrent modules need not fall back to serial reads.
const WIDE: usize = 4 * READ_AHEAD;
const EXTRA: usize = 32;
const EXTRA_RANGE: u64 = 2 * 1024 * 1024;
const MAX_HELPERS: usize = WIDE + EXTRA;
static HELPERS: AtomicUsize = AtomicUsize::new(0);
static EXTRA_HELPERS: AtomicUsize = AtomicUsize::new(0);

struct ReaderSlot(&'static AtomicUsize);

impl ReaderSlot {
    fn try_acquire(used: &'static AtomicUsize, limit: usize) -> Option<Self> {
        used.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n < limit).then_some(n + 1)
        })
        .ok()
        .map(|_| Self(used))
    }
}

impl Drop for ReaderSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

struct Socket {
    extra: OnceLock<Option<Arc<covalence_kv_s3::S3Kv>>>,
    prefetch: Option<prefetch::Plan>,
    index: IndexCache,
    kv: Arc<covalence_kv_s3::S3Kv>,
    artifacts: PathBuf,
}

impl Socket {
    fn helper(&self) -> Option<(ReaderSlot, Arc<covalence_kv_s3::S3Kv>)> {
        if let Some(slot) = ReaderSlot::try_acquire(&HELPERS, WIDE) {
            return Some((slot, self.kv.clone()));
        }
        let slot = ReaderSlot::try_acquire(&EXTRA_HELPERS, EXTRA)?;
        // Only resolve a second connection pool under contention. If it
        // cannot start, leave the file for the normal demand reader.
        let kv = self.extra.get_or_init(|| {
            Some(Arc::new(
                storage::s3()
                    .inspect_err(|error| eprintln!("Lake cache: no extra readers: {error}"))
                    .ok()?
                    .concurrency(storage::PARTS)
                    .max_idle_connections(EXTRA)
                    .part_size(EXTRA_RANGE),
            ))
        });
        Some((slot, kv.clone()?))
    }
}

#[derive(Clone, Copy)]
enum Pool<'a> {
    Local(&'a Arc<dyn Kv>),
    Prefetch(&'a Arc<dyn Kv>),
    Socket(&'a Arc<Socket>),
}

impl Pool<'_> {
    fn store(self) -> Arc<dyn Kv> {
        match self {
            Self::Local(kv) | Self::Prefetch(kv) => kv.clone(),
            Self::Socket(socket) => socket.kv.clone(),
        }
    }
}

impl Service {
    /// This process's service, started on first use.
    fn get(project: &Project, scope: &str) -> Result<&'static Service> {
        let mut service = SERVICE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(service) = *service {
            return Ok(service);
        }
        let folder = tempfile::Builder::new()
            .prefix("cov-lake-")
            .tempdir()
            .operation("create outputs service folder")?;
        let socket = folder.path().join("outputs.sock");
        let listener = UnixListener::bind(&socket).operation("open outputs service socket")?;
        let kv = storage::bucket(storage::PARTS)?;
        let artifacts = project
            .cache_dir()?
            .join("artifacts")
            .canonicalize()
            .operation("locate artifact directory")?;
        let started: &'static Service = Box::leak(Box::new(Service {
            socket,
            requests: Arc::new(Socket {
                extra: OnceLock::new(),
                prefetch: prefetch::Plan::configured(scope),
                kv,
                artifacts,
                index: IndexCache::default(),
            }),
            served: served_list(project),
            _folder: folder,
        }));
        crate::demand::start();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let socket = started.requests.clone();
                if let Err(error) = workers::dispatch(move || started.answer(stream, &socket)) {
                    eprintln!("Lake cache: start a Lake request: {error}");
                }
            }
        });
        *service = Some(started);
        Ok(started)
    }

    /// One [`Request`] in as a JSON line, its [`Answer`] out.
    fn answer(&self, mut stream: UnixStream, socket: &Arc<Socket>) {
        let mut line = String::new();
        let answer = BufReader::new(&stream)
            .read_line(&mut line)
            .operation("read a Lake request")
            .and_then(|_| json::<Request>(line.as_bytes()))
            .and_then(|request| {
                answer(
                    Pool::Socket(socket),
                    &request,
                    &socket.artifacts,
                    &self.served,
                )
            })
            .unwrap_or_else(|error| {
                // Lake takes any failure as a miss and says nothing.
                eprintln!("Lake cache: a Lake request failed: {error}");
                Answer {
                    code: 1,
                    stderr: String::new(),
                }
            });
        // Lake's stand-in gone means Lake no longer waits for the answer.
        if let Ok(mut answer) = encode(&answer) {
            answer.push(b'\n');
            let _ = stream.write_all(&answer);
        }
    }
}

/// Answer one request of Lake's from the pool: an outputs lookup, 0
/// served and 22 a miss, or an artifact download. A served lookup's
/// `(package, input)` goes on the checkout's `served` list: one short
/// appended line is one write, so concurrent lookups never interleave.
fn answer(pool: Pool<'_>, request: &Request, artifacts: &Path, served: &Path) -> Result<Answer> {
    let mut stderr = Vec::new();
    let code = match request.outputs() {
        Some((rest, path)) => {
            if lookup(pool, rest, path, artifacts, served)? {
                0
            } else {
                22
            }
        }
        None => {
            let cache = match pool {
                Pool::Local(_) | Pool::Prefetch(_) => None,
                Pool::Socket(socket) => Some(&socket.index),
            };
            crate::restore::serve(&pool.store(), request, artifacts, &mut stderr, cache)?
        }
    };
    Ok(Answer {
        code,
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

/// Point Lake's lookups of the outputs its cache lacks at the pool; the
/// overlay's Lake asks `LAKE_OUTPUTS_ENDPOINT`, and stock Lake never does.
/// Lake's `curl` stand-in answers from a local pool itself, which needs no
/// credentials to keep from Lake, and asks this process's [`Service`] for a
/// bucket ([`respond`]).
pub(crate) fn lookups(
    command: &mut std::process::Command,
    project: &Project,
    scope: &str,
) -> Result<()> {
    command
        .env(
            "CURL",
            std::env::current_exe().operation("locate cache executable")?,
        )
        .env("COVALENCE_LAKE_SCOPE", scope);
    match storage::local_pool()? {
        // Lake runs in the project's folder, not this process's.
        Some(pool) => {
            command
                .env(storage::POOL_DIR, &pool)
                .env(SERVED, served_list(project));
            // Lake spawns the curl stand-in on every missing input. Keep it
            // for artifact requests, even when there are no outputs to fetch.
            if pool
                .read_dir()
                .and_then(|mut entries| entries.next().transpose())
                .operation("inspect local Lake pool")?
                .is_none()
            {
                command.env_remove("LAKE_OUTPUTS_ENDPOINT");
                return Ok(());
            }
        }
        None => {
            command.env(SOCKET, &Service::get(project, scope)?.socket);
        }
    }
    command.env(
        "LAKE_OUTPUTS_ENDPOINT",
        format!("{}/o/{scope}", crate::restore::BASE),
    );
    Ok(())
}

/// Answer Lake's `curl` `request` as its stand-in: from a local pool in this
/// process, which opens no socket, else by handing it to the [`Service`] of
/// the process that ran Lake. Writes what curl would to stderr, and exits
/// with its status.
pub(crate) fn respond(request: &Request) -> Result<std::process::ExitCode> {
    let answer = if let Some(pool) = storage::local_pool()? {
        let served = std::env::var_os(SERVED).ok_or_else(|| invalid("no served list"))?;
        let artifacts = crate::project::host_cache_dir()
            .ok_or_else(|| invalid("Lake has no cache directory"))?
            .join("artifacts")
            .canonicalize()
            .operation("locate artifact directory")?;
        let pool = storage::directory_pool(pool);
        answer(Pool::Local(&pool), request, &artifacts, Path::new(&served))?
    } else {
        let socket = std::env::var_os(SOCKET).ok_or_else(|| invalid("no outputs service"))?;
        let mut stream = UnixStream::connect(socket).operation("reach the outputs service")?;
        let mut line = encode(request)?;
        line.push(b'\n');
        stream.write_all(&line).operation("send a Lake request")?;
        let mut answer = Vec::new();
        stream
            .read_to_end(&mut answer)
            .operation("read the outputs service's answer")?;
        json(&answer)?
    };
    std::io::stderr()
        .write_all(answer.stderr.as_bytes())
        .operation("write Lake transfer status")?;
    Ok(std::process::ExitCode::from(answer.code))
}

/// Serve one request of `<os-arch>/<hash>/<package>/<input>.json` into
/// `path`, which must be Lake's own outputs file for that input beside
/// `artifacts`. Whether it found the outputs.
fn lookup(
    pool: Pool<'_>,
    rest: &str,
    path: &Path,
    artifacts: &Path,
    served: &Path,
) -> Result<bool> {
    let parts = rest.split('/').collect::<Vec<_>>();
    let [platform, hash, package, file] = parts[..] else {
        return Err(invalid("invalid output request"));
    };
    let Some(input) = file.strip_suffix(".json") else {
        return Err(invalid("invalid output request"));
    };
    let scope = format!("{platform}/{hash}");
    // The key checks the package and input names before any path uses them.
    key(&scope, package, input)?;
    let cache = artifacts
        .parent()
        .ok_or_else(|| invalid("Lake artifact folder has no parent"))?;
    let folder = path
        .parent()
        .ok_or_else(|| invalid("outputs file has no folder"))?;
    let folder = folder
        .canonicalize()
        .operation("locate Lake outputs folder")?;
    if folder
        != cache
            .canonicalize()
            .operation("locate Lake cache")?
            .join("outputs")
            .join(package)
        || path.file_name().and_then(|name| name.to_str()) != Some(file)
    {
        return Err(invalid("unsafe Lake outputs destination"));
    }
    if let Pool::Socket(socket) = pool
        && let Some(plan) = &socket.prefetch
        && plan.hit(&scope, package, input, &folder, artifacts, served)
    {
        return Ok(true);
    }
    if !serve(pool, &scope, package, input, path, artifacts)? {
        return Ok(false);
    }
    note(served, package, input)?;
    Ok(true)
}

pub(crate) fn note(served: &Path, package: &str, input: &str) -> Result<()> {
    // Reopen on each append: a concurrent put can remove the previous log.
    let mut list = create_in(
        served.parent().unwrap_or(Path::new("")),
        "create build record folder",
        "note a served output",
        || {
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(served)
        },
    )?;
    let line = [package, "\t", input, "\n"].concat();
    list.write_all(line.as_bytes())
        .operation("note a served output")
}

/// Dated when this checkout's last `put` read Lake's outputs, or before
/// any, when its first `get` or `build` started Lake. A plain `lake build`
/// marks nothing, so a put that removed the marker would leave the next put
/// every output this checkout's traces name.
fn started_marker(project: &Project) -> PathBuf {
    project.record.join("unpublished-since")
}

/// Mark where the outputs the next `put` publishes start, unless an earlier
/// run left them unpublished, and count the outputs this run's Lake takes
/// by input hash from here.
pub(crate) fn start(project: &Project) -> Result<Fetches> {
    fs::create_dir_all(&project.record).operation("create build record folder")?;
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(started_marker(project))
    {
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
            return Err(error).operation("mark the run's start");
        }
        _ => {}
    }
    let served = served_list(project);
    Ok(Fetches {
        before: served_lines(&served)?,
        served,
    })
}

/// How many lookups the checkout's [`served_list`] at `path` holds.
fn served_lines(path: &Path) -> Result<usize> {
    match fs::read(path) {
        Ok(list) => Ok(list.iter().filter(|byte| **byte == b'\n').count()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error).operation(format!("read {}", path.display())),
    }
}

/// The lookups the pool served one run's Lake: what its [`served_list`]
/// gained since the run's [`start`]. Whichever process answers a lookup
/// notes it there.
pub(crate) struct Fetches {
    served: PathBuf,
    before: usize,
}

impl Fetches {
    /// Say how many outputs this run's Lake fetched by input hash.
    pub fn report(&self) -> Result<()> {
        let fetched = served_lines(&self.served)?.saturating_sub(self.before);
        println!("Lake cache: fetched {fetched} outputs by input hash");
        Ok(())
    }
}

/// Everything Lake built here before `read`, when `put` read its outputs, is
/// published.
pub(crate) fn published(project: &Project, read: std::time::SystemTime) -> Result<()> {
    fs::create_dir_all(&project.record).operation("create build record folder")?;
    fs::File::create(started_marker(project))
        .and_then(|marker| marker.set_modified(read))
        .operation("mark what put published")?;
    match fs::remove_file(served_list(project)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).operation("restart the served list")
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod support;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::files;
    use covalence_kv_memory::MemoryKv;

    /// A checkout whose `demo` package traced `inputs` under its build
    /// folder.
    fn checkout(inputs: &[&str]) -> (tempfile::TempDir, Vec<(String, PathBuf)>) {
        let root = tempfile::tempdir().unwrap();
        let build = root.path().join(".lake/build");
        for (index, input) in inputs.iter().enumerate() {
            let lib = build.join("lib/lean/Demo");
            fs::create_dir_all(&lib).unwrap();
            fs::write(
                lib.join(format!("M{index}.trace")),
                format!(r#"{{"depHash": "{input}", "outputs": "1111111111111111.olean"}}"#),
            )
            .unwrap();
        }
        (root, vec![("demo".to_owned(), build)])
    }

    #[test]
    fn both_trace_scans_skip_stubs_but_fail_on_read_errors() {
        let input = "0123456789abcdef";
        let (_dir, builds) = checkout(&[input, "not hex"]);
        let build = &builds[0].1;
        let lib = build.join("lib/lean");
        fs::write(
            lib.join("Stub.trace"),
            r#"{"depHash":"1111111111111111","log":["#,
        )
        .unwrap();
        assert_eq!(
            traced(&builds, None).unwrap(),
            BTreeMap::from([("demo", BTreeSet::from([0x0123_4567_89ab_cdef]))])
        );
        let index = || crate::modules::Index::traced(build, |_| true);
        assert_eq!(
            index().unwrap().modules,
            BTreeMap::from([
                ("Demo.M0".into(), input.into()),
                ("Demo.M1".into(), "not hex".into())
            ])
        );

        let broken = lib.join("Broken.trace");
        std::os::unix::fs::symlink("missing", &broken).unwrap();
        for error in [traced(&builds, None).unwrap_err(), index().err().unwrap()] {
            assert!(
                matches!(error, Error::Io { operation, .. } if operation == format!("read {}", broken.display()))
            );
        }
    }

    #[test]
    fn sibling_batches_keep_all_inputs_and_the_first_read_error() {
        let root = tempfile::tempdir().unwrap();
        let build = root.path();
        let builds = [("demo".to_owned(), build.to_owned())];
        let mut expected = BTreeSet::new();
        let since = std::time::SystemTime::UNIX_EPOCH;
        for i in 0..8 {
            let group = build.join(format!("Group{i}"));
            fs::create_dir(&group).unwrap();
            for j in 0..40 {
                // Repeat a hash across directories and reject trailing garbage.
                let key = format!("{:016x}", i * 39 + j);
                let trace = if j == 1 {
                    format!(r#"{{"depHash":"{key}"}}!"#)
                } else {
                    expected.insert(i * 39 + j);
                    format!(r#"{{"depHash":"{key}"}}"#)
                };
                fs::write(group.join(format!("M{j}.trace")), trace).unwrap();
            }
        }
        assert_eq!(
            traced(&builds, Some(since)).unwrap(),
            BTreeMap::from([("demo", expected)])
        );
        // Discover walk order instead of assuming a directory enumeration order.
        let paths = crate::project::files(build, "trace").unwrap();
        let late = &paths[280];
        let early = &paths[79];
        let break_link = |path: &Path| {
            fs::remove_file(path).unwrap();
            std::os::unix::fs::symlink("missing", path).unwrap();
        };
        let check = |path: &Path| {
            let Err(Error::Io { operation, .. }) = traced(&builds, None) else {
                panic!("expected an unreadable trace");
            };
            assert_eq!(operation, format!("read {}", path.display()));
        };
        break_link(late);
        check(late);
        break_link(early);
        check(early);
    }

    #[test]
    fn a_checkout_finds_only_the_records_its_own_traces_name() {
        let outputs = tempfile::tempdir().unwrap();
        let package = outputs.path().join("demo");
        fs::create_dir_all(&package).unwrap();
        let built = r#"{"service": null, "data": {"o": ["1111111111111111.olean"]}}"#;
        for input in ["00000000000000aa", "00000000000000bb", "00000000000000cc"] {
            fs::write(package.join(format!("{input}.json")), built).unwrap();
        }
        let (_one, one) = checkout(&["00000000000000aa"]);
        let (_two, two) = checkout(&["00000000000000bb", "00000000000000dd"]);
        let inputs = |builds| {
            records(outputs.path(), builds, None, String::new())
                .unwrap()
                .into_iter()
                .map(|(_, input, _)| input)
                .collect::<Vec<_>>()
        };
        // The host's cache holds both checkouts' builds and a third's; each
        // checkout's put takes only its own, and a trace without a record
        // takes nothing.
        assert_eq!(inputs(&one), ["00000000000000aa"]);
        assert_eq!(inputs(&two), ["00000000000000bb"]);
        // Nor does a trace older than the run, nor a record from before it.
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        assert!(
            records(outputs.path(), &one, Some(later), String::new())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_large_scan_checks_both_timestamps_and_reads_through_eof() {
        use std::os::unix::{ffi::OsStrExt, fs::symlink};
        use std::time::{Duration, SystemTime};

        let keys = (0..64).map(|n| format!("{n:016x}")).collect::<Vec<_>>();
        let (root, builds) = checkout(&keys.iter().map(String::as_str).collect::<Vec<_>>());
        let lib = builds[0].1.join("lib/lean/Demo");
        let output = root.path().join("demo");
        fs::create_dir(&output).unwrap();
        let record = |i: usize| output.join(format!("{}.json", keys[i]));
        let valid = r#"{"service":null,"data":true}"#;
        for i in 0..64 {
            fs::write(record(i), valid).unwrap();
        }
        let since = SystemTime::UNIX_EPOCH + Duration::new(1000, 123456789);
        let stale = since - Duration::from_nanos(1);
        let date = |path, time| fs::File::open(path).unwrap().set_modified(time).unwrap();
        date(lib.join("M0.trace"), stale);
        date(record(1), stale);
        date(lib.join("M2.trace"), since);
        date(record(2), since);
        fs::rename(
            lib.join("M2.trace"),
            lib.join(std::ffi::OsStr::from_bytes(b"\xff.trace")),
        )
        .unwrap();
        fs::rename(record(2), output.join("target")).unwrap();
        symlink("target", record(2)).unwrap();
        let scan = || records(root.path(), &builds, Some(since), String::new());
        let found = scan().unwrap();
        assert_eq!(
            found.iter().map(|row| &row.1).collect::<Vec<_>>(),
            keys[2..].iter().collect::<Vec<_>>()
        );

        fs::write(record(63), format!("{valid}{}!", " ".repeat(65536))).unwrap();
        assert!(matches!(scan(), Err(Error::Json { .. })));
        fs::write(record(63), "{").unwrap();
        assert_eq!(scan().unwrap().len(), 61);
    }

    #[test]
    fn an_output_lake_unpacked_from_an_archive_is_no_build_of_this_checkout() {
        let outputs = tempfile::tempdir().unwrap();
        let package = outputs.path().join("demo");
        fs::create_dir_all(&package).unwrap();
        // As on the production floor: Lake's record of a module it unpacked
        // names the archive beside the unpacked files, or is the archive.
        for (input, data) in [
            (
                "00000000000000aa",
                r#"{"o": ["1111111111111111.olean"], "l": "2222222222222222.ltar"}"#,
            ),
            ("00000000000000bb", r#""3333333333333333.ltar""#),
            ("00000000000000cc", r#"{"o": ["4444444444444444.olean"]}"#),
        ] {
            fs::write(
                package.join(format!("{input}.json")),
                format!(r#"{{"service": null, "data": {data}}}"#),
            )
            .unwrap();
        }
        let (_root, builds) =
            checkout(&["00000000000000aa", "00000000000000bb", "00000000000000cc"]);
        let found = records(outputs.path(), &builds, None, String::new()).unwrap();
        assert_eq!(
            found
                .into_iter()
                .map(|(_, input, _)| input)
                .collect::<Vec<_>>(),
            ["00000000000000cc"]
        );
    }

    #[test]
    fn an_output_the_pool_served_is_no_build_of_this_checkout() {
        let outputs = tempfile::tempdir().unwrap();
        let package = outputs.path().join("demo");
        fs::create_dir_all(&package).unwrap();
        // Lake rewrote both records, as when it unpacks or packs an archive.
        let record = r#"{"service": null, "data": {"o": ["1111111111111111.olean"]}}"#;
        for input in ["00000000000000aa", "00000000000000bb"] {
            fs::write(package.join(format!("{input}.json")), record).unwrap();
        }
        let (_root, builds) = checkout(&["00000000000000aa", "00000000000000bb"]);
        let served = "demo\t00000000000000aa\n".to_owned();
        let found = records(outputs.path(), &builds, None, served).unwrap();
        assert_eq!(
            found
                .into_iter()
                .map(|(_, input, _)| input)
                .collect::<Vec<_>>(),
            ["00000000000000bb"]
        );
    }

    #[test]
    fn served_rows_subtract_only_exact_pairs_and_keep_trace_order() {
        let zero = "0000000000000000";
        let low = "000000000000000a";
        let high = "ffffffffffffffff";
        let (_first, mut builds) = checkout(&[high, zero, zero]);
        let (_second, more) = checkout(&[low, zero, "000000000000000B", "+00000000000000c"]);
        builds.extend(more);
        builds.push(("alpha".into(), builds[0].1.clone()));
        let outputs = tempfile::tempdir().unwrap();
        for package in ["demo", "alpha"] {
            let dir = outputs.path().join(package);
            fs::create_dir(&dir).unwrap();
            for input in [zero, low, high, "000000000000000b", "000000000000000c"] {
                fs::write(dir.join(format!("{input}.json")), "{}").unwrap();
            }
        }
        // Even a broken output must not be read if the pool served it.
        fs::write(outputs.path().join(format!("alpha/{high}.json")), "{]").unwrap();
        let log = format!(
            "demo\t{zero}\r\ndemo\t{zero}\nother\t{low}\ndemo\t{low}\textra\n\
             demo\t000000000000000A\ndemo\t+00000000000000a\ndemo\ta\n\
             demo\tFFFFFFFFFFFFFFFF\nmalformed\nalpha\t{high}"
        );
        let found = records(outputs.path(), &builds, None, log).unwrap();
        let keys = found
            .iter()
            .map(|(package, input, _)| (package.as_str(), input.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(keys, [("alpha", zero), ("demo", low), ("demo", high)]);
    }

    #[test]
    fn missing_served_log_is_empty_but_invalid_utf8_fails() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("served");
        assert!(served(&path).unwrap().is_empty());
        fs::write(&path, b"demo\t000000000000000a\n\xff").unwrap();
        assert!(matches!(
            served(&path),
            Err(Error::Io { operation, source }) if operation == format!("read {}", path.display())
                && source.kind() == std::io::ErrorKind::InvalidData
        ));
    }

    #[test]
    fn a_conflict_keeps_the_pools_output_publishes_the_rest_and_the_next_put_finds_nothing() {
        let cache = tempfile::tempdir().unwrap();
        let artifacts = cache.path().join("artifacts");
        let package = cache.path().join("outputs/demo");
        fs::create_dir_all(&artifacts).unwrap();
        fs::create_dir_all(&package).unwrap();
        let named = |bytes: &[u8]| format!("{:016x}.olean", crate::lake_hash::of(bytes));
        let inputs = ["00000000000000aa", "00000000000000bb", "00000000000000cc"];
        for input in inputs {
            let bytes = format!("built {input}").into_bytes();
            let name = named(&bytes);
            fs::write(artifacts.join(&name), &bytes).unwrap();
            let record = serde_json::json!({"service": null, "data": name});
            fs::write(package.join(format!("{input}.json")), record.to_string()).unwrap();
        }
        // The pool holds another build of `bb`, with other bytes.
        let kv = MemoryKv::default().into_dyn();
        let blobs = crate::pool::blobs(kv.clone(), "scope").unwrap();
        let bytes = b"another build".to_vec();
        let name = named(&bytes);
        let path = cache.path().join(&name);
        fs::write(&path, &bytes).unwrap();
        let (cid, _) = crate::blobs::hash_artifact(&name, &path).unwrap();
        blobs.put_file(&cid, &path).unwrap();
        let incumbent = Entry {
            record: serde_json::json!({"service": null, "data": name}),
            artifacts: BTreeMap::from([(name, cid.to_string())]),
        };
        let conflicted = key("scope", "demo", "00000000000000bb").unwrap();
        kv.put(
            conflicted.as_bytes(),
            Bytes::from(encode(&incumbent).unwrap()),
        )
        .unwrap();
        let (root, builds) = checkout(&inputs);
        let outputs = cache.path().join("outputs");
        let found = records(&outputs, &builds, None, String::new()).unwrap();
        let (outcomes, entries) = publish(cache.path(), kv.clone(), "scope", found).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|e| e.input != "00000000000000bb"));
        assert_eq!(outcomes.len(), 3);
        assert_eq!(outcomes[0].2, Published::Created);
        assert_eq!(outcomes[1].2, Published::Conflict(conflicted.clone()));
        assert_eq!(outcomes[2].2, Published::Created);
        for input in ["00000000000000aa", "00000000000000cc"] {
            let published = key("scope", "demo", input).unwrap();
            assert!(kv.get(published.as_bytes()).unwrap().is_some());
        }
        assert_eq!(
            kv.get(conflicted.as_bytes()).unwrap().unwrap().as_ref(),
            encode(&incumbent).unwrap()
        );
        // The put succeeds, so it dates the marker at its read, and the
        // checkout's next put finds nothing left to publish.
        let project = Project {
            root: root.path().to_owned(),
            repository: "o/r".into(),
            workspace: String::new(),
            record: root.path().join("record"),
            lean: crate::toolchain::Lean::default(),
        };
        published(&project, std::time::SystemTime::now()).unwrap();
        let since = fs::metadata(started_marker(&project))
            .and_then(|marker| marker.modified())
            .unwrap();
        assert!(
            records(&outputs, &builds, Some(since), String::new())
                .unwrap()
                .is_empty()
        );
    }

    /// A host whose Lake built `inputs` in a checkout of `demo`: its cache,
    /// its checkout and what `put` finds there. The artifact of each input
    /// in `lost` is gone from the cache.
    fn built_on_a_host(inputs: &[&str], lost: &[&str]) -> (tempfile::TempDir, Project, Built) {
        let host = tempfile::tempdir().unwrap();
        let cache = host.path().join("cache");
        let package = cache.join("outputs/demo");
        fs::create_dir_all(cache.join("artifacts")).unwrap();
        fs::create_dir_all(&package).unwrap();
        let root = host.path().join("checkout");
        let lib = root.join(".lake/build/lib/lean/Demo");
        fs::create_dir_all(&lib).unwrap();
        for input in inputs {
            let bytes = format!("built {input}").into_bytes();
            let name = format!("{:016x}.olean", crate::lake_hash::of(&bytes));
            if !lost.contains(input) {
                fs::write(cache.join("artifacts").join(&name), &bytes).unwrap();
            }
            let record = serde_json::json!({"service": null, "data": name});
            fs::write(package.join(format!("{input}.json")), record.to_string()).unwrap();
            fs::write(
                lib.join(format!("{input}.trace")),
                format!(r#"{{"depHash": "{input}"}}"#),
            )
            .unwrap();
        }
        let builds = vec![("demo".to_owned(), root.join(".lake/build"))];
        let found = records(&cache.join("outputs"), &builds, None, String::new()).unwrap();
        let project = Project {
            record: root.join("record"),
            root,
            repository: "o/r".into(),
            workspace: String::new(),
            lean: crate::toolchain::Lean::default(),
        };
        (host, project, found)
    }

    #[test]
    fn output_reports_keep_object_order_and_validate_before_replacing() {
        let (_host, project, _) = built_on_a_host(&[], &[]);
        let path = report_path(&project);
        report(&project, "os/tool", &[]).unwrap();
        assert_eq!(fs::read(&path).unwrap(), br#"{"outputs":[]}"#);

        let mut rows = Vec::new();
        let mut expected = Vec::new();
        for (i, (status, outcome)) in [
            (Published::Created, "created"),
            (Published::Held, "held"),
            (Published::Incomplete, "incomplete"),
            (Published::Conflict("other".into()), "conflict"),
        ]
        .into_iter()
        .enumerate()
        {
            let package = if i == 0 { "long-package" } else { "p" };
            let input = format!("{:016x}", 3 - i);
            expected.push(serde_json::json!({
                "package": package, "input": input,
                "key": format!("lake/os/tool/out/{package}/{input}.json"), "outcome": outcome,
            }));
            rows.push((package.to_owned(), input, status));
        }
        let bytes = encode(&serde_json::json!({"outputs": expected})).unwrap();
        report(&project, "os/tool", &rows).unwrap();
        assert_eq!(fs::read(&path).unwrap(), bytes);
        rows.push(("p".into(), "bad".into(), Published::Held));
        assert!(report(&project, "os/tool", &rows).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn retrying_with_other_diagnostics_keeps_the_first_record_in_the_snapshot() {
        let input = "00000000000000aa";
        let (host, _, mut found) = built_on_a_host(&[input], &[]);
        let cache = host.path().join("cache");
        let pool = MemoryKv::default().into_dyn();
        found[0].2["log"] = serde_json::json!([{"message": "first"}]);
        let (_, first) = publish(&cache, pool.clone(), "scope", found.clone()).unwrap();
        found[0].2["log"] = serde_json::json!([{"message": "retry"}]);
        let (outputs, held) = publish(&cache, pool, "scope", found).unwrap();
        assert_eq!(
            outputs,
            [("demo".to_owned(), input.to_owned(), Published::Held)]
        );
        assert_eq!(first[0].record["log"][0]["message"], "first");
        assert_eq!(held[0], first[0]);
    }

    #[test]
    fn a_retry_preserves_the_winners_exact_numbers_even_when_values_compare_equal() {
        let (host, _, mut found) = built_on_a_host(&["00000000000000aa"], &[]);
        let cache = host.path().join("cache");
        let pool = MemoryKv::default().into_dyn();
        found[0].2["log"] = serde_json::json!([{"offset": -0.0}]);
        let first = encode(&found[0].2).unwrap();
        publish(&cache, pool.clone(), "scope", found.clone()).unwrap();
        found[0].2["log"] = serde_json::json!([{"offset": 0.0}]);
        assert_ne!(first, encode(&found[0].2).unwrap());
        let (_, held) = publish(&cache, pool, "scope", found).unwrap();
        assert_eq!(encode(&held[0].record).unwrap(), first);
    }

    #[test]
    fn a_local_pool_takes_only_complete_outputs_and_serves_them_without_a_map() {
        const SCOPE: &str = "linux-x86_64/s";
        let inputs = ["00000000000000aa", "00000000000000bb", "00000000000000cc"];
        let (host, project, found) = built_on_a_host(&inputs, &["00000000000000bb"]);
        let directory = tempfile::tempdir().unwrap();
        let pool = crate::storage::directory_pool(directory.path().to_owned());
        let cache = host.path().join("cache");
        let (outcomes, entries) = publish(&cache, pool.clone(), SCOPE, found).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|e| e.input != inputs[1]));
        assert_eq!(
            outcomes
                .iter()
                .map(|(_, _, output)| output)
                .collect::<Vec<_>>(),
            [
                &Published::Created,
                &Published::Incomplete,
                &Published::Created
            ]
        );
        report(&project, SCOPE, &outcomes).unwrap();
        let key = |input: &str| key(SCOPE, "demo", input).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fs::read(report_path(&project)).unwrap())
                .unwrap(),
            serde_json::json!({"outputs": [
                {"package": "demo", "input": inputs[0], "key": key(inputs[0]), "outcome": "created"},
                {"package": "demo", "input": inputs[1], "key": key(inputs[1]), "outcome": "incomplete"},
                {"package": "demo", "input": inputs[2], "key": key(inputs[2]), "outcome": "created"},
            ]})
        );
        // The pool holds the two complete outputs and their artifacts, and
        // nothing else: no part of the incomplete one, and no staged file.
        let held = files(directory.path());
        assert_eq!(held.len(), 4, "{:?}", held.keys());
        for input in [inputs[0], inputs[2]] {
            assert!(held.contains_key(&key(input)));
        }
        assert!(
            held.keys()
                .all(|key| key.starts_with("lake/linux-x86_64/s/out/demo/")
                    || key.starts_with("lake/linux-x86_64/s/cas/sha2-256/")),
            "{:?}",
            held.keys()
        );
        // Another host's build of the same outputs fills a pool with the
        // same bytes, and a repeated put changes nothing.
        let (other, _, other_found) = built_on_a_host(&[inputs[2], inputs[0]], &[]);
        let second = tempfile::tempdir().unwrap();
        let second_pool = crate::storage::directory_pool(second.path().to_owned());
        let other_cache = other.path().join("cache");
        publish(&other_cache, second_pool, SCOPE, other_found.clone()).unwrap();
        assert_eq!(files(second.path()), held);
        assert_eq!(
            publish(&other_cache, pool.clone(), SCOPE, other_found)
                .unwrap()
                .0
                .into_iter()
                .map(|(_, _, output)| output)
                .collect::<Vec<_>>(),
            [Published::Held, Published::Held]
        );
        assert_eq!(files(directory.path()), held);

        // A fresh host's Lake asks its `curl` stand-in, which answers from
        // the pool with no map naming the input.
        let fresh = tempfile::tempdir().unwrap();
        let artifacts = fresh.path().join("artifacts");
        let outputs = fresh.path().join("outputs/demo");
        fs::create_dir_all(&artifacts).unwrap();
        fs::create_dir_all(&outputs).unwrap();
        let artifacts = artifacts.canonicalize().unwrap();
        let served = fresh.path().join("record/served");
        let ask = |input: &str| Request {
            scope: SCOPE.to_owned(),
            index: None,
            args: ["-s", "-S", "-f", "-o"]
                .into_iter()
                .map(str::to_owned)
                .chain([
                    outputs
                        .join(format!("{input}.json"))
                        .to_str()
                        .unwrap()
                        .to_owned(),
                    "-L".to_owned(),
                    format!("{}/o/{SCOPE}/demo/{input}.json", crate::restore::BASE),
                ])
                .collect(),
        };
        let hit = answer(Pool::Local(&pool), &ask(inputs[0]), &artifacts, &served).unwrap();
        assert_eq!((hit.code, hit.stderr.as_str()), (0, ""));
        let record: serde_json::Value =
            json(&fs::read(outputs.join(format!("{}.json", inputs[0]))).unwrap()).unwrap();
        let name = record["data"].as_str().unwrap();
        assert_eq!(
            fs::read(artifacts.join(name)).unwrap(),
            format!("built {}", inputs[0]).into_bytes()
        );
        // The incomplete output and an unknown input are misses, which
        // write nothing.
        for input in [inputs[1], "00000000000000dd"] {
            assert_eq!(
                answer(Pool::Local(&pool), &ask(input), &artifacts, &served)
                    .unwrap()
                    .code,
                22
            );
            assert!(!outputs.join(format!("{input}.json")).exists());
        }
        assert_eq!(fs::read_dir(&artifacts).unwrap().count(), 1);
        // The served list says what the next put need not publish.
        assert_eq!(
            fs::read_to_string(&served).unwrap(),
            format!("demo\t{}\n", inputs[0])
        );
        assert_eq!(served_lines(&served).unwrap(), 1);
        assert_eq!(served_lines(&fresh.path().join("none")).unwrap(), 0);
    }

    #[test]
    fn a_miss_skips_staging_but_an_empty_hit_needs_a_file() {
        let dir = tempfile::tempdir().unwrap();
        // A regular file in place of the staging directory makes even an
        // attempt to create a temporary observable, regardless of permissions.
        let path = dir.path().join("not-a-directory");
        fs::write(&path, b"").unwrap();
        let blobs = crate::pool::blobs(MemoryKv::default().into_dyn(), "linux-x86_64/s").unwrap();
        let stage = Staging::plain(path.clone(), blobs);
        let name = format!("{:016x}.olean", crate::lake_hash::of(b""));
        let cid = Sha256::of(b"");
        assert!(
            stage
                .stage(&name, &cid.to_string(), None)
                .unwrap()
                .is_none()
        );
        assert!(stage.stage_snapshot(&name, &cid, 0).unwrap().is_none());
        // A successful zero-byte read also writes nothing to the buffer,
        // but it must try to stage the file and report the I/O error.
        stage.blobs.put_file(&cid, &path).unwrap();
        assert!(matches!(
            stage.stage_snapshot(&name, &cid, 0),
            Err(Error::Io { .. })
        ));
        assert!(matches!(
            stage.stage(&name, &cid.to_string(), None),
            Err(Error::Io { .. })
        ));
    }

    #[test]
    fn download_tails_are_private_across_nested_reads_misses_and_errors() {
        let dir = tempfile::tempdir().unwrap();
        let name = |bytes: &[u8]| format!("{:016x}.olean", crate::lake_hash::of(bytes));
        let bytes = b"first second third last";
        let staged = stage_download(dir.path(), &name(bytes), 8, true, |out| {
            out.write_all(&bytes[..6]).unwrap();
            let nested = stage_download(dir.path(), &name(b"nested"), 32, true, |inner| {
                inner.write_all(b"nested").unwrap();
                Ok(Some(6))
            })?
            .unwrap();
            assert_eq!(fs::read(nested.path()).unwrap(), b"nested");
            out.write_all(&bytes[6..8]).unwrap();
            out.write_all(&bytes[8..11]).unwrap();
            out.flush().unwrap();
            out.write_all(&bytes[11..19]).unwrap();
            out.write_all(&bytes[19..]).unwrap();
            Ok(Some(bytes.len() as u64))
        })
        .unwrap()
        .unwrap();
        assert_eq!(fs::read(staged.path()).unwrap(), bytes);
        drop(staged);

        // Reuse the allocation but not its previous limit or any bytes,
        // including those left by a read that never returned a length.
        for fail in [false, true] {
            let result = stage_download(dir.path(), &name(bytes), 4, true, |out| {
                out.write_all(b"bad").unwrap();
                if fail {
                    Err(invalid("interrupted download"))
                } else {
                    Ok(None)
                }
            });
            if fail {
                assert!(result.is_err());
            } else {
                assert!(result.unwrap().is_none());
            }
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
            let empty = stage_download(dir.path(), &name(b""), 4, true, |_| Ok(Some(0)))
                .unwrap()
                .unwrap();
            assert_eq!(empty.as_file().metadata().unwrap().len(), 0);
        }
    }

    #[test]
    fn socket_scratch_checks_prefix_and_tail_even_when_full_or_spilled() {
        let dir = tempfile::tempdir().unwrap();
        // Concurrent eager installs can occupy all the process-wide slots.
        let pool = buffers();
        let start = || ArtifactFile::new(dir.path(), Some(&pool));
        let bytes = vec![17; SCRATCH_BYTES + 13];
        let name = format!("{:016x}.olean", crate::lake_hash::of(&bytes));
        let len = bytes.len() as u64;
        for split in [SCRATCH_BYTES, SCRATCH_BYTES + 1] {
            let mut staged = start();
            staged.write_all(&bytes[..16_385]).unwrap();
            assert!(staged.file.is_none());
            staged.write_all(&bytes[16_385..split]).unwrap();
            assert_eq!(staged.file.is_some(), split > SCRATCH_BYTES);
            let checked = staged.finish(&name, len, &bytes[split..]).unwrap();
            assert_eq!(fs::read(checked.path()).unwrap(), bytes);

            let mut staged = start();
            staged.write_all(&bytes[..split]).unwrap();
            let mut tail = bytes[split..].to_vec();
            *tail.last_mut().unwrap() ^= 1;
            assert!(staged.finish(&name, len, &tail).is_err());
        }
        // Flush a short, unaligned prefix, fill the buffer twice more,
        // and make sure the final bytes follow the spilled ones on disk.
        let multiple = (0..2 * SCRATCH_BYTES + 123)
            .map(|i| (i % 251) as u8)
            .collect::<Vec<_>>();
        let large = format!("{:016x}.olean", crate::lake_hash::of(&multiple));
        let mut staged = start();
        staged.write_all(&multiple[..29]).unwrap();
        staged.flush().unwrap();
        let split = multiple.len() - 7;
        staged.write_all(&multiple[29..split]).unwrap();
        let checked = staged
            .finish(&large, multiple.len() as u64, &multiple[split..])
            .unwrap();
        assert_eq!(fs::read(checked.path()).unwrap(), multiple);
        drop(checked);

        // Even if every buffer is tied up, another reader makes progress.
        let mut readers = Vec::new();
        for _ in 0..=SCRATCH_SLOTS {
            let mut staged = start();
            staged.write_all(&bytes[..16_385]).unwrap();
            readers.push(staged);
        }
        let spilled = readers.into_iter().find(|r| r.file.is_some()).unwrap();
        let file = spilled.finish(&name, len, &bytes[16_385..]).unwrap();
        assert_eq!(fs::read(file.path()).unwrap(), bytes);
        drop(file);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        let idle = pool.lock().unwrap();
        assert_eq!(idle.len(), SCRATCH_SLOTS);
        assert!(idle.iter().all(Vec::is_empty));
    }

    #[test]
    fn a_buffered_socket_body_must_match_both_hashes_through_the_last_byte() {
        let pool = tempfile::tempdir().unwrap();
        let (server, kv) = test_bucket(pool.path());
        let dir = tempfile::tempdir().unwrap();
        let blobs = crate::pool::blobs(kv.clone(), "linux-x86_64/s").unwrap();
        let mut bytes = vec![7; 200_001];
        let cid = Sha256::of(&bytes);
        let path = pool.path().join("source");
        fs::write(&path, &bytes).unwrap();
        blobs.put_file(&cid, &path).unwrap();
        let stage = Staging::plain(dir.path().into(), blobs);
        let read =
            |name: &str| stage.stage(name, &cid.to_string(), Some((&kv, &AtomicUsize::new(1))));
        let name = format!("{:016x}.olean", crate::lake_hash::of(&bytes));
        let file = read(&name).unwrap().unwrap();
        assert_eq!(fs::read(file.path()).unwrap(), bytes);
        drop(file);

        *bytes.last_mut().unwrap() ^= 1;
        let changed = format!("{:016x}.olean", crate::lake_hash::of(&bytes));
        assert!(
            read(&changed)
                .unwrap_err()
                .to_string()
                .contains("Lake hash")
        );
        let key = server.writes.lock().unwrap()[0].clone();
        let object = pool.path().join(key.trim_start_matches('/'));
        fs::write(object, zstd::encode_all(&bytes[..], 1).unwrap()).unwrap();
        let error = read(&changed).unwrap_err();
        assert!(error.to_string().contains("failed its hash check"));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_late_cas_mismatch_removes_the_spilled_file() {
        let dir = tempfile::tempdir().unwrap();
        let artifacts = dir.path().join("artifacts");
        fs::create_dir(&artifacts).unwrap();
        let pool = dir.path().join("pool");
        let kv = crate::storage::directory_pool(pool.clone());
        let blobs = crate::pool::blobs(kv, "linux-x86_64/s").unwrap();
        let mut bytes = vec![7; 200_001];
        let cid = Sha256::of(&bytes);
        let path = dir.path().join("source");
        fs::write(&path, &bytes).unwrap();
        blobs.put_file(&cid, &path).unwrap();
        // A complete frame and a matching Lake name, but the final byte
        // differs from the one addressed by the CID.
        *bytes.last_mut().unwrap() ^= 1;
        let name = format!("{:016x}.olean", crate::lake_hash::of(&bytes));
        let key = files(&pool).into_keys().next().unwrap();
        fs::write(pool.join(key), zstd::encode_all(&bytes[..], 1).unwrap()).unwrap();
        let stage = Staging::plain(artifacts.clone(), blobs);
        let err = stage.stage(&name, &cid.to_string(), None).unwrap_err();
        assert!(err.to_string().contains("failed its hash check"));
        assert_eq!(fs::read_dir(artifacts).unwrap().count(), 0);
    }

    #[test]
    fn buffered_and_streamed_files_require_both_digests_before_placement() {
        let dir = tempfile::tempdir().unwrap();
        let artifacts = dir.path().join("artifacts");
        fs::create_dir(&artifacts).unwrap();
        let kv = MemoryKv::default().into_dyn();
        let scope = "linux-x86_64/s";
        let stage = Staging::plain(
            artifacts.clone(),
            crate::pool::blobs(kv.clone(), scope).unwrap(),
        );
        for len in [0, 16_383, 16_384, 65_536, 200_001] {
            let bytes = vec![7; len];
            let name = format!("{:016x}.olean", crate::lake_hash::of(&bytes));
            let path = artifacts.join(&name);
            let built = vec![(
                "demo".to_owned(),
                format!("{len:016x}"),
                serde_json::json!({"data": name}),
            )];
            fs::write(&path, &bytes).unwrap();
            for outcome in [Published::Created, Published::Held] {
                let (published, entries) =
                    publish(dir.path(), kv.clone(), scope, built.clone()).unwrap();
                assert_eq!(published.len(), 1);
                assert_eq!(published[0].2, outcome);
                assert_eq!(
                    entries[0].artifacts.as_ref(),
                    &[(name.clone(), Sha256::of(&bytes).to_string(), len as u64)]
                );
            }
            fs::remove_file(&path).unwrap();
            let cid = Sha256::of(&bytes).to_string();
            assert!(stage.stage("0000000000000000.olean", &cid, None).is_err());
            assert_eq!(fs::read_dir(&artifacts).unwrap().count(), 0);
            let pending = stage.stage(&name, &cid, None).unwrap().unwrap();
            assert!(!path.exists());
            pending.persist_noclobber(&path).unwrap();
            assert!(path.metadata().unwrap().permissions().readonly());
            assert_eq!(fs::read(&path).unwrap(), bytes);
            fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn a_local_pool_rejects_an_artifact_whose_bytes_changed() {
        const SCOPE: &str = "linux-x86_64/s";
        let input = "00000000000000aa";
        let (host, _project, found) = built_on_a_host(&[input], &[]);
        let directory = tempfile::tempdir().unwrap();
        let pool = crate::storage::directory_pool(directory.path().to_owned());
        let cache = host.path().join("cache");
        publish(&cache, pool.clone(), SCOPE, found.clone()).unwrap();
        // Another artifact's frame under this one's content ID.
        let blob = files(directory.path())
            .into_keys()
            .find(|key| key.contains("/cas/sha2-256/"))
            .unwrap();
        fs::write(
            directory.path().join(&blob),
            zstd::encode_all(&b"other bytes"[..], 1).unwrap(),
        )
        .unwrap();
        let fresh = tempfile::tempdir().unwrap();
        let artifacts = fresh.path().join("artifacts");
        fs::create_dir_all(&artifacts).unwrap();
        let output = fresh.path().join("outputs/demo/output.json");
        for source in [Pool::Local(&pool), Pool::Prefetch(&pool)] {
            let error = serve(source, SCOPE, "demo", input, &output, &artifacts).unwrap_err();
            assert!(error.to_string().contains("failed its hash check"));
            assert!(!output.exists());
            assert_eq!(fs::read_dir(&artifacts).unwrap().count(), 0);
        }
        // Nor does the publisher take a cache file whose bytes are not what
        // its name says.
        let name = fs::read_dir(cache.join("artifacts"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        fs::write(&name, b"torn").unwrap();
        let empty = tempfile::tempdir().unwrap();
        let empty_pool = crate::storage::directory_pool(empty.path().to_owned());
        assert!(publish(&cache, empty_pool, SCOPE, found).is_err());
        assert!(files(empty.path()).is_empty());
    }

    #[test]
    fn a_record_another_build_is_still_writing_is_left_to_it() {
        let outputs = tempfile::tempdir().unwrap();
        let package = outputs.path().join("demo");
        fs::create_dir_all(&package).unwrap();
        fs::write(
            package.join("0123456789abcdef.json"),
            r#"{"service": null, "data": {"o": ["1111111111111111.olean"]}}"#,
        )
        .unwrap();
        fs::write(package.join("0123456789abcde0.json"), "").unwrap();
        fs::write(package.join("0123456789abcde1.json"), r#"{"service": nu"#).unwrap();
        let (_root, builds) = checkout(&[
            "0123456789abcdef",
            "0123456789abcde0",
            "0123456789abcde1",
            "0123456789abcde2",
        ]);
        let found = records(outputs.path(), &builds, None, String::new()).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1, "0123456789abcdef");
        // A malformed record is no write in progress.
        fs::write(package.join("0123456789abcde2.json"), "{]").unwrap();
        assert!(records(outputs.path(), &builds, None, String::new()).is_err());
    }

    fn test_bucket(root: &Path) -> (support::Server, Arc<covalence_kv_s3::S3Kv>) {
        use covalence_kv_s3::{Credentials, S3Kv};
        let server = support::Server::new(root);
        let kv = Arc::new(
            S3Kv::new(
                &server.endpoint,
                "us-east-1",
                "s3://bucket".parse().unwrap(),
                Credentials::new("test-key", "test-secret"),
            )
            .unwrap()
            .concurrency(storage::PARTS),
        );
        (server, kv)
    }

    #[test]
    fn small_streams_share_upload_capacity_without_using_a_large_slot() {
        let slots = LargeTransfers::default();
        let commit = slots.acquire();
        assert!(slots.for_stream(SHARED_UPLOAD_BYTES).is_none());
        let stream = slots.for_stream(SHARED_UPLOAD_BYTES + 1).unwrap();
        assert_eq!(*slots.busy.lock().unwrap(), 2);
        drop(stream);
        assert_eq!(*slots.busy.lock().unwrap(), 1);
        drop(commit);
        assert_eq!(*slots.busy.lock().unwrap(), 0);
    }

    #[test]
    fn a_publisher_reuses_only_drained_buffers_without_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"first").unwrap();
        let open = || fs::File::open(&path).unwrap();
        with_artifact_reader(open(), u64::MAX, false, |reader| {
            assert_eq!(reader.capacity(), 128 * 1024);
            assert_eq!(reader.fill_buf().unwrap(), b"first");
            // Returning successfully before consuming the read-ahead must
            // not put a partially read file back into circulation.
            Ok(())
        })
        .unwrap();
        assert!(READER.take().is_none());
        fs::write(&path, b"second").unwrap();
        with_artifact_reader(open(), u64::MAX, false, |reader| {
            assert_eq!(reader.fill_buf().unwrap(), b"second");
            reader.consume(6);
            Ok(())
        })
        .unwrap();
        let idle = READER.take().unwrap();
        assert!(idle.get_ref().0.is_none());
        READER.set(Some(idle));
        // A smaller file on the same worker keeps the larger buffer but
        // reads from the newly opened file, even past a stale length.
        fs::write(&path, b"third").unwrap();
        with_artifact_reader(open(), 1, false, |reader| {
            assert_eq!(reader.capacity(), 128 * 1024);
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, b"third");
            Ok(())
        })
        .unwrap();
        with_artifact_reader(open(), u64::MAX, true, |reader| {
            assert_eq!(reader.capacity(), 32 * 1024);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_nested_read_failure_leaves_the_outer_constituent_intact() {
        let dir = tempfile::tempdir().unwrap();
        let outer = dir.path().join("outer");
        let inner = dir.path().join("inner");
        fs::write(&outer, b"outer").unwrap();
        fs::write(&inner, b"inner").unwrap();
        with_artifact_reader(fs::File::open(outer).unwrap(), 5, true, |reader| {
            assert_eq!(reader.fill_buf().unwrap(), b"outer");
            reader.consume(1);
            let error = with_artifact_reader(fs::File::open(inner).unwrap(), 5, true, |nested| {
                assert_eq!(nested.fill_buf().unwrap(), b"inner");
                Err::<(), _>(invalid("failed nested read"))
            });
            assert!(error.is_err());
            assert!(READER.take().is_none());
            assert_eq!(reader.fill_buf().unwrap(), b"uter");
            reader.rewind().unwrap();
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, b"outer");
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn streamed_constituents_are_rewound_for_upload_and_rechecked_to_eof_on_retry() {
        let limit = SHARED_UPLOAD_BYTES as usize;
        check_streamed_constituent(None, limit + 1);
        let slots = LargeTransfers::default();
        check_streamed_constituent(Some(&slots), limit);
        check_streamed_constituent(Some(&slots), limit + 1);
    }

    fn check_streamed_constituent(large: Option<&LargeTransfers>, len: usize) {
        let cache = tempfile::tempdir().unwrap();
        let artifacts = cache.path().join("artifacts");
        fs::create_dir(&artifacts).unwrap();
        let bytes = vec![42; len];
        let name = format!("{:016x}.art", crate::lake_hash::of(&bytes));
        let path = artifacts.join(&name);
        fs::write(&path, &bytes).unwrap();
        let blobs = crate::pool::blobs(MemoryKv::default().into_dyn(), "test").unwrap();
        let mut files = Transfers::default();
        assert!(
            files
                .upload(cache.path(), &blobs, vec![name.clone()], large, &[])
                .unwrap()
        );
        let mut stored = Vec::new();
        blobs.get_to(&Sha256::of(&bytes), &mut stored).unwrap();
        assert_eq!(stored, bytes);

        let entry = Entry {
            record: serde_json::json!({"data": name}),
            artifacts: std::mem::take(&mut files.artifacts),
        };
        let verify = || {
            normalized::entry(&entry, "0123456789abcdef", |name, writer| {
                files.load(cache.path(), name, writer, large.is_some())
            })
        };
        verify().unwrap();
        // Lose just the last byte, then grow beyond the measured length.
        fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
        assert!(verify().unwrap_err().to_string().contains("does not hash"));
        fs::write(&path, &bytes).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"extra")
            .unwrap();
        assert!(verify().unwrap_err().to_string().contains("does not hash"));
    }

    #[test]
    fn cold_outputs_only_speculate_within_the_small_file_budget() {
        let bucket = tempfile::tempdir().unwrap();
        let (server, kv) = test_bucket(bucket.path());
        let cache = tempfile::tempdir().unwrap();
        let artifacts = cache.path().join("artifacts");
        fs::create_dir(&artifacts).unwrap();
        let mut names = Vec::new();
        for byte in 0..4 {
            let bytes = vec![byte; 20 * 1024];
            let name = format!("{:016x}.art", crate::lake_hash::of(&bytes));
            fs::write(artifacts.join(&name), bytes).unwrap();
            names.push(name);
        }
        names.sort();
        let put = |input: &str, files: &[String]| {
            let record = serde_json::json!({"data": files});
            let batch = vec![("demo".into(), input.into(), record)];
            publish(cache.path(), kv.clone(), "test", batch)
        };
        let statuses = || {
            std::mem::take(&mut *server.conditional_writes.lock().unwrap())
                .into_iter()
                .filter_map(|(path, status)| path.contains("/cas/").then_some(status))
                .collect::<Vec<_>>()
        };
        // Preload the last two. After two misses the third file should
        // lose its conditional PUT, but the fourth no longer fits.
        put("0000000000000001", &names[2..]).unwrap();
        assert_eq!(statuses(), [200, 200]);
        let input = "0000000000000002";
        let (_, first) = put(input, &names).unwrap();
        assert_eq!(statuses(), [200, 200, 412]);
        let (outcomes, retry) = put(input, &names).unwrap();
        assert!(statuses().is_empty());
        assert_eq!(outcomes[0].2, Published::Held);
        assert_eq!(first[0], retry[0]);
    }

    #[test]
    fn bucket_probes_learn_from_creates_and_stop_speculating_on_a_loss() {
        let bucket = tempfile::tempdir().unwrap();
        let (server, kv) = test_bucket(bucket.path());
        let cache = tempfile::tempdir().unwrap();
        let artifacts = cache.path().join("artifacts");
        fs::create_dir(&artifacts).unwrap();
        let mut names = Vec::new();
        for byte in 0..4 {
            let name = format!("{:016x}.art", crate::lake_hash::of(&[byte]));
            fs::write(artifacts.join(&name), [byte]).unwrap();
            names.push(name);
        }
        names.sort();
        let blobs = crate::pool::blobs(kv, "test").unwrap();
        let probes = bucket_probes();
        let upload = |batch: &[String]| {
            let mut files = Transfers::default();
            assert!(
                files
                    .upload(cache.path(), &blobs, batch.to_vec(), None, &probes)
                    .unwrap()
            );
            std::mem::take(&mut *server.conditional_writes.lock().unwrap())
                .into_iter()
                .map(|(_, status)| status)
                .collect::<Vec<_>>()
        };
        assert_eq!(upload(&names[1..]), [200, 200, 200]);
        // Cold hints encounter a warm output. Only its first file pays
        // for a failed conditional write; the following output pays none.
        assert_eq!(upload(&names[1..]), [412]);
        assert!(upload(&names[1..]).is_empty());
        // The warm suffix did not change how we probe a cold prefix.
        // Insert one absent file ahead of the others: the second file
        // now reports the loss, and we still probe everything after it.
        assert_eq!(upload(&names), [200, 412]);
        assert_eq!(upload(&names), [412]);
        // Even a warm hint must not suppress the local check.
        fs::write(artifacts.join(&names[0]), b"bad").unwrap();
        assert!(
            Transfers::default()
                .upload(cache.path(), &blobs, names, None, &probes)
                .is_err()
        );
    }

    #[test]
    fn bucket_publication_keeps_input_order_across_streams_retries_and_gaps() {
        let bucket = tempfile::tempdir().unwrap();
        let (server, kv) = test_bucket(bucket.path());
        let cache = tempfile::tempdir().unwrap();
        let artifacts = cache.path().join("artifacts");
        fs::create_dir(&artifacts).unwrap();
        let mut batch = Built::new();
        for i in 0..2 * BUCKET_PUBLISHERS {
            let len = if i % 2 == 0 { BUFFER_BYTES + 1 } else { 1 };
            let bytes = vec![i as u8; len as usize];
            let name = format!("{:016x}.art", crate::lake_hash::of(&bytes));
            if i % 3 != 0 {
                fs::write(artifacts.join(&name), bytes).unwrap();
            }
            let record = serde_json::json!({"data":name});
            batch.push(("demo".into(), format!("{i:016x}"), record));
        }
        for expected in [Published::Created, Published::Held] {
            let (outcomes, entries) =
                publish(cache.path(), kv.clone(), "test", batch.clone()).unwrap();
            if expected == Published::Held {
                // One full window must lose before switching, and only
                // the other commits in flight can still attempt PUT.
                let writes = server.conditional_writes.lock().unwrap();
                let lost = writes
                    .iter()
                    .filter(|(key, status)| key.contains("/out/") && *status == 412)
                    .count();
                assert!((LARGE_TRANSFERS..2 * LARGE_TRANSFERS).contains(&lost));
                let reads = server.reads.lock().unwrap();
                let keys = reads
                    .iter()
                    .filter(|key| key.contains("/out/"))
                    .collect::<BTreeSet<_>>();
                assert_eq!(keys.len(), entries.len());
            }
            let mut entries = entries.iter();
            assert_eq!(outcomes.len(), batch.len());
            for (i, (_, input, result)) in outcomes.iter().enumerate() {
                assert_eq!(input, &batch[i].1);
                if i % 3 == 0 {
                    assert_eq!(result, &Published::Incomplete);
                } else {
                    assert_eq!(result, &expected);
                    let entry = entries.next().unwrap();
                    assert_eq!(&entry.input, input);
                    assert_eq!(entry.record, batch[i].2);
                }
            }
            assert!(entries.next().is_none());
        }
    }

    #[test]
    fn corruption_precedes_later_errors_or_missing_files_and_blocks_the_record() {
        let bucket = tempfile::tempdir().unwrap();
        let (server, kv) = test_bucket(bucket.path());
        let cache = tempfile::tempdir().unwrap();
        let artifacts = cache.path().join("artifacts");
        fs::create_dir(&artifacts).unwrap();
        let mut names = Vec::new();
        for byte in 0..5 {
            let name = format!("{:016x}.art", crate::lake_hash::of(&[byte]));
            fs::write(artifacts.join(&name), [byte]).unwrap();
            names.push(name);
        }
        names.sort();
        let input = "0000000000000001";
        // A missing fourth file must not hide earlier corruption behind
        // `Incomplete`, and no later file should be published.
        fs::write(artifacts.join(&names[2]), b"torn").unwrap();
        fs::write(artifacts.join(&names[3]), b"bad").unwrap();
        for missing in [false, true] {
            if missing {
                fs::remove_file(artifacts.join(&names[3])).unwrap();
            }
            let record = serde_json::json!({"data": names});
            let batch = vec![("demo".into(), input.into(), record)];
            let error = publish(cache.path(), kv.clone(), "test", batch)
                .err()
                .unwrap();
            assert!(
                error
                    .to_string()
                    .contains(&format!("{} holds other bytes", names[2]))
            );
            assert!(
                server
                    .writes
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|key| key.contains("/cas/"))
            );
            assert_eq!(server.writes.lock().unwrap().len(), 2);
        }
    }

    #[test]
    fn socket_batches_install_in_order_and_only_complete_records() {
        let bucket = tempfile::tempdir().unwrap();
        let (server, kv) = test_bucket(bucket.path());
        // Two endpoints over one bucket distinguish the helpers' requests.
        let (extra, small) = test_bucket(bucket.path());
        let blobs = crate::pool::blobs(kv.clone(), "test").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let artifacts = tempfile::tempdir().unwrap();
        let output = dir.path().join("out.json");
        let input = "0123456789abcdef";
        let key = key("test", "demo", input).unwrap();
        let mut files = BTreeMap::new();
        for byte in 0..(2 * READ_AHEAD + 2) {
            let bytes = &byte.to_le_bytes();
            let name = format!("{:016x}.art", crate::lake_hash::of(bytes));
            let path = dir.path().join(&name);
            fs::write(&path, bytes).unwrap();
            let (cid, _) = crate::blobs::hash_file(&path).unwrap();
            blobs.put_file(&cid, &path).unwrap();
            files.insert(name, cid.to_string());
        }
        let names = files.keys().cloned().collect::<Vec<_>>();
        let record = serde_json::json!({"data": names, "log": ["keep diagnostics"]});
        let socket = Arc::new(Socket {
            extra: OnceLock::from(Some(small)),
            prefetch: None,
            index: IndexCache::default(),
            kv: kv.clone(),
            artifacts: artifacts.path().into(),
        });
        let read = || {
            let request = socket.clone();
            let pool = Pool::Socket(&request);
            serve(pool, "test", "demo", input, &output, artifacts.path())
        };
        let take = |files: BTreeMap<String, String>| {
            let entry = Entry {
                record: record.clone(),
                artifacts: files,
            };
            kv.put(key.as_bytes(), Bytes::from(encode(&entry).unwrap()))
                .unwrap();
            read()
        };
        let mut expired = files.clone();
        let missing = crate::blobs::cid(&[0; 32]).unwrap();
        expired.insert(names[0].clone(), missing.to_string());
        // Retain every successful claim until all competing callers return.
        let attempts: Vec<_> = (0..MAX_HELPERS * 2)
            .map(|_| {
                let socket = socket.clone();
                std::thread::spawn(move || socket.helper().map(|(slot, _)| slot))
            })
            .collect();
        let mut busy: Vec<_> = attempts
            .into_iter()
            .filter_map(|attempt| attempt.join().unwrap())
            .collect();
        assert_eq!(busy.len(), MAX_HELPERS);
        assert_eq!(HELPERS.load(Ordering::Relaxed), WIDE);
        assert_eq!(EXTRA_HELPERS.load(Ordering::Relaxed), EXTRA);
        let requests = vec![socket.clone(); MAX_HELPERS];
        // No spare slot: an early miss must still read no second file.
        assert!(!take(expired).unwrap());
        let small_reads = || extra.reads.lock().unwrap().len();
        let reads = || server.reads.lock().unwrap().len() + small_reads();
        assert_eq!(reads(), 2);
        // Free just one slot while the socket stays busy.
        drop(busy.pop());
        assert!(!read().unwrap());
        assert_eq!(reads(), 2 + 3); // record and both bodies
        // The miss released the slot. Even an idle socket stages at most
        // one module's worth of files ahead, not the whole record.
        assert!(socket.helper().is_some());
        drop(requests);
        drop(busy);
        assert_eq!(EXTRA_HELPERS.load(Ordering::Relaxed), 0);
        assert!(!read().unwrap());
        assert_eq!(reads(), 2 + 3 + 2 + READ_AHEAD);
        assert_eq!(HELPERS.load(Ordering::Relaxed), 0);
        assert!(!output.exists());
        assert_eq!(fs::read_dir(artifacts.path()).unwrap().count(), 0);
        // Valid CID, wrong Lake filename on the helper. Only the verified
        // first constituent may remain. No staged files or record survive.
        for held in [WIDE, 0] {
            let before = small_reads();
            let wide: Vec<_> = (0..held).map(|_| socket.helper().unwrap()).collect();
            let mut wrong = files.clone();
            wrong.insert(names[1].clone(), files[&names[2]].clone());
            assert!(take(wrong).unwrap_err().to_string().contains("Lake hash"));
            assert_eq!(
                small_reads() - before,
                if held == WIDE { READ_AHEAD } else { 0 }
            );
            assert_eq!(EXTRA_HELPERS.load(Ordering::Relaxed), 0);
            drop(wide);
            assert!(!output.exists());
            assert_eq!(fs::read_dir(artifacts.path()).unwrap().count(), 1);
            let first = artifacts.path().join(&names[0]);
            assert_eq!(
                fs::read(&first).unwrap(),
                fs::read(dir.path().join(&names[0])).unwrap()
            );
            assert_eq!(HELPERS.load(Ordering::Relaxed), 0);
            if held == WIDE {
                fs::remove_file(first).unwrap();
            }
        }
        // Skip local holes in a batch. A later expiry keeps the verified
        // prefix and the existing file but not the successful helpers past it.
        let warm = &names[3];
        fs::hard_link(dir.path().join(warm), artifacts.path().join(warm)).unwrap();
        let mut expired = files.clone();
        expired.insert(names[5].clone(), missing.to_string());
        let before = reads();
        assert!(!take(expired).unwrap());
        assert_eq!(reads() - before, 2 + READ_AHEAD);
        assert!(!output.exists());
        assert_eq!(fs::read_dir(artifacts.path()).unwrap().count(), 5);
        for name in &names[..5] {
            assert!(artifacts.path().join(name).is_file());
        }
        // A successful retry crosses the batch boundary and fetches only
        // what the previous attempts left missing.
        let before = reads();
        assert!(take(files).unwrap());
        assert_eq!(reads() - before, 1 + names.len() - 5);
        assert_eq!(HELPERS.load(Ordering::Relaxed), 0);
        assert_eq!(fs::read(&output).unwrap(), encode(&record).unwrap());
        assert_eq!(server.conditional_writes.lock().unwrap().len(), names.len());
        server
            .deny
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let before = (reads(), server.writes.lock().unwrap().len());
        assert!(read().unwrap());
        assert_eq!(reads(), before.0 + 1); // warm files need only the record
        assert_eq!(server.writes.lock().unwrap().len(), before.1);
    }

    #[test]
    fn lazy_lookup_rejects_wrong_header_before_any_install_including_local_hits() {
        let kv = MemoryKv::default().into_dyn();
        let blobs = crate::pool::blobs(kv.clone(), "test").unwrap();
        let staging = tempfile::tempdir().unwrap();
        let stripped = fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../ltar/tests/fixtures/module.ltar"),
        )
        .unwrap();
        assert_eq!(stripped[4], 0);
        let mut retained = b"LTR4\x01".to_vec();
        retained.extend_from_slice(&0x0123_4567_89ab_cdef_u64.to_le_bytes());
        retained.extend_from_slice(&stripped[5..]);
        let other = b"other output".as_slice();
        let art = format!("{:016x}.art", crate::lake_hash::of(other));
        let mut entry = Entry {
            record: serde_json::json!({"data": {
                "a": art, "l": "1111111111111111.ltar"
            }}),
            artifacts: BTreeMap::new(),
        };
        for (name, bytes) in [
            (art.as_str(), other),
            ("1111111111111111.ltar", retained.as_slice()),
        ] {
            let path = staging.path().join(name);
            fs::write(&path, bytes).unwrap();
            let (cid, _) = crate::blobs::hash_file(&path).unwrap();
            blobs.put_file(&cid, &path).unwrap();
            entry.artifacts.insert(name.to_owned(), cid.to_string());
        }
        let input = "0123456789abcde0";
        kv.put(
            key("test", "demo", input).unwrap().as_bytes(),
            Bytes::from(encode(&entry).unwrap()),
        )
        .unwrap();
        let artifacts = tempfile::tempdir().unwrap();
        let output = staging.path().join("output.json");
        let pool = Pool::Local(&kv);
        let result = serve(pool, "test", "demo", input, &output, artifacts.path());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("contradicting requested input")
        );
        assert!(!output.exists());
        assert_eq!(fs::read_dir(artifacts.path()).unwrap().count(), 0);
        // A warm local archive must not bypass the guard, even if its remote
        // payload expires or differs. Other output files still stay absent.
        fs::write(artifacts.path().join("1111111111111111.ltar"), &retained).unwrap();
        assert!(serve(pool, "test", "demo", input, &output, artifacts.path()).is_err());
        assert!(!output.exists());
        assert!(!artifacts.path().join(&art).exists());
        let matching = "0123456789abcdef";
        kv.put(
            key("test", "demo", matching).unwrap().as_bytes(),
            Bytes::from(encode(&entry).unwrap()),
        )
        .unwrap();
        assert!(serve(pool, "test", "demo", matching, &output, artifacts.path()).unwrap());
        assert!(output.is_file());
        assert!(artifacts.path().join(&art).is_file());
    }

    #[test]
    fn outputs_are_keyed_by_package_and_input_hash() {
        assert_eq!(
            key("linux-x86_64/s", "demo", "0123456789abcdef").unwrap(),
            "lake/linux-x86_64/s/out/demo/0123456789abcdef.json"
        );
        assert!(key("linux-x86_64/s", "demo", "HEAD").is_err());
        assert!(key("linux-x86_64/s", "../demo", "0123456789abcdef").is_err());
    }
}

#[cfg(test)]
mod atomic_tests {
    use super::*;
    use covalence_kv_memory::MemoryKv;
    use covalence_kv_trait::{KvFuture, ready};
    use std::sync::Barrier;

    #[test]
    fn missing_output_folders_still_support_both_placement_modes() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("outputs/demo");
        let path = folder.join("0123456789abcdef.json");
        assert!(install_record(&path, b"first", true).unwrap());
        assert!(!install_record(&path, b"second", true).unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"first");
        assert!(install_record(&path, b"third", false).unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"third");
        assert_eq!(
            path.metadata().unwrap().modified().unwrap(),
            std::time::UNIX_EPOCH
        );
        assert_eq!(fs::read_dir(folder).unwrap().count(), 1);
    }

    #[test]
    fn served_notes_follow_the_current_log_after_removal() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("build/lake-cache");
        let path = folder.join("served");
        note(&path, "demo", "0123456789abcdef").unwrap();
        note(&path, "aux", "0123456789abcdef").unwrap();
        assert_eq!(
            fs::read(&path).unwrap(),
            b"demo\t0123456789abcdef\naux\t0123456789abcdef\n"
        );
        fs::remove_file(&path).unwrap();
        note(&path, "demo", "fedcba9876543210").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"demo\tfedcba9876543210\n");
        fs::remove_dir_all(&folder).unwrap();
        fs::write(&folder, b"blocked").unwrap();
        assert!(note(&path, "demo", "0123456789abcdef").is_err());
        assert!(install_record(&path, b"record", true).is_err());
        assert_eq!(fs::read(&folder).unwrap(), b"blocked");
    }

    fn artifact_entry(byte: u8) -> (Entry, BTreeMap<String, Vec<u8>>) {
        let name = format!("{byte:016x}.o");
        let files = BTreeMap::from([(name.clone(), vec![byte; 32])]);
        let mut hashing = crate::blobs::Hashing::new(Vec::new());
        hashing.write_all(&files[&name]).unwrap();
        let (_, digest, _) = hashing.finish();
        let cid = crate::blobs::cid(&digest).unwrap();
        (
            Entry {
                record: serde_json::json!({"data": name, "log": "first diagnostic"}),
                artifacts: BTreeMap::from([(name, cid.to_string())]),
            },
            files,
        )
    }

    fn upload(blobs: &crate::blobs::Blobs, entry: &Entry, files: &BTreeMap<String, Vec<u8>>) {
        let dir = tempfile::tempdir().unwrap();
        for (name, bytes) in files {
            let path = dir.path().join(name);
            fs::write(&path, bytes).unwrap();
            blobs
                .put_file(&entry.artifacts[name].parse().unwrap(), &path)
                .unwrap();
        }
    }

    fn attempt(
        kv: &dyn Kv,
        blobs: &crate::blobs::Blobs,
        entry: &Entry,
        files: &BTreeMap<String, Vec<u8>>,
    ) -> Result<Published> {
        publish_entry(
            kv,
            blobs,
            "test/output",
            "0123456789abcdef",
            entry.clone(),
            None,
            |name, writer| {
                let bytes = files
                    .get(name)
                    .ok_or_else(|| invalid("missing candidate file"))?;
                writer.write_all(bytes).unwrap();
                Ok(())
            },
        )
        .map(|(outcome, _)| outcome)
    }

    #[test]
    fn only_a_complete_matching_stream_can_publish_an_output() {
        let kv = MemoryKv::default().into_dyn();
        let blobs = crate::pool::blobs(kv.clone(), "test").unwrap();
        let bytes = vec![17; 256 * 1024 + 1];
        let name = format!("{:016x}.olean", crate::lake_hash::of(&bytes));
        let entry = Entry {
            record: serde_json::json!({"data": name}),
            artifacts: BTreeMap::from([(name, Sha256::of(&bytes).to_string())]),
        };
        let publish = |tail: &[u8], fail: bool| {
            publish_entry(
                kv.as_ref(),
                &blobs,
                "key",
                "0123456789abcdef",
                entry.clone(),
                None,
                |_, writer| {
                    for chunk in bytes[..bytes.len() - 1].chunks(8191) {
                        writer.write_all(chunk).unwrap();
                    }
                    writer.write_all(tail).unwrap();
                    if fail {
                        return Err(invalid("late read failure"));
                    }
                    Ok(())
                },
            )
        };
        for tail in [&[][..], &[18], &[17, 0]] {
            assert!(publish(tail, false).is_err());
            assert!(!kv.exists(b"key").unwrap());
        }
        assert!(publish(&[17], true).is_err());
        assert!(!kv.exists(b"key").unwrap());
        assert_eq!(publish(&[17], false).unwrap().0, Published::Created);
    }

    #[test]
    fn a_retry_hint_still_requires_a_conditional_create_or_a_verified_winner() {
        let kv = MemoryKv::default().into_dyn();
        let blobs = crate::pool::blobs(kv.clone(), "test").unwrap();
        let (mut entry, files) = artifact_entry(1);
        let losses = AtomicUsize::new(LARGE_TRANSFERS);
        let publish = |entry| {
            publish_entry(
                kv.as_ref(),
                &blobs,
                "key",
                "0123456789abcdef",
                entry,
                Some(&losses),
                |name, writer| writer.write_all(&files[name]).operation("read candidate"),
            )
        };
        // A miss must create the output and end the run of losses.
        let first = encode(&entry).unwrap();
        assert_eq!(publish(entry.clone()).unwrap().0, Published::Created);
        assert_eq!(losses.load(Ordering::Relaxed), 0);
        losses.store(LARGE_TRANSFERS, Ordering::Relaxed);
        entry.record["log"] = serde_json::json!("other diagnostics");
        let (outcome, winner) = publish(entry.clone()).unwrap();
        assert_eq!(outcome, Published::Held);
        assert_eq!(encode(&winner.unwrap()).unwrap(), first);
        // An invalid incumbent must never turn into a miss or be repaired.
        let mut invalid = entry.clone();
        invalid.artifacts.clear();
        let bad = Bytes::from(encode(&invalid).unwrap());
        kv.put(b"key", bad.clone()).unwrap();
        assert!(publish(entry).unwrap_err().to_string().contains("disagree"));
        assert_eq!(kv.get(b"key").unwrap(), Some(bad));
    }

    #[test]
    fn even_an_exact_retry_checks_constituents_again_for_the_incumbent() {
        let kv = MemoryKv::default().into_dyn();
        let blobs = crate::pool::blobs(kv.clone(), "test").unwrap();
        let (entry, files) = artifact_entry(1);
        let first = encode(&entry).unwrap();
        kv.put(b"key", first.clone().into()).unwrap();
        let mut reads = 0;
        let result = publish_entry(
            kv.as_ref(),
            &blobs,
            "key",
            "0123456789abcdef",
            entry,
            None,
            |name, writer| {
                reads += 1;
                let bytes: &[u8] = if reads == 1 { &files[name] } else { b"changed" };
                writer.write_all(bytes).unwrap();
                Ok(())
            },
        );
        assert!(result.unwrap_err().to_string().contains("does not hash"));
        assert_eq!(reads, 2);
        assert_eq!(kv.get(b"key").unwrap().unwrap().as_ref(), first);
    }

    #[test]
    fn concurrent_equal_outputs_are_idempotent_and_preserve_the_first_record() {
        let kv = MemoryKv::default().into_dyn();
        let blobs = crate::pool::blobs(kv.clone(), "test").unwrap();
        let (entry, files) = artifact_entry(1);
        upload(&blobs, &entry, &files);
        let barrier = Barrier::new(2);
        let mut other = Entry {
            record: entry.record.clone(),
            artifacts: entry.artifacts.clone(),
        };
        other.record["log"] = serde_json::json!("different diagnostic");
        other.record["service"] = serde_json::json!("another route");
        let results = std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                barrier.wait();
                attempt(kv.as_ref(), &blobs, &entry, &files)
            });
            let second = scope.spawn(|| {
                barrier.wait();
                attempt(kv.as_ref(), &blobs, &other, &files)
            });
            (
                first.join().unwrap().unwrap(),
                second.join().unwrap().unwrap(),
            )
        });
        assert_ne!(results.0, results.1);
        let expected = if results.0 == Published::Created {
            &entry
        } else {
            &other
        };
        assert_eq!(
            kv.get(b"test/output").unwrap().unwrap().as_ref(),
            encode(expected).unwrap()
        );
        let before = kv.get(b"test/output").unwrap();
        assert_eq!(
            attempt(kv.as_ref(), &blobs, &other, &files).unwrap(),
            Published::Held
        );
        assert_eq!(kv.get(b"test/output").unwrap(), before);
    }

    #[test]
    fn concurrent_conflicts_keep_the_winner_and_never_replace_it() {
        let kv = MemoryKv::default().into_dyn();
        let blobs = crate::pool::blobs(kv.clone(), "test").unwrap();
        let (entry, files) = artifact_entry(1);
        let (other, other_files) = artifact_entry(2);
        upload(&blobs, &entry, &files);
        upload(&blobs, &other, &other_files);
        let barrier = Barrier::new(2);
        let results = std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                barrier.wait();
                attempt(kv.as_ref(), &blobs, &entry, &files)
            });
            let second = scope.spawn(|| {
                barrier.wait();
                attempt(kv.as_ref(), &blobs, &other, &other_files)
            });
            (
                first.join().unwrap().unwrap(),
                second.join().unwrap().unwrap(),
            )
        });
        let conflict = Published::Conflict("test/output".to_owned());
        let (winner, loser, loser_files) = match results {
            (Published::Created, lost) if lost == conflict => (&entry, &other, &other_files),
            (lost, Published::Created) if lost == conflict => (&other, &entry, &files),
            results => panic!("not one winner and one conflict: {results:?}"),
        };
        let before = kv.get(b"test/output").unwrap();
        assert_eq!(before.as_ref().unwrap().as_ref(), encode(winner).unwrap());
        assert_eq!(
            attempt(kv.as_ref(), &blobs, loser, loser_files).unwrap(),
            conflict
        );
        assert_eq!(kv.get(b"test/output").unwrap(), before);
    }

    #[test]
    fn an_incumbent_of_the_same_content_ids_is_accepted_without_reading_the_pool() {
        let kv = MemoryKv::default().into_dyn();
        let blobs = crate::pool::blobs(kv.clone(), "test").unwrap();
        let (entry, files) = artifact_entry(1);
        let mut incumbent = Entry {
            record: entry.record.clone(),
            artifacts: entry.artifacts.clone(),
        };
        incumbent.record["service"] = serde_json::json!("another route");
        kv.put(b"test/output", Bytes::from(encode(&incumbent).unwrap()))
            .unwrap();
        // `publish` stores the candidate's constituents before this, so the
        // pool holds them; this one compares the local bytes, and a read of
        // the pool, which lacks them here, would fail.
        assert_eq!(
            attempt(kv.as_ref(), &blobs, &entry, &files).unwrap(),
            Published::Held
        );
    }

    struct NoConditionalCreate;
    impl Kv for NoConditionalCreate {
        fn get(&self, _: &[u8]) -> std::result::Result<Option<Bytes>, covalence_kv_trait::Error> {
            panic!("unsupported create must not fall back to reading")
        }
        fn put(&self, _: &[u8], _: Bytes) -> std::result::Result<(), covalence_kv_trait::Error> {
            panic!("unsupported create must not fall back to replacement")
        }
        fn aget<'a>(&'a self, key: &'a [u8]) -> KvFuture<'a, Option<Bytes>> {
            ready(self.get(key))
        }
        fn aput<'a>(&'a self, key: &'a [u8], value: Bytes) -> KvFuture<'a, ()> {
            ready(self.put(key, value))
        }
    }

    #[test]
    fn unsupported_atomic_create_and_missing_incumbent_constituents_fail_closed() {
        let kv = MemoryKv::default().into_dyn();
        let blobs = crate::pool::blobs(kv.clone(), "test").unwrap();
        let (entry, files) = artifact_entry(1);
        assert!(attempt(&NoConditionalCreate, &blobs, &entry, &files).is_err());
        // An incumbent naming other bytes, which vanished from the pool, cannot
        // establish equality.
        let (other, _) = artifact_entry(2);
        let name = entry.artifacts.keys().next().unwrap().clone();
        let mut incumbent = Entry {
            record: entry.record.clone(),
            artifacts: entry.artifacts.clone(),
        };
        incumbent
            .artifacts
            .insert(name, other.artifacts.into_values().next().unwrap());
        kv.put(b"test/output", Bytes::from(encode(&incumbent).unwrap()))
            .unwrap();
        let before = kv.get(b"test/output").unwrap();
        assert!(
            attempt(kv.as_ref(), &blobs, &entry, &files)
                .unwrap_err()
                .to_string()
                .contains("missing")
        );
        assert_eq!(kv.get(b"test/output").unwrap(), before);
    }
}
