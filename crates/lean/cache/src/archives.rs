//! Module archives unpacked in this process, into Lake's artifact cache.
//!
//! Lake restores a module whose cached output is only its `.ltar` by running
//! `leantar` once per module. For the archives an eager restore installs,
//! this tool instead fetches and decodes each one here, writes
//! its files into Lake's artifact directory under the names its trace gives
//! them, and hands Lake the trace's outputs as the mapping. Other artifacts
//! it downloads as they are. Lake then gets only mappings, finds every file in
//! its cache and runs no archiver.
//!
//! Lake's own `cache get` must not place these files: when one mapping names
//! an artifact twice and the file is already in a warm cache, it rewrites the
//! read-only file and fails (lean4 nightly-2026-11-05,
//! `Lake/Config/Cache.lean`, `downloadArtifacts`).

use std::{
    collections::BTreeMap,
    fs, io,
    path::Path,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use covalence_lib_cid::Sha256;
use serde_json::Value;

use crate::{
    blobs::Blobs,
    error::{Error, IoResult, Result, invalid, json},
    local::Directory,
    mapping,
    pool::InstallEntry as Entry,
    storage,
};

// Both directory-pool installs and expansion of already downloaded archives
// contend on one artifact directory, with a decoded module per worker.
// Neither needs extra workers to hide bucket latency.
const DIRECTORY_WORKERS: usize = 8;

// Only stream loose files this wide. An archive can hold a whole module
// in memory until it reaches an unpacker. Sample two ordinary waves in
// Lake hash order. Leave at least five waves of 128 jobs after the sample
// before paying for a barrier and a second worker pool.
const FILE_WORKERS: usize = 128;
const SAMPLE: usize = 2 * storage::ARCHIVE_WORKERS;
const SAMPLE_MIN: usize = SAMPLE + 5 * FILE_WORKERS;
const LARGE_BATCH: usize = 16 * SAMPLE;

fn file_workers(sample: &[(Duration, u64)], jobs: usize) -> usize {
    const MAX_MEAN: u64 = 256 * 1024;
    let slow = |ms| {
        let count = sample
            .iter()
            .filter(|(elapsed, _)| *elapsed >= Duration::from_millis(ms))
            .count();
        count * 10 >= SAMPLE * 9
    };
    let bytes = sample
        .iter()
        .map(|(_, bytes)| *bytes)
        .fold(0u64, u64::saturating_add);
    // Shorter batches have fewer waves to recover the startup cost. Only
    // widen on high latency, and stop at 128 readers even for tiny files.
    let large = jobs >= LARGE_BATCH;
    if bytes > SAMPLE as u64 * MAX_MEAN || !slow(if large { 8 } else { 32 }) {
        return storage::ARCHIVE_WORKERS;
    }
    if !large || !slow(32) {
        return FILE_WORKERS;
    }
    // At high latency, spend the same estimated decoded bytes per wave
    // on more small files. The sample isn't a bound on later file sizes:
    // keep streaming, and never more than double the loose-file pool.
    let mean = bytes.div_ceil(SAMPLE as u64).max(1);
    let budget = FILE_WORKERS as u64 * MAX_MEAN;
    (budget / mean).min(2 * FILE_WORKERS as u64) as usize
}

/// The archive an entry's output is, if it is only one: its name in Lake's
/// cache and its content ID.
fn archive(entry: &Entry) -> Option<(String, &Sha256)> {
    // Only a JSON string can name a lone archive. Don't build a tree for
    // every structured output just to discard it.
    if !entry.output.trim_start().starts_with('"') {
        return None;
    }
    let name: String = serde_json::from_str(&entry.output).ok()?;
    if !name.ends_with(".ltar") {
        return None;
    }
    let i = entry
        .artifacts
        .binary_search_by(|(key, _)| key.cmp(&name))
        .ok()?;
    Some((name, &entry.artifacts[i].1))
}

/// What an eager restore puts in the artifact directory: an archive's files,
/// or one artifact as it is.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Job<'a> {
    Archive(&'a Sha256),
    File(&'a str, &'a Sha256),
}

impl Job<'_> {
    fn needs_transfer(self, directory: &Directory) -> bool {
        match self {
            Self::Archive(_) => true,
            // As with Path::exists, any successful metadata lookup is a hit.
            Self::File(name, _) => directory.try_is_file(name).is_err(),
        }
    }
}

// Don't start a bucket-sized transfer pool just to stat warm files. Probe a
// small prefix inline and return to normal scheduling as soon as there's
// enough work. For a large, mostly warm install, share the remaining lookups
// across a few local workers. Recheck misses at transfer time: another writer
// (including an archive in this batch) may have installed the file by then.
fn transfer_jobs<'a>(directory: &Directory, mut jobs: Vec<Job<'a>>) -> Result<Vec<Job<'a>>> {
    // The plan puts archives first. For a sample-sized loose-file install,
    // collect a full sample of misses before keeping an unprobed tail.
    // Stopping after one wave lets local hits hide slow GETs in wave two.
    // Keep the same 25% density cutoff and the shorter scan for other jobs.
    let cutoff = if jobs.len() >= SAMPLE_MIN && matches!(jobs.first(), Some(Job::File(..))) {
        SAMPLE
    } else {
        storage::ARCHIVE_WORKERS
    };
    let batch = 4 * cutoff;
    // Apply the cold cutoff per window, not per worker. Otherwise even a
    // sparse set of misses on a large install sends every hit back through
    // the transfer pool and hides slow reads from the latency sample.
    let scan = |slice: &mut [Job<'a>]| {
        let mut keep = 0;
        let mut misses = 0;
        for i in 0..slice.len() {
            if i % batch == 0 {
                misses = 0;
            }
            if slice[i].needs_transfer(directory) {
                slice[keep] = slice[i];
                keep += 1;
                misses += 1;
                if misses == cutoff {
                    // Leave the unprobed tail to the transfer workers.
                    slice.copy_within(i + 1.., keep);
                    return keep + (slice.len() - i - 1);
                }
            }
        }
        keep
    };
    let head = jobs.len().min(batch);
    let (first, rest) = jobs.split_at_mut(head);
    let mut keep = scan(first);
    if keep >= cutoff || rest.is_empty() {
        jobs.drain(keep..head);
        return Ok(jobs);
    }
    // Compact each disjoint slice in place. Join the retained prefixes in
    // order, with only one length per worker even for very large installs.
    let width = batch.max(rest.len().div_ceil(DIRECTORY_WORKERS));
    let batches = rest.chunks_mut(width).collect();
    let lengths = storage::parallel_owned(DIRECTORY_WORKERS, batches, |_, slice| Ok(scan(slice)))?;
    for (i, len) in lengths.into_iter().enumerate() {
        let start = head + i * width;
        jobs.copy_within(start..start + len, keep);
        keep += len;
    }
    jobs.truncate(keep);
    jobs.shrink_to_fit();
    Ok(jobs)
}

type ArchiveInputs<'a> = BTreeMap<&'a Sha256, Vec<&'a str>>;

fn plan(entries: &BTreeMap<String, Entry>) -> (Vec<Job<'_>>, ArchiveInputs<'_>) {
    let mut files = Vec::new();
    let mut inputs = ArchiveInputs::new();
    let mut previous = None;
    for (input, entry) in entries {
        if let Some((_, cid)) = archive(entry) {
            inputs.entry(cid).or_default().push(input);
        } else if previous != Some(&entry.artifacts) {
            // Several inputs can produce the same set of files. Collapse
            // runs before sorting, but never skip an archive input.
            previous = Some(&entry.artifacts);
            files.extend(entry.artifacts.iter().map(|link| {
                let prefix = link
                    .0
                    .as_bytes()
                    .first_chunk()
                    .expect("validated Lake hash");
                (u64::from_be_bytes(*prefix), link)
            }));
        }
    }

    // A large restore names hundreds of thousands of files in input-hash
    // order. Sort compact prefixes instead of probing a tree of scattered
    // names for every link. Resolve ties by the full (name, CID) pair:
    // only exact repeats may be dropped.
    files.sort_unstable();
    files.dedup();

    // Each archive needs one job but must check all of its inputs. Keep
    // the original order: archives by CID, then files by name and CID.
    let jobs = inputs
        .keys()
        .copied()
        .map(Job::Archive)
        .chain(
            files
                .into_iter()
                .map(|(_, (name, cid))| Job::File(name, cid)),
        )
        .collect();
    (jobs, inputs)
}

/// Places every artifact `entries` name in `artifacts`, and returns Lake's
/// output descriptor for each entry, by input hash: for an archive, the
/// outputs its trace names; else the entry's own.
///
/// Each archive and each artifact is fetched once, however many entries name
/// it, and a file already in `artifacts` is never rewritten: a cache entry is
/// immutable once written. Lake then needs only the mappings.
pub(crate) fn install(
    blobs: &Blobs,
    artifacts: &Path,
    entries: &BTreeMap<String, Entry>,
) -> Result<BTreeMap<String, String>> {
    let started = Instant::now();
    let (jobs, inputs) = plan(entries);
    if !jobs.is_empty() {
        fs::create_dir_all(artifacts).operation("create Lake artifact directory")?;
    }
    // The store is already open. Use the setting only as a scheduling hint,
    // without resolving the pool path again for each package.
    let workers = if std::env::var_os(storage::POOL_DIR).is_some_and(|dir| !dir.is_empty()) {
        DIRECTORY_WORKERS
    } else {
        storage::ARCHIVE_WORKERS
    };
    let files = jobs.len() - inputs.len();
    let directory = Directory::new(artifacts.to_owned(), files);
    let jobs = if workers > DIRECTORY_WORKERS && files > 0 {
        transfer_jobs(&directory, jobs)?
    } else {
        jobs
    };
    // Reuse the first transfers as a latency and decoded-size sample. Hits
    // count against widening. No extra requests, even on a partial cache.
    let (workers, pending) =
        if workers == storage::ARCHIVE_WORKERS && inputs.is_empty() && jobs.len() >= SAMPLE_MIN {
            let (first, rest) = jobs.split_at(SAMPLE);
            let sample = storage::parallel_with(workers, first, |_, job| {
                let Job::File(name, cid) = job else {
                    unreachable!()
                };
                if !job.needs_transfer(&directory) {
                    return Ok((Duration::ZERO, 0));
                }
                fetch(blobs, artifacts, name, cid)
            })?;
            (file_workers(&sample, jobs.len()), rest)
        } else {
            (workers, jobs.as_slice())
        };
    let split = workers > DIRECTORY_WORKERS && inputs.len() > DIRECTORY_WORKERS;
    // Only archive jobs produce descriptors. Keep those per worker, not a
    // sorted vector of empty results for every loose file in the install.
    let done = with_unpackers(artifacts, split, |unpackers| {
        storage::parallel_fold(workers, pending, |out: &mut Vec<_>, job| {
            match job {
                Job::Archive(cid) => {
                    let descriptor = unpack_one(blobs, artifacts, cid, &inputs[cid], unpackers)?;
                    out.push((*cid, descriptor));
                }
                Job::File(name, cid) => {
                    if job.needs_transfer(&directory) {
                        fetch(blobs, artifacts, name, cid)?;
                    }
                }
            }
            Ok(())
        })
    })?;
    drop(jobs);
    if !directory.current() {
        return Err(invalid("artifact directory changed during installation"));
    }
    let descriptors: BTreeMap<_, _> = done.into_iter().flatten().collect();
    if files > 0 || !descriptors.is_empty() {
        println!(
            "Lake cache: placed {} archives and {} artifacts in {:.1} s",
            descriptors.len(),
            files,
            started.elapsed().as_secs_f64()
        );
    }
    Ok(entries
        .iter()
        .map(|(input, entry)| {
            let output = archive(entry)
                .and_then(|(_, cid)| descriptors.get(cid))
                .unwrap_or(&entry.output);
            (input.clone(), output.clone())
        })
        .collect())
}

/// Return the checked read time and decoded size, excluding final placement.
fn fetch(blobs: &Blobs, artifacts: &Path, name: &str, cid: &Sha256) -> Result<(Duration, u64)> {
    // Share the demand readers' bounded buffers rather than rereading every
    // artifact larger than 64 KiB from disk once its decoded length is known.
    let mut sample = (Duration::ZERO, 0);
    let staged = crate::outputs::stage_download(artifacts, name, 64 * 1024, true, |output| {
        let start = Instant::now();
        // As in snapshot restores, gate large compressed deliveries, not
        // outstanding GETs. Only loose files use this staging writer.
        let len = blobs.read_to(cid, output, None)?;
        sample = (start.elapsed(), len.unwrap_or_default());
        Ok(len)
    })?
    .ok_or_else(|| invalid(format!("{cid} is missing from the pool")))?;
    if let Err(error) = staged.persist_noclobber(artifacts.join(name))
        && error.error.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(error.error).operation("save Lake artifact");
    }
    Ok(sample)
}

/// One verified archive, still compressed in Lake's own format.
struct Download<'a> {
    bytes: Vec<u8>,
    cid: &'a Sha256,
    inputs: &'a [&'a str],
    reply: mpsc::Sender<Result<String>>,
}

// Bucket latency needs many concurrent GETs, but expanding as many modules
// at once multiplies decoder memory and contends on one directory. Keep the
// large allocations on a small set of threads. A rendezvous and a reply per
// archive keep each transfer responsible for just one job until placement
// finishes, including error propagation and result ordering.
fn with_unpackers<'a, T>(
    artifacts: &Path,
    split: bool,
    transfer: impl FnOnce(Option<&mpsc::SyncSender<Download<'a>>>) -> Result<T>,
) -> Result<T> {
    if !split {
        return transfer(None);
    }
    thread::scope(|scope| {
        let (send, receive) = mpsc::sync_channel::<Download<'a>>(0);
        let receive = Arc::new(Mutex::new(receive));
        let mut workers = Vec::new();
        for _ in 0..DIRECTORY_WORKERS {
            let receive = receive.clone();
            workers.push(
                thread::Builder::new()
                    .name("lake-cache-unpack".into())
                    .spawn_scoped(scope, move || {
                        loop {
                            // Release the receiver lock before unpacking.
                            let job = receive.lock().unwrap().recv();
                            let Ok(job) = job else { break };
                            let result =
                                place(artifacts, &job.bytes, &job.cid.to_string(), job.inputs);
                            drop(job.bytes);
                            let _ = job.reply.send(result);
                        }
                    })
                    .operation("start Lake archive unpacker")?,
            );
        }
        // If all unpackers exit unexpectedly, blocked senders must wake up.
        drop(receive);
        let result = transfer(Some(&send));
        drop(send);
        let mut failed = false;
        for worker in workers {
            failed |= worker.join().is_err();
        }
        if failed {
            return Err(Error::Worker);
        }
        result
    })
}

/// Writes an archive's files and returns the outputs its trace names.
fn unpack_one<'a>(
    blobs: &Blobs,
    artifacts: &Path,
    cid: &'a Sha256,
    inputs: &'a [&'a str],
    unpackers: Option<&mpsc::SyncSender<Download<'a>>>,
) -> Result<String> {
    let mut bytes = Vec::new();
    blobs
        .get_to(cid, &mut bytes)?
        .ok_or_else(|| invalid(format!("{cid} is missing from the pool")))?;
    if let Some(unpackers) = unpackers {
        let (reply, answer) = mpsc::channel();
        unpackers
            .send(Download {
                bytes,
                cid,
                inputs,
                reply,
            })
            .map_err(|_| Error::Worker)?;
        answer.recv().map_err(|_| Error::Worker)?
    } else {
        place(artifacts, &bytes, &cid.to_string(), inputs)
    }
}

/// Lake's output descriptor for each row of `rows`, such as an upstream
/// snapshot's mapping, whose output is an archive Lake already downloaded
/// into `artifacts`, after placing that archive's files there. Other rows
/// are left out.
///
/// Lake unpacks such an archive on every build that finds only it, and its
/// `cache get` downloads only archives, so the snapshot is decoded here.
pub(crate) fn expand(
    artifacts: &Path,
    rows: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let started = Instant::now();
    let mut inputs = BTreeMap::<_, Vec<_>>::new();
    for (input, output) in rows {
        if let Some(name) = local_archive(artifacts, output) {
            inputs.entry(name).or_default().push(input.as_str());
        }
    }
    let archives: Vec<_> = inputs.keys().copied().collect();
    let descriptors = storage::parallel_with(DIRECTORY_WORKERS, &archives, |_, name| {
        let path = artifacts.join(name);
        let bytes = fs::read(&path).operation(format!("read {}", path.display()))?;
        place(artifacts, &bytes, name, &inputs[name])
    })?;
    let descriptors: BTreeMap<_, _> = archives.into_iter().zip(descriptors).collect();
    if !descriptors.is_empty() {
        println!(
            "Lake cache: placed the files of {} archives in {:.1} s",
            descriptors.len(),
            started.elapsed().as_secs_f64()
        );
    }
    Ok(rows
        .iter()
        .filter_map(|(input, output)| {
            let descriptor = descriptors.get(local_archive(artifacts, output)?)?;
            Some((input.clone(), descriptor.clone()))
        })
        .collect())
}

/// The archive file in `artifacts` that a Lake output descriptor is, if it
/// is only one archive and Lake downloaded it.
fn local_archive<'a>(artifacts: &Path, output: &'a str) -> Option<&'a str> {
    let name = output.strip_prefix('"')?.strip_suffix('"')?;
    (name.ends_with(".ltar") && mapping::artifact_name(name) && artifacts.join(name).is_file())
        .then_some(name)
}

/// The module stem and the outputs named by its trace, excluding the archive.
fn module_outputs<'a>(
    entry: &'a covalence_lean_ltar::Entry,
    name: &str,
) -> Result<(&'a str, serde_json::Map<String, Value>)> {
    let stem = entry
        .path
        .strip_suffix(".trace")
        .ok_or_else(|| invalid(format!("archive {name} has no module trace")))?;
    let trace: Value = json(&entry.bytes)?;
    let Some(Value::Object(mut outputs)) = trace.get("outputs").cloned() else {
        return Err(invalid(format!("archive {name} names no module outputs")));
    };
    // Lake would resolve the archive too; the files are all it needs.
    outputs.remove("l");
    Ok((stem, outputs))
}

/// The outputs archive `name` holds, without the archive itself.
pub(crate) fn outputs(bytes: &[u8], name: &str) -> Result<serde_json::Map<String, Value>> {
    let trace = covalence_lean_ltar::unpack_trace(bytes, 0).map_err(|source| Error::Archive {
        archive: name.to_owned(),
        source,
    })?;
    module_outputs(&trace, name).map(|(_, outputs)| outputs)
}

/// Writes an archive's files and returns the outputs its trace names.
fn place(artifacts: &Path, bytes: &[u8], name: &str, inputs: &[&str]) -> Result<String> {
    // Check every mapping before sharing this archive's decoded files.
    for input in inputs {
        validate_input(bytes, name, input)?;
    }
    // The input hash goes only into the trace's `depHash`, which Lake does
    // not read here, so one decode serves every input naming the archive.
    let archive = covalence_lean_ltar::unpack(bytes, 0).map_err(|source| Error::Archive {
        archive: name.to_owned(),
        source,
    })?;
    let (stem, outputs) = module_outputs(&archive.trace, name)?;
    let mut names = Vec::new();
    for value in outputs.values() {
        match value {
            Value::String(name) => names.push(name),
            Value::Array(items) => {
                for item in items {
                    let Value::String(name) = item else {
                        return Err(invalid(format!("archive {name} names an invalid output")));
                    };
                    names.push(name);
                }
            }
            // `m`, whether the module uses the module system.
            _ => {}
        }
    }
    for name in names {
        let extension = name
            .split_once('.')
            .filter(|_| mapping::artifact_name(name))
            .map(|(_, extension)| extension)
            .ok_or_else(|| invalid(format!("archive {name} names an invalid output")))?;
        let path = format!("{stem}.{extension}");
        let file = archive
            .files
            .iter()
            .find(|file| file.path == path)
            .ok_or_else(|| invalid(format!("archive {name} lacks its {extension} output")))?;
        let path = artifacts.join(name);
        if !path.exists() {
            save_missing(&path, &file.bytes)?;
        }
    }
    serde_json::to_string(&Value::Object(outputs)).map_err(|source| Error::Json {
        operation: "write Lake output descriptor".into(),
        source,
    })
}

/// Reject a retained archive-header input that contradicts the requested key,
/// before decoding can replace the trace's hash or any output is installed.
/// A stripped header remains unverified; a match is not producer provenance.
pub(crate) fn validate_input(bytes: &[u8], name: &str, input: &str) -> Result<()> {
    let retained =
        covalence_lean_ltar::header_input_hash(bytes).map_err(|source| Error::Archive {
            archive: name.to_owned(),
            source,
        })?;
    if let Some(retained) = retained {
        if !mapping::hex(input, 16) {
            return Err(invalid("an archive input must be a 16-digit hash"));
        }
        if format!("{retained:016x}") != input {
            return Err(invalid(format!(
                "archive {name} retains input {retained:016x}, contradicting requested input {input}"
            )));
        }
    }
    Ok(())
}

/// Check and publish an unpacked file unless another writer won.
fn save_missing(path: &Path, bytes: &[u8]) -> Result<()> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("artifact has no name"))?;
    crate::lake_hash::check(name, bytes)?;
    let mut staged = covalence_cas_fs::materialize::Mode::CreateReadOnly
        .stage(path)
        .operation("stage Lake artifact")?;
    staged
        .writer()
        .write_all(bytes)
        .operation("write Lake artifact")?;
    staged.commit().operation("save Lake artifact")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{os::unix::fs::MetadataExt, path::PathBuf};

    use covalence_kv_memory::MemoryKv;
    use covalence_kv_trait::Kv;

    use super::*;
    use crate::blobs;

    /// A module archive Lake packed, its files named by their bytes.
    fn fixture() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cd9cef913c0321f4.ltar")
    }

    /// The outputs the fixture's trace names, without its archive.
    fn fixture_outputs() -> Value {
        let archive = covalence_lean_ltar::unpack(&fs::read(fixture()).unwrap(), 0).unwrap();
        let mut outputs: Value =
            serde_json::from_slice::<Value>(&archive.trace.bytes).unwrap()["outputs"].clone();
        outputs.as_object_mut().unwrap().remove("l");
        outputs
    }

    /// An object file and its name, as Lake names it.
    fn object_code() -> (String, &'static [u8]) {
        let bytes = b"object code".as_slice();
        (format!("{:016x}.o", crate::lake_hash::of(bytes)), bytes)
    }

    /// Each file in `directory` with its modification time.
    fn listing(directory: &Path) -> Vec<(String, std::time::SystemTime)> {
        let mut files: Vec<_> = fs::read_dir(directory)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let modified = entry.metadata().unwrap().modified().unwrap();
                (entry.file_name().into_string().unwrap(), modified)
            })
            .collect();
        files.sort();
        files
    }

    fn retained_fixture(input: u64) -> Vec<u8> {
        let stripped = fs::read(fixture()).unwrap();
        assert_eq!(stripped[4], 0);
        let mut bytes = b"LTR4\x01".to_vec();
        bytes.extend_from_slice(&input.to_le_bytes());
        bytes.extend_from_slice(&stripped[5..]);
        bytes
    }

    #[test]
    fn deduplicated_archive_checks_every_input_before_placing_files() {
        let staging = tempfile::tempdir().unwrap();
        let path = staging.path().join("archive");
        fs::write(&path, retained_fixture(0x0123_4567_89ab_cdef)).unwrap();
        let blobs = Blobs::new(MemoryKv::default().into_dyn(), "lake/test/cas");
        let (cid, _) = blobs::hash_file(&path).unwrap();
        blobs.put_file(&cid, &path).unwrap();
        let entry = Entry {
            output: "\"89abcdef01234567.ltar\"".to_owned(),
            artifacts: Box::new([("89abcdef01234567.ltar".to_owned(), cid)]),
        };
        let mut entries = BTreeMap::from([("0123456789abcdef".to_owned(), entry.clone())]);
        let artifacts = tempfile::tempdir().unwrap();
        entries.insert("0123456789abcde0".to_owned(), entry);
        let error = install(&blobs, artifacts.path(), &entries).unwrap_err();
        assert!(error.to_string().contains("contradicting requested input"));
        assert!(listing(artifacts.path()).is_empty());
        entries.remove("0123456789abcde0");
        assert!(install(&blobs, artifacts.path(), &entries).is_ok());
        assert!(!listing(artifacts.path()).is_empty());
    }

    #[test]
    fn bucket_unpackers_return_late_validation_errors_and_allow_retry() {
        let staging = tempfile::tempdir().unwrap();
        let path = staging.path().join("archive");
        let bytes = retained_fixture(1);
        let cid = Sha256::of(&bytes);
        fs::write(&path, bytes).unwrap();
        let blobs = Blobs::new(MemoryKv::default().into_dyn(), "lake/test/cas");
        blobs.put_file(&cid, &path).unwrap();
        let artifacts = tempfile::tempdir().unwrap();
        let inputs = ["0000000000000001", "0000000000000002"];
        // Exercise the handoff even when tests run with a directory pool.
        // More requests than transfer slots force the unpackers to be reused.
        let jobs = [(); storage::ARCHIVE_WORKERS + 1];
        let run = |bad| {
            with_unpackers(artifacts.path(), true, |unpackers| {
                storage::parallel_with(storage::ARCHIVE_WORKERS, &jobs, |i, _| {
                    let count = if bad && i == jobs.len() - 1 { 2 } else { 1 };
                    unpack_one(&blobs, artifacts.path(), &cid, &inputs[..count], unpackers)
                })
            })
        };
        let error = run(true).unwrap_err();
        assert!(error.to_string().contains("contradicting requested input"));
        let before = listing(artifacts.path());
        assert!(!before.is_empty());
        assert_eq!(
            run(false).unwrap(),
            vec![fixture_outputs().to_string(); jobs.len()]
        );
        assert_eq!(run(true).unwrap_err().to_string(), error.to_string());
        assert_eq!(listing(artifacts.path()), before);
    }

    #[test]
    fn local_archive_checks_all_inputs_even_with_warm_outputs() {
        let artifacts = tempfile::tempdir().unwrap();
        let name = "89abcdef01234567.ltar";
        fs::write(
            artifacts.path().join(name),
            retained_fixture(0x0123_4567_89ab_cdef),
        )
        .unwrap();
        let mut rows = BTreeMap::from([("0123456789abcdef".to_owned(), format!("\"{name}\""))]);
        let before = listing(artifacts.path());
        rows.insert("0123456789abcde0".to_owned(), format!("\"{name}\""));
        assert!(expand(artifacts.path(), &rows).is_err());
        assert_eq!(listing(artifacts.path()), before);
        rows.remove("0123456789abcde0");
        expand(artifacts.path(), &rows).unwrap();
        let warm = listing(artifacts.path());
        rows.insert("0123456789abcde0".to_owned(), format!("\"{name}\""));
        assert!(expand(artifacts.path(), &rows).is_err());
        assert_eq!(listing(artifacts.path()), warm);
    }

    #[test]
    fn restores_place_each_artifact_once_and_never_rewrite_a_warm_cache() {
        let blobs = Blobs::new(MemoryKv::default().into_dyn(), "lake/test/cas");
        let (archive, _) = blobs::hash_file(&fixture()).unwrap();
        blobs.put_file(&archive, &fixture()).unwrap();
        let staging = tempfile::tempdir().unwrap();
        let object = staging.path().join("object");
        let (o, code_bytes) = object_code();
        fs::write(&object, code_bytes).unwrap();
        let (code, _) = blobs::hash_file(&object).unwrap();
        blobs.put_file(&code, &object).unwrap();
        let ltar = "89abcdef01234567.ltar".to_owned();
        // Two inputs per output, as a union of publishers' maps has them.
        let entry = |name: &String, cid| Entry {
            output: format!("\"{name}\""),
            artifacts: Box::new([(name.clone(), cid)]),
        };
        let entries = BTreeMap::from([
            ("0123456789abcdef".to_owned(), entry(&ltar, archive)),
            ("0123456789abcde0".to_owned(), entry(&ltar, archive)),
            ("1123456789abcdef".to_owned(), entry(&o, code)),
            ("1123456789abcde0".to_owned(), entry(&o, code)),
        ]);
        let artifacts = tempfile::tempdir().unwrap();
        let rows = install(&blobs, artifacts.path(), &entries).unwrap();
        assert_eq!(rows["1123456789abcdef"], format!("\"{o}\""));
        assert_eq!(rows["1123456789abcde0"], format!("\"{o}\""));
        assert_eq!(rows["0123456789abcdef"], rows["0123456789abcde0"]);
        let outputs: Value = serde_json::from_str(&rows["0123456789abcdef"]).unwrap();
        assert_eq!(outputs, fixture_outputs());
        let first = listing(artifacts.path());
        let names: Vec<_> = first.iter().map(|(name, _)| name.clone()).collect();
        let mut expected = mapping::names(&outputs).unwrap();
        expected.push(o.clone());
        expected.sort();
        assert_eq!(names, expected);
        for (name, _) in &first {
            let path = artifacts.path().join(name);
            assert!(
                fs::metadata(&path).unwrap().permissions().readonly(),
                "{name}"
            );
        }
        assert_eq!(fs::read(artifacts.path().join(&o)).unwrap(), code_bytes);
        // A warm cache: the same restore again succeeds and writes nothing.
        assert_eq!(install(&blobs, artifacts.path(), &entries).unwrap(), rows);
        assert_eq!(listing(artifacts.path()), first);
    }

    #[test]
    fn eager_restore_checks_a_trailing_file_after_multiple_batches_of_archives() {
        let pool = tempfile::tempdir().unwrap();
        let blobs = Blobs::new(
            storage::directory_pool(pool.path().to_owned()),
            "lake/test/cas",
        );
        let path = pool.path().join("source");
        let publish = |name: &str, bytes: &[u8]| {
            let cid = Sha256::of(bytes);
            fs::write(&path, bytes).unwrap();
            blobs.put_file(&cid, &path).unwrap();
            Entry {
                output: format!("\"{name}\""),
                artifacts: Box::new([(name.to_owned(), cid)]),
            }
        };
        let mut entries = BTreeMap::new();
        // Distinct archives with shared outputs. File jobs sort after them.
        for input in 0..=storage::ARCHIVE_WORKERS as u64 {
            let bytes = retained_fixture(input);
            let name = format!("{:016x}.ltar", crate::lake_hash::of(&bytes));
            entries.insert(format!("{input:016x}"), publish(&name, &bytes));
        }
        let artifacts = tempfile::tempdir().unwrap();
        let (name, code) = object_code();
        let target = artifacts.path().join(&name);
        entries.insert("ffffffffffffffff".into(), publish(&name, b"wrong code"));
        let error = install(&blobs, artifacts.path(), &entries).unwrap_err();
        assert!(error.to_string().contains("Lake hash"));
        assert!(!target.exists());

        entries.insert("ffffffffffffffff".into(), publish(&name, code));
        let rows = install(&blobs, artifacts.path(), &entries).unwrap();
        assert!(rows.keys().eq(entries.keys()));
        assert_eq!(fs::read(target).unwrap(), code);
    }

    #[test]
    fn plan_keeps_full_file_identities_and_all_archive_inputs() {
        let a = Sha256::of(b"a");
        let b = Sha256::of(b"b");
        let shared = "0123456789abcdef.olean";
        let other = "0123456789abcdef.olean.private";
        let rows = [
            (other, a),
            ("ffffffffffffffff.ltar", b),
            (shared, b),
            ("0123456700000000.ir", a),
            (shared, a),
            ("0000000000000000.ltar", a),
            (other, a),
            ("aaaaaaaaaaaaaaaa.ltar", b),
            ("ff00000000000000.c", b),
            ("ff00000000000000.c", b),
            ("ff00000000000000.c", a),
        ];
        let entries = rows
            .iter()
            .enumerate()
            .map(|(i, &(name, cid))| {
                (
                    format!("{i:016x}"),
                    Entry {
                        output: format!("\"{name}\""),
                        artifacts: Box::new([(name.to_owned(), cid)]),
                    },
                )
            })
            .collect();
        let expected: std::collections::BTreeSet<_> = rows
            .iter()
            .map(|(name, cid)| {
                if name.ends_with(".ltar") {
                    Job::Archive(cid)
                } else {
                    Job::File(name, cid)
                }
            })
            .collect();
        let (jobs, inputs) = plan(&entries);
        assert!(jobs.into_iter().eq(expected));
        assert_eq!(inputs[&a], ["0000000000000005"]);
        assert_eq!(inputs[&b], ["0000000000000001", "0000000000000007"]);
    }

    #[test]
    fn install_rows_find_the_exact_archive_among_similar_links() {
        use crate::pool;
        use covalence_cas_memory::MemoryCas;
        use covalence_cas_trait::Cas;

        let name = "0123456789abcdef.ltar";
        let cid = Sha256::of(b"archive");
        let other = Sha256::of(b"other");
        let row = pool::Entry {
            output: format!(r#""{name}""#),
            artifacts: BTreeMap::from([
                (format!("{name}.sig"), other),
                ("0123456789abcdef.ilean".into(), other),
                ("1123456789abcdef.o".into(), other),
                (name.into(), cid),
            ]),
        };
        let rows = BTreeMap::from([("0000000000000000".into(), row)]);
        let tree = pool::build(MemoryCas::default().into_dyn(), &rows).unwrap();
        let (mut plan, count) = pool::install_plan(None, &tree).unwrap();
        assert_eq!(count, 4);
        let (_, mut entry) = plan.pop_first().unwrap();
        assert_eq!(archive(&entry), Some((name.into(), &cid)));
        entry.output = r#""1123456789abcdef.ltar""#.into();
        assert_eq!(archive(&entry), None);
    }

    #[test]
    fn only_a_lone_json_string_selects_an_archive() {
        let name = "0123456789abcdef.ltar";
        let cid = Sha256::of(b"archive");
        let mut entry = Entry {
            output: r#"  "0123456789abcdef\u002eltar" "#.into(),
            artifacts: Box::new([(name.to_owned(), cid)]),
        };
        assert_eq!(archive(&entry), Some((name.to_owned(), &cid)));
        for output in [format!(r#"["{name}"]"#), format!(r#""{name}" null"#)] {
            entry.output = output;
            assert_eq!(archive(&entry), None);
        }
    }

    #[test]
    fn a_writer_that_wins_during_download_keeps_its_file() {
        let artifacts = tempfile::tempdir().unwrap();
        let (name, bytes) = object_code();
        let path = artifacts.path().join(name);
        fs::write(&path, bytes).unwrap();
        let winner = fs::File::open(&path).unwrap();
        save_missing(&path, bytes).unwrap();
        assert_eq!(
            winner.metadata().unwrap().ino(),
            path.metadata().unwrap().ino()
        );
        assert!(save_missing(&path, b"wrong").is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(listing(artifacts.path()).len(), 1);
    }

    #[test]
    fn only_slow_small_reads_widen_the_file_batch() {
        let slow = (Duration::from_millis(8), 256 * 1024);
        let mut sample = [slow; SAMPLE];
        assert_eq!(file_workers(&sample, LARGE_BATCH), FILE_WORKERS);
        sample[0].1 += 1;
        assert_eq!(file_workers(&sample, LARGE_BATCH), storage::ARCHIVE_WORKERS);
        sample[0].1 = u64::MAX;
        assert_eq!(file_workers(&sample, LARGE_BATCH), storage::ARCHIVE_WORKERS);
        sample[..SAMPLE / 10].fill((Duration::ZERO, 0));
        assert_eq!(file_workers(&sample, LARGE_BATCH), FILE_WORKERS);
        sample[SAMPLE / 10].0 = Duration::from_millis(1);
        assert_eq!(file_workers(&sample, LARGE_BATCH), storage::ARCHIVE_WORKERS);
    }

    #[test]
    fn high_latency_width_respects_the_sampled_byte_budget() {
        let delay = Duration::from_millis(32);
        let mut sample = [(delay, 128 * 1024); SAMPLE];
        assert_eq!(file_workers(&sample, LARGE_BATCH), 256);
        sample[0].1 += 1;
        assert_eq!(file_workers(&sample, LARGE_BATCH), 255);
        for (bytes, width) in [
            (0, 256),
            (192 * 1024, 170),
            (256 * 1024, 128),
            (256 * 1024 + 1, storage::ARCHIVE_WORKERS),
        ] {
            sample.fill((delay, bytes));
            assert_eq!(file_workers(&sample, LARGE_BATCH), width);
        }
        sample.fill((delay, 1));
        sample[..SAMPLE / 10].fill((Duration::ZERO, 0));
        assert_eq!(file_workers(&sample, LARGE_BATCH), 256);
        sample[SAMPLE / 10].0 = Duration::from_millis(31);
        assert_eq!(file_workers(&sample, LARGE_BATCH), FILE_WORKERS);
        sample[SAMPLE / 10].0 = Duration::ZERO;
        assert_eq!(file_workers(&sample, LARGE_BATCH), storage::ARCHIVE_WORKERS);
    }

    #[test]
    fn shorter_batches_require_high_latency_and_stop_at_one_doubling() {
        let mut sample = [(Duration::from_millis(32), 1); SAMPLE];
        assert_eq!(file_workers(&sample, SAMPLE_MIN), FILE_WORKERS);
        assert_eq!(file_workers(&sample, LARGE_BATCH - 1), FILE_WORKERS);
        assert_eq!(file_workers(&sample, LARGE_BATCH), 2 * FILE_WORKERS);
        sample[..SAMPLE / 10].fill((Duration::ZERO, 0));
        assert_eq!(file_workers(&sample, SAMPLE_MIN), FILE_WORKERS);
        sample[SAMPLE / 10].0 = Duration::from_millis(31);
        assert_eq!(file_workers(&sample, SAMPLE_MIN), storage::ARCHIVE_WORKERS);
        sample.fill((Duration::from_millis(70), 256 * 1024 + 1));
        assert_eq!(file_workers(&sample, SAMPLE_MIN), storage::ARCHIVE_WORKERS);
    }

    #[test]
    fn sampled_files_and_tail_both_require_verified_bytes() {
        let blobs = Blobs::new(MemoryKv::default().into_dyn(), "lake/test/cas");
        let source = tempfile::NamedTempFile::new().unwrap();
        let publish = |bytes: &[u8]| {
            fs::write(source.path(), bytes).unwrap();
            let cid = Sha256::of(bytes);
            blobs.put_file(&cid, source.path()).unwrap();
            cid
        };
        let bytes = b"verified";
        let good = publish(bytes);
        let wrong = publish(b"other");
        let hash = crate::lake_hash::of(bytes);
        let mut entry = Entry {
            output: "{}".into(),
            artifacts: (0..16 * SAMPLE)
                .map(|i| (format!("{hash:016x}.o{i:04}"), good))
                .collect(),
        };
        let artifacts = tempfile::tempdir().unwrap();
        let run = |entry: &Entry| {
            install(
                &blobs,
                artifacts.path(),
                &BTreeMap::from([("0000000000000000".into(), entry.clone())]),
            )
        };
        for index in [0, 16 * SAMPLE - 1] {
            let name = format!("{hash:016x}.o{index:04}");
            entry.artifacts[index].1 = wrong;
            assert!(run(&entry).unwrap_err().to_string().contains("Lake hash"));
            assert!(!artifacts.path().join(&name).exists());
            entry.artifacts[index].1 = good;
        }
        run(&entry).unwrap();
        for (name, _) in &entry.artifacts {
            let path = artifacts.path().join(name);
            assert_eq!(fs::read(&path).unwrap(), bytes);
            assert!(path.metadata().unwrap().permissions().readonly());
        }
        let before = listing(artifacts.path());
        run(&entry).unwrap();
        assert_eq!(listing(artifacts.path()), before);
    }

    #[test]
    fn scattered_misses_reach_the_transfer_sample_without_warm_files() {
        let artifacts = tempfile::tempdir().unwrap();
        let warm = "0000000000000000.o";
        fs::write(artifacts.path().join(warm), b"file").unwrap();
        let cid = Sha256::of(b"file");
        // More than a transfer wave per worker, but sparse in each window.
        // Include a short last slice and distinct names to check ordering.
        let names: Vec<_> = (1..=16 * SAMPLE + 1)
            .map(|i| format!("{i:016x}.o"))
            .collect();
        let expected: Vec<_> = names.iter().map(|name| Job::File(name, &cid)).collect();
        let mut jobs = vec![Job::File(warm, &cid); 10 * names.len()];
        for (slot, job) in jobs.iter_mut().rev().step_by(10).zip(expected.iter().rev()) {
            *slot = *job;
        }
        let directory = Directory::new(artifacts.path().to_owned(), jobs.len());
        let pending = transfer_jobs(&directory, jobs).unwrap();
        assert!(pending == expected);
    }

    #[test]
    fn dense_partial_cache_fills_both_sample_waves_before_the_unprobed_tail() {
        let artifacts = tempfile::tempdir().unwrap();
        let warm = "0000000000000000.o";
        fs::write(artifacts.path().join(warm), b"file").unwrap();
        let cid = Sha256::of(b"file");
        let names: Vec<_> = (1..=LARGE_BATCH).map(|i| format!("{i:016x}.o")).collect();
        let misses: Vec<_> = names.iter().map(|name| Job::File(name, &cid)).collect();
        let mut jobs = vec![Job::File(warm, &cid); 4 * misses.len()];
        for (slot, miss) in jobs.iter_mut().skip(3).step_by(4).zip(&misses) {
            *slot = *miss;
        }
        let directory = Directory::new(artifacts.path().to_owned(), jobs.len());
        // At exactly one miss per four files, the sample ends at the
        // window boundary. Also exercise a warm prefix and a later cutoff.
        for start in [0, 4 * SAMPLE] {
            jobs[..start].fill(Job::File(warm, &cid));
            let pending = transfer_jobs(&directory, jobs.clone()).unwrap();
            assert!(pending.len() >= LARGE_BATCH);
            assert!(pending[..SAMPLE] == misses[start / 4..start / 4 + SAMPLE]);
            let missing = |job: &&Job<'_>| job.needs_transfer(&directory);
            assert!(
                pending
                    .iter()
                    .filter(missing)
                    .eq(misses[start / 4..].iter())
            );
        }
    }

    #[test]
    fn medium_partial_batch_samples_misses_after_compaction() {
        let artifacts = tempfile::tempdir().unwrap();
        let warm = "0000000000000000.o";
        fs::write(artifacts.path().join(warm), b"file").unwrap();
        let cid = Sha256::of(b"file");
        let hit = Job::File(warm, &cid);
        let miss = Job::File("1111111111111111.o", &cid);
        // An alternating prefix followed by cold files leaves exactly
        // enough jobs to sample, with no warm hits in either wave.
        let mut jobs = vec![miss; SAMPLE_MIN + SAMPLE];
        for job in jobs[..2 * SAMPLE].iter_mut().step_by(2) {
            *job = hit;
        }
        let directory = Directory::new(artifacts.path().to_owned(), jobs.len());
        let pending = transfer_jobs(&directory, jobs).unwrap();
        assert!(pending == vec![miss; SAMPLE_MIN]);
    }

    #[test]
    fn cold_prefix_retains_the_unprobed_tail_in_order() {
        let artifacts = tempfile::tempdir().unwrap();
        let warm = "0000000000000000.o";
        fs::write(artifacts.path().join(warm), b"file").unwrap();
        let cid = Sha256::of(b"file");
        let hit = Job::File(warm, &cid);
        let miss = Job::File("1111111111111111.o", &cid);
        let mut jobs = vec![hit; 600];
        jobs[1..=storage::ARCHIVE_WORKERS].fill(miss);
        jobs[255] = Job::Archive(&cid);
        jobs[256] = miss;
        jobs[599] = miss;
        let directory = Directory::new(artifacts.path().to_owned(), jobs.len());
        let pending = transfer_jobs(&directory, jobs.clone()).unwrap();
        assert!(pending == jobs[1..]);
    }

    #[test]
    fn warm_scan_keeps_archives_and_misses_even_after_a_cold_slice() {
        let artifacts = tempfile::tempdir().unwrap();
        let names: Vec<_> = (0..800).map(|i| format!("{i:016x}.o")).collect();
        let cid = Sha256::of(b"file");
        let archive = Sha256::of(b"archive");
        let mut jobs = vec![Job::Archive(&archive)];
        for name in &names {
            fs::write(artifacts.path().join(name), b"file").unwrap();
            jobs.push(Job::File(name, &cid));
        }
        let directory = Directory::new(artifacts.path().to_owned(), names.len());
        let remove = |i: usize| fs::remove_file(artifacts.path().join(&names[i])).unwrap();
        remove(0);
        remove(255);
        remove(799);
        let pending = transfer_jobs(&directory, jobs.clone()).unwrap();
        assert!(pending == [jobs[0], jobs[1], jobs[256], jobs[800]]);

        // Force an early stop in a later slice. No unprobed file can be
        // taken as a hit, even beyond the first full buffer of misses.
        for i in 300..300 + storage::ARCHIVE_WORKERS + 1 {
            remove(i);
        }
        let retry = transfer_jobs(&directory, jobs.clone()).unwrap();
        let missing = |job: &&Job<'_>| job.needs_transfer(&directory);
        assert!(retry.iter().filter(missing).eq(jobs.iter().filter(missing)));
    }

    #[test]
    fn buffered_and_spilled_downloads_check_the_last_byte_and_end_of_stream() {
        // Overflow the small writer, then overflow the shared scratch too.
        for len in [200_001, 2 * 1024 * 1024 + 200_001] {
            check_download(len);
        }
    }

    fn check_download(len: usize) {
        let pool = tempfile::tempdir().unwrap();
        let artifacts = tempfile::tempdir().unwrap();
        let dir = artifacts.path();
        let blobs = Blobs::new(
            storage::directory_pool(pool.path().to_owned()),
            "lake/test/cas",
        );
        let mut bytes: Vec<_> = (0..len).map(|i| (i % 251) as u8).collect();
        let cid = Sha256::of(&bytes);
        let name = format!("{:016x}.olean", crate::lake_hash::of(&bytes));
        let source = tempfile::NamedTempFile::new().unwrap();
        fs::write(source.path(), &bytes).unwrap();
        blobs.put_file(&cid, source.path()).unwrap();
        let (key, frame) = storage::files(pool.path()).into_iter().next().unwrap();
        let object = pool.path().join(key);

        // The Lake name matches the corrupted bytes, but the CID does not.
        *bytes.last_mut().unwrap() ^= 1;
        let wrong = format!("{:016x}.olean", crate::lake_hash::of(&bytes));
        fs::write(&object, zstd::encode_all(&bytes[..], 1).unwrap()).unwrap();
        let err = fetch(&blobs, dir, &wrong, &cid).unwrap_err();
        assert!(err.to_string().contains("failed its hash check"));
        // Both hashes match, but the next frame is incomplete.
        fs::write(&object, [&frame[..], &frame[..4]].concat()).unwrap();
        assert!(fetch(&blobs, dir, &name, &cid).is_err());
        fs::write(&object, frame).unwrap();
        let err = fetch(&blobs, dir, &wrong, &cid).unwrap_err();
        assert!(err.to_string().contains("Lake hash"));
        assert!(listing(dir).is_empty());

        fetch(&blobs, dir, &name, &cid).unwrap();
        let path = dir.join(&name);
        let winner = fs::File::open(&path).unwrap();
        fetch(&blobs, dir, &name, &cid).unwrap();
        assert_eq!(
            winner.metadata().unwrap().ino(),
            path.metadata().unwrap().ino()
        );
        assert_eq!(fs::read(&path).unwrap(), fs::read(source.path()).unwrap());
        assert!(path.metadata().unwrap().permissions().readonly());
        assert_eq!(listing(dir).len(), 1);
    }

    #[test]
    fn eager_file_batches_check_both_small_and_large_writes_and_retry_in_place() {
        let blobs = Blobs::new(MemoryKv::default().into_dyn(), "lake/test/cas");
        let staging = tempfile::tempdir().unwrap();
        let source = staging.path().join("source");
        let mut entries = BTreeMap::new();
        let mut files = Vec::new();
        for index in 0..=storage::ARCHIVE_WORKERS {
            let mut bytes = index.to_le_bytes().to_vec();
            if index < 2 {
                // Keep both sides of the staging boundary large even after
                // compression. MemoryKv delivers each frame in one write.
                bytes.extend((0..16_384u32).flat_map(u32::to_le_bytes));
                bytes.truncate(64 * 1024 + index);
            }
            let name = format!("{:016x}.o", crate::lake_hash::of(&bytes));
            let cid = Sha256::of(&bytes);
            fs::write(&source, &bytes).unwrap();
            blobs.put_file(&cid, &source).unwrap();
            entries.insert(
                format!("{index:016x}"),
                Entry {
                    output: format!("\"{name}\""),
                    artifacts: Box::new([(name.clone(), cid)]),
                },
            );
            files.push((name, cid, bytes));
        }
        // A valid blob with the wrong Lake hash, for two different file sizes.
        // Other workers can already have committed files when this fails.
        for index in [0, 1] {
            let artifacts = tempfile::tempdir().unwrap();
            let mut bad = entries.clone();
            let entry = bad.get_mut(&format!("{index:016x}")).unwrap();
            let name = &files[index].0;
            entry.artifacts[0].1 = files[1 - index].1;
            let error = install(&blobs, artifacts.path(), &bad).unwrap_err();
            assert!(error.to_string().contains("Lake hash"));
            assert!(!artifacts.path().join(name).exists());
            let rows = install(&blobs, artifacts.path(), &entries).unwrap();
            assert!(rows.keys().eq(entries.keys()));
            assert_eq!(listing(artifacts.path()).len(), files.len());
            for (name, _, bytes) in &files {
                let path = artifacts.path().join(name);
                assert_eq!(&fs::read(&path).unwrap(), bytes);
                assert!(path.metadata().unwrap().permissions().readonly());
            }
            // A warm leaf symlink resolves without any CAS access. A dangling
            // link must not look like a hit in the relative directory scan.
            let path = artifacts.path().join(name);
            let target = staging.path().join(name);
            fs::rename(&path, &target).unwrap();
            std::os::unix::fs::symlink(&target, &path).unwrap();
            let empty = Blobs::new(MemoryKv::default().into_dyn(), "lake/test/cas");
            assert_eq!(install(&empty, artifacts.path(), &entries).unwrap(), rows);
            fs::remove_file(target).unwrap();
            let error = install(&empty, artifacts.path(), &entries).unwrap_err();
            assert!(error.to_string().contains("missing from the pool"));
            assert!(path.is_symlink());
        }
    }

    #[test]
    fn local_expansion_checks_later_archives_even_when_their_files_are_warm() {
        let artifacts = tempfile::tempdir().unwrap();
        let mut rows = BTreeMap::new();
        // Different inputs, all producing the same files.
        let last = (2 * DIRECTORY_WORKERS) as u64;
        for input in 0..=last {
            let name = format!("{input:016x}.ltar");
            fs::write(artifacts.path().join(&name), retained_fixture(input)).unwrap();
            rows.insert(format!("{input:016x}"), format!("\"{name}\""));
        }
        let expanded = expand(artifacts.path(), &rows).unwrap();
        assert!(expanded.keys().eq(rows.keys()));

        let expected = fixture_outputs();
        for output in expanded.values() {
            assert_eq!(serde_json::from_str::<Value>(output).unwrap(), expected);
        }
        let path = artifacts.path().join(format!("{last:016x}.ltar"));
        let mut damaged = retained_fixture(last);
        damaged.pop();
        fs::write(&path, damaged).unwrap();
        let warm = listing(artifacts.path());
        assert!(matches!(
            expand(artifacts.path(), &rows),
            Err(Error::Archive { .. })
        ));
        assert_eq!(listing(artifacts.path()), warm);

        // Retry with one shared output missing. Competing workers must
        // publish the same complete file and leave it read-only.
        fs::write(path, retained_fixture(last)).unwrap();
        let file = artifacts.path().join(expected["o"][0].as_str().unwrap());
        let original = fs::read(&file).unwrap();
        fs::remove_file(&file).unwrap();
        assert_eq!(expand(artifacts.path(), &rows).unwrap(), expanded);
        assert_eq!(fs::read(&file).unwrap(), original);
        assert!(file.metadata().unwrap().permissions().readonly());
    }

    #[test]
    fn upstream_archives_lake_downloaded_become_their_outputs() {
        let artifacts = tempfile::tempdir().unwrap();
        let archive = "89abcdef01234567.ltar";
        fs::copy(fixture(), artifacts.path().join(archive)).unwrap();
        let rows = BTreeMap::from([
            ("0123456789abcdef".to_owned(), format!("\"{archive}\"")),
            // Another input with the same archive, an object file, and an
            // archive Lake did not download: only archives on disk expand.
            ("0123456789abcde0".to_owned(), format!("\"{archive}\"")),
            (
                "1123456789abcdef".to_owned(),
                "\"0d9deac573f269f3.o\"".to_owned(),
            ),
            (
                "2123456789abcdef".to_owned(),
                "\"aaaaaaaaaaaaaaaa.ltar\"".to_owned(),
            ),
        ]);
        let expanded = expand(artifacts.path(), &rows).unwrap();
        assert_eq!(
            expanded.keys().collect::<Vec<_>>(),
            ["0123456789abcde0", "0123456789abcdef"]
        );
        let outputs: Value = serde_json::from_str(&expanded["0123456789abcdef"]).unwrap();
        assert_eq!(outputs, fixture_outputs());
        for name in mapping::names(&outputs).unwrap() {
            assert!(artifacts.path().join(&name).is_file(), "{name}");
        }
        let first = listing(artifacts.path());
        assert_eq!(expand(artifacts.path(), &rows).unwrap(), expanded);
        assert_eq!(listing(artifacts.path()), first);
    }
}
