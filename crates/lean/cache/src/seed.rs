//! Host seeds: one published revision's unpacked Lake cache entries as a few
//! large objects.
//!
//! A fresh host otherwise asks Lake to fetch and unpack each module's archive
//! on its own, one request and one `leantar` process per module. A seed holds,
//! for every input a recorded build checked, Lake's local output file
//! (`outputs/<package>/<input>.json`, naming the unpacked artifacts) and the
//! artifacts it names, as [`CHUNKS`] Zstandard tar streams that download and
//! unpack in parallel. Lake still checks every trace against the sources; a
//! seed only fills its cache.
//!
//! A repository keeps [`SLOTS`] seeds per scope under
//! `lake/<scope>/seed/<owner>/<repo>/<slot>/`; each publish overwrites the
//! oldest slot, chunks first and its manifest last, so storage stays bounded
//! without deletes. The manifest names each chunk's SHA-256, so a reader that
//! races an overwrite fails the check and restores without the seed.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashMap, hash_map::Entry},
    fs::{self, File},
    io::{self, BufRead, Read, Seek, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Instant, SystemTime},
};

use covalence_cas_fs::materialize::Folder;
use covalence_kv_trait::Kv;
use covalence_lib_data::Bytes;
use covalence_lib_serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    archives,
    blobs::Hashing,
    dependencies::{self, Snapshot},
    error::{Error, IoResult, Result, encode, invalid, json},
    local::{Directory, Module},
    mapping,
    project::{Identity, Project, Receipt, package_name},
    storage::{self, parallel},
};

/// Seeds kept per repository and scope.
const SLOTS: [&str; 2] = ["a", "b"];
/// Streams per seed, independent of the number unpacked at once.
const CHUNKS: usize = 16;
/// Concurrent unpackers creating files in a fresh disk cache.
const COLD_DISK_STREAMS: usize = 8;
/// Many small files put more pressure on the directory than on the reader.
const SMALL_FILE_STREAMS: usize = 4;
/// Only share readers for long runs of small artifact opens on disk.
const SMALL_ARTIFACT: u64 = 8 * 1024;
const MIN_SMALL_FILES: usize = 256;
/// Bound how many additional rows seed planning can keep in worker indexes.
const PLAN_BATCH: usize = 256;
const PLAN_BATCHES: usize = 16;
/// At least this many files in one range means at most 4 KiB of compressed
/// data per file on average, and thousands of creates per unpacker.
const DENSE_CHUNK_FILES: usize = 2048;
/// The bucket reads 8 MiB first, then up to two ranges in parallel. Only
/// count on that parallelism when every chunk needs at least three ranges.
const ONE_RANGE: u64 = 8 * 1024 * 1024;
const TWO_RANGES: u64 = 2 * ONE_RANGE;
/// Block size for artifact I/O and the compressed seed queue.
const BLOCK_BYTES: usize = 64 * 1024;
/// At most 4 MiB for staged tmpfs writes across the 16 unpackers.
const WRITE_BLOCK: usize = 256 * 1024;
/// Compress the separate upstream mapping lists more densely.
const REVISIONS_LEVEL: i32 = 9;

#[derive(Deserialize, Serialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
struct Manifest {
    commit: String,
    /// Seconds since the Unix epoch; a publish replaces the oldest slot.
    published: u64,
    chunks: Vec<Chunk>,
}

#[derive(Deserialize, Serialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
struct Chunk {
    /// Lowercase hex SHA-256 of the stored, compressed bytes.
    sha256: String,
    bytes: u64,
    files: usize,
}

fn store_error(operation: impl Into<String>) -> impl FnOnce(covalence_kv_trait::Error) -> Error {
    move |source| Error::Store {
        operation: operation.into(),
        source,
    }
}

fn prefix(scope: &str, repository: &str, slot: &str) -> Result<String> {
    mapping::segment_path(scope)?;
    mapping::segment_path(repository)?;
    Ok(format!("lake/{scope}/seed/{repository}/{slot}"))
}

fn manifests(
    kv: &dyn Kv,
    scope: &str,
    repository: &str,
) -> Result<Vec<(&'static str, Option<Manifest>)>> {
    SLOTS
        .iter()
        .map(|slot| {
            let key = format!("{}/manifest.json", prefix(scope, repository, slot)?);
            let manifest = kv
                .get(key.as_bytes())
                .map_err(store_error("read seed manifest"))?
                .map(|bytes| json::<Manifest>(&bytes))
                .transpose()?;
            Ok((*slot, manifest))
        })
        .collect()
}

/// A relative path a seed may hold: an artifact, or a package's output file.
fn member(path: &str) -> bool {
    let mut parts = path.split('/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("artifacts"), Some(name), None) => mapping::artifact_name(name),
        (Some("outputs"), Some(package), Some(file)) => {
            parts.next().is_none() && mapping::segment_path(package).is_ok() && output_name(file)
        }
        _ => false,
    }
}

fn output_name(file: &str) -> bool {
    file.strip_suffix(".json")
        .is_some_and(|input| mapping::hex(input, 16))
}

/// One planned seed file. All artifacts of the same kind share a suffix;
/// form the full name only when writing the tar entry.
enum Member {
    Artifact {
        hash: u64,
        suffix: Arc<str>,
        bytes: u64,
    },
    Output {
        name: Box<str>,
        data: Box<[u8]>,
    },
}

// Match the wire path order: artifacts/ before outputs/, fixed-width
// lowercase hexadecimal in numeric order, then the entire suffix.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum SortName<'a> {
    Artifact(u64, &'a str),
    Output(&'a str),
}

impl Member {
    fn sort_name(&self) -> SortName<'_> {
        match self {
            Self::Artifact { hash, suffix, .. } => SortName::Artifact(*hash, suffix),
            Self::Output { name, .. } => SortName::Output(name),
        }
    }

    fn path<'a>(&'a self, buffer: &'a mut String) -> &'a str {
        use std::fmt::Write as _;
        match self {
            Self::Artifact { hash, suffix, .. } => {
                buffer.clear();
                write!(buffer, "artifacts/{hash:016x}{suffix}").expect("write to String");
                buffer
            }
            Self::Output { name, .. } => name,
        }
    }

    #[cfg(test)]
    fn name(&self) -> String {
        self.path(&mut String::new()).to_owned()
    }

    fn bytes(&self) -> u64 {
        match self {
            Self::Artifact { bytes, .. } => *bytes,
            Self::Output { data, .. } => data.len() as u64,
        }
    }

    fn inline(&self) -> Option<&[u8]> {
        match self {
            Self::Artifact { .. } => None,
            Self::Output { data, .. } => Some(data),
        }
    }
}

/// What a seed of `receipt` holds: each recorded input's local output, with
/// the artifacts it names (unpacked modules, native objects), when all of
/// them exist. Other inputs are left to the pool, and so are executables: a
/// library restore needs none, and each is one pool request for a build that
/// does. As in an eager restore, an output drops its archive: the unpacked
/// files are all Lake needs.
///
/// A module Lake restored from its archive alone can keep that archive as
/// its local output, as on a publisher whose build folder was already up to
/// date; every host the seed fills would then unpack it again. Such an
/// archive is decoded here and its files stand in its place.
///
/// The seed also holds every mapping of each upstream snapshot Lake fetched
/// here, its artifacts when they are local, and returns those snapshots: a
/// restore it fills need not ask upstream for them. A snapshot one of whose
/// mappings is not local is left out, as an incomplete map must never stand
/// in for upstream's.
fn contents(
    project: &Project,
    receipt: &Receipt,
    snapshots: Vec<Snapshot>,
    cache: &Path,
) -> Result<(Vec<Member>, Vec<Snapshot>)> {
    let mut seed = Contents::new(cache);
    for package in receipt.packages.keys() {
        let rows = mapping::outputs(&project.mapping(package))?;
        seed.add_package(
            package,
            rows.into_iter().map(|(input, data)| (input, Some(data))),
        )?;
    }
    if seed.replaced > 0 {
        println!(
            "Lake cache: {} local output records named other outputs than this build recorded; the seed holds the recorded ones",
            seed.replaced
        );
    }
    let mut covered = Vec::new();
    for snapshot in snapshots {
        let path = snapshot.revisions(cache);
        if !path.is_file() {
            continue;
        }
        let package = package_name(&snapshot.package);
        let inputs = mapping::inputs(&path)?;
        if seed.add_package(package, inputs.into_iter().map(|input| (input, None)))? {
            covered.push(snapshot);
        }
    }
    Ok((seed.finish()?, covered))
}

// Both mapping readers validate the 16 lowercase hex digits and the suffix.
// Keep one copy of the suffix per group, not a full path per artifact.
#[derive(Default)]
struct Artifacts {
    by_suffix: BTreeMap<Box<str>, HashMap<u64, u64>>,
}

impl Artifacts {
    fn entry(&mut self, name: &str) -> Entry<'_, u64, u64> {
        let (hash, suffix) = name.split_at(16);
        let group = if self.by_suffix.contains_key(suffix) {
            self.by_suffix.get_mut(suffix).expect("present group")
        } else {
            self.by_suffix.entry(suffix.into()).or_default()
        };
        group.entry(u64::from_str_radix(hash, 16).expect("validated Lake hash"))
    }

    fn merge(&mut self, other: Self) {
        for (suffix, group) in other.by_suffix {
            self.by_suffix.entry(suffix).or_default().extend(group);
        }
    }

    fn append_to(self, members: &mut Vec<Member>) {
        members.reserve(self.by_suffix.values().map(HashMap::len).sum());
        for (suffix, group) in self.by_suffix {
            let suffix: Arc<str> = suffix.into();
            members.extend(group.into_iter().map(|(hash, bytes)| Member::Artifact {
                hash,
                suffix: suffix.clone(),
                bytes,
            }));
        }
    }
}

// The common local record has no service and no archive field. Borrow
// the seven names through the presence checks and serialize only once.
#[derive(Deserialize, Serialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
struct ModuleRecord<'a> {
    #[serde(borrow)]
    data: Module<'a>,
    #[serde(rename = "schemaVersion")]
    schema: &'a str,
    service: (),
}

impl<'a> ModuleRecord<'a> {
    fn matching(bytes: &'a [u8], recorded: Option<&str>) -> Option<Self> {
        // Feature unification can enable preserve_order. Only emit sorted
        // fields if that is how the general Value encoder writes them too.
        static SORTED: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            serde_json::json!({"b": 0, "a": 0})
                .as_object()
                .is_some_and(|map| map.keys().eq(["a", "b"]))
        });
        // Only try records with nested objects. Serde structs also accept
        // positional arrays, but the olean list already needs the only '['.
        let rest = bytes.strip_prefix(b"{")?;
        if !*SORTED || !rest.contains(&b'{') || rest.split(|&b| b == b'[').nth(2).is_some() {
            return None;
        }
        let record: Self = serde_json::from_slice(bytes).ok()?;
        // Recorded strings can stand for already expanded archives. For
        // any other difference let add_output handle replacement as usual.
        if let Some(text) = recorded
            && !text.starts_with('"')
            && (!text.starts_with('{') || serde_json::from_str::<Module>(text).ok()? != record.data)
        {
            return None;
        }
        Some(record)
    }
}

/// A seed's members as [`contents`] collects them.
struct Contents<'a> {
    cache: &'a Path,
    members: Vec<Member>,
    /// The output files added or awaiting their archive's files.
    outputs: BTreeSet<String>,
    /// Artifact lengths for binning. `write_chunk` checks the actual bytes.
    artifacts: Artifacts,
    /// Outputs that are only an archive in the cache, by output file.
    archived: BTreeMap<String, Value>,
    /// Local output files that named other outputs than the recording.
    replaced: usize,
}

impl<'a> Contents<'a> {
    fn new(cache: &'a Path) -> Self {
        Self {
            cache,
            members: Vec::new(),
            outputs: BTreeSet::new(),
            artifacts: Artifacts::default(),
            archived: BTreeMap::new(),
            replaced: 0,
        }
    }

    /// Check all inputs of one package. Recorded rows supply the descriptor
    /// this build published; upstream rows can keep a mapping without its
    /// artifacts, but need every local output record to cover the snapshot.
    fn add_package(
        &mut self,
        package: &str,
        rows: impl ExactSizeIterator<Item = (String, Option<String>)>,
    ) -> Result<bool> {
        // Concurrent opens in one disk directory contend. Split large scans
        // only when both the records and their artifacts are on tmpfs.
        let prefix = format!("outputs/{package}");
        let workers = if rows.len() >= 2 * PLAN_BATCH
            && storage::on_tmpfs(&self.cache.join(&prefix))
            && storage::on_tmpfs(&self.cache.join("artifacts"))
        {
            thread::available_parallelism()
                .map_or(1, usize::from)
                .min(4)
        } else {
            1
        };
        self.add_package_with(&prefix, rows, workers)
    }

    fn add_package_with(
        &mut self,
        prefix: &str,
        mut rows: impl ExactSizeIterator<Item = (String, Option<String>)>,
        workers: usize,
    ) -> Result<bool> {
        let outputs = Directory::new(self.cache.join(prefix), rows.len());
        let artifacts = Directory::new(self.cache.join("artifacts"), rows.len());
        let mut complete = true;
        if workers <= 1 {
            complete = self.add_rows(prefix, &outputs, &artifacts, rows, &BTreeSet::new())?;
        } else {
            // Each mapping supplies unique inputs. Earlier packages and
            // snapshots still win; merge in input order for shared artifacts
            // and diagnostics. Bound the extra indexes to one window.
            while rows.len() != 0 {
                let count = rows.len().div_ceil(PLAN_BATCH).min(PLAN_BATCHES);
                let batches: Vec<_> = (0..count)
                    .map(|_| rows.by_ref().take(PLAN_BATCH).collect::<Vec<_>>())
                    .collect();
                let plans = storage::parallel_owned(workers, batches, |_, batch| {
                    let mut part = Self::new(self.cache);
                    let found = part.add_rows(prefix, &outputs, &artifacts, batch, &self.outputs);
                    // Return read errors as data, not the fastest worker's error.
                    Ok((part, found))
                })?;
                for (part, found) in plans {
                    complete &= found?;
                    self.outputs.extend(part.outputs);
                    self.artifacts.merge(part.artifacts);
                    self.members.extend(part.members);
                    self.archived.extend(part.archived);
                    self.replaced += part.replaced;
                }
            }
        }
        if !outputs.current() || !artifacts.current() {
            return Err(invalid("cache directory changed during seed planning"));
        }
        Ok(complete)
    }

    fn add_rows(
        &mut self,
        prefix: &str,
        outputs: &Directory,
        artifacts: &Directory,
        rows: impl IntoIterator<Item = (String, Option<String>)>,
        prior: &BTreeSet<String>,
    ) -> Result<bool> {
        let mut bytes = Vec::with_capacity(4096);
        let mut file = String::new();
        let mut complete = true;
        for (input, recorded) in rows {
            input.clone_into(&mut file);
            file.push_str(".json");
            let name = [prefix, "/", &file].concat();
            if prior.contains(&name) || self.outputs.contains(&name) {
                continue;
            }
            match outputs.read(&file, &mut bytes) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    complete = false;
                    continue;
                }
                Err(source) => {
                    return Err(Error::Io {
                        operation: format!("read {name}"),
                        source,
                    });
                }
            }
            let recorded = recorded.as_deref();
            if let Some(record) = ModuleRecord::matching(&bytes, recorded)
                && let Some(names) = record.data.names()
            {
                let files = Self::local_artifacts(artifacts, names.into_files());
                complete &= self.add_files(name, &record, recorded.is_some(), files)?;
            } else {
                complete &= self.add_output(name, json(&bytes)?, recorded, artifacts)?;
            }
            if bytes.capacity() > BLOCK_BYTES {
                bytes = Vec::with_capacity(4096);
            }
        }
        Ok(complete)
    }

    fn add_output(
        &mut self,
        name: String,
        mut output: Value,
        recorded: Option<&str>,
        artifacts: &Directory,
    ) -> Result<bool> {
        if let Some(recorded) = recorded {
            // A local file can name another build's outputs. Keep the
            // existing string case: a recorded archive may already have
            // been unpacked into the files the local record names.
            let recorded: Value = json(recorded.as_bytes())?;
            if !recorded.is_string() && output["data"] != recorded {
                self.replaced += 1;
                output["data"] = recorded;
            }
        }
        if let Some(data) = output["data"].as_object_mut() {
            data.remove("l");
        }
        let names = mapping::names(&output["data"])?;
        let files = Self::local_artifacts(artifacts, names);
        if files.is_some()
            && output["data"]
                .as_str()
                .is_some_and(|data| data.ends_with(".ltar"))
        {
            self.outputs.insert(name.clone());
            self.archived.insert(name, output);
            return Ok(true);
        }
        self.add_files(name, &output, recorded.is_some(), files)
    }

    fn add_files(
        &mut self,
        name: String,
        output: &impl Serialize,
        required: bool,
        files: Option<Vec<(impl AsRef<str>, u64)>>,
    ) -> Result<bool> {
        if let Some(files) = files {
            for (name, len) in files {
                // Later rows replace the length just as in the batch merge.
                self.artifacts.entry(name.as_ref()).insert_entry(len);
            }
        } else if required {
            return Ok(false);
        }
        self.push(name, output)?;
        Ok(true)
    }

    /// Keep the lengths from the presence checks only for complete outputs.
    fn local_artifacts<T: AsRef<str>>(
        artifacts: &Directory,
        names: impl IntoIterator<Item = T>,
    ) -> Option<Vec<(T, u64)>> {
        let mut files: Vec<_> = names.into_iter().map(|name| (name, 0)).collect();
        if files.iter().any(|(name, _)| executable(name.as_ref())) {
            return None;
        }
        for (name, len) in &mut files {
            *len = artifacts.file_len(name.as_ref()).ok()??;
        }
        Some(files)
    }

    fn push(&mut self, name: String, output: &impl Serialize) -> Result<()> {
        let bytes = encode(output)?;
        self.outputs.insert(name.clone());
        self.members.push(Member::Output {
            name: name.into_boxed_str(),
            data: bytes.into_boxed_slice(),
        });
        Ok(())
    }

    /// The members, once every archived output's files are in the cache.
    fn finish(mut self) -> Result<Vec<Member>> {
        let archived = std::mem::take(&mut self.archived);
        let rows = archived
            .iter()
            .map(|(name, output)| Ok((name.clone(), encode(&output["data"]).and_then(utf8)?)))
            .collect::<Result<BTreeMap<_, _>>>()?;
        let unpacked = archives::expand(&self.cache.join("artifacts"), &rows)?;
        drop(rows);
        for (name, mut output) in archived {
            let descriptor = unpacked
                .get(&name)
                .ok_or_else(|| invalid(format!("{name} names an archive that did not unpack")))?;
            output["data"] = json(descriptor.as_bytes())?;
            for artifact in mapping::names(&output["data"])? {
                if let Entry::Vacant(entry) = self.artifacts.entry(&artifact) {
                    let name = format!("artifacts/{artifact}");
                    let metadata = self
                        .cache
                        .join(&name)
                        .metadata()
                        .operation(format!("read {name}"))?;
                    entry.insert(metadata.len());
                }
            }
            self.push(name, &output)?;
        }
        // Release the planning indexes before allocating the full member list.
        drop(unpacked);
        drop(self.outputs);
        self.artifacts.append_to(&mut self.members);
        Ok(self.members)
    }
}

/// Whether Lake named the artifact `name` as an executable: it gives them
/// the platform's executable extension, none on Unix, and nothing else.
fn executable(name: &str) -> bool {
    Path::new(name)
        .extension()
        .map_or("", |extension| extension.to_str().unwrap_or_default())
        == std::env::consts::EXE_EXTENSION
}

fn utf8(bytes: Vec<u8>) -> Result<String> {
    String::from_utf8(bytes).map_err(|_| invalid("output descriptor is not UTF-8"))
}

/// Spread `members` over [`CHUNKS`] by size, largest first.
/// Keep the sorted members in place. Each bin needs only references, not
/// another allocation large enough to hold all the member records.
fn chunks(members: &mut [Member]) -> Vec<Vec<&Member>> {
    members.sort_unstable_by(|a, b| {
        b.bytes()
            .cmp(&a.bytes())
            .then_with(|| a.sort_name().cmp(&b.sort_name()))
    });
    let mut bins: Vec<(u64, Vec<&Member>)> = (0..CHUNKS.min(members.len()).max(1))
        .map(|_| (0, Vec::new()))
        .collect();
    for member in members.iter() {
        if let Some(bin) = bins.iter_mut().min_by_key(|(total, _)| *total) {
            bin.0 += member.bytes();
            bin.1.push(member);
        }
    }
    bins.into_iter().map(|(_, members)| members).collect()
}

// Each bin is largest first. Count only files we actually have to open,
// not the output records already in memory.
fn long_tail<'a>(members: impl DoubleEndedIterator<Item = &'a Member>) -> bool {
    members
        .rev()
        .take_while(|m| m.bytes() <= SMALL_ARTIFACT)
        .filter(|m| m.inline().is_none())
        .nth(MIN_SMALL_FILES - 1)
        .is_some()
}

fn write_chunk<'a>(
    members: impl ExactSizeIterator<Item = &'a Member>,
    cache: &Path,
    level: i32,
    mut lane: Option<&Mutex<()>>,
) -> Result<(File, Chunk)> {
    let files = members.len();
    let staged = tempfile::tempfile().operation("stage seed chunk")?;
    let hashing = Hashing::new(staged);
    let encoder = zstd::stream::write::Encoder::new(hashing, level).operation("start Zstandard")?;
    let mut tar = tar::Builder::new(encoder);
    let mut reading = None;
    let mut path = String::new();
    for member in members {
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(member.bytes());
        header.set_mode(0o444);
        header.set_mtime(0);
        let name = member.path(&mut path);
        match member.inline() {
            Some(bytes) => tar
                .append_data(&mut header, name, bytes)
                .operation("write seed chunk")?,
            None => {
                // Acquire once at the first small artifact. Larger bodies
                // still have all chunk encoders available.
                if member.bytes() <= SMALL_ARTIFACT
                    && let Some(lane) = lane.take()
                {
                    reading = Some(lane.lock().map_err(|_| Error::Worker)?);
                }
                let file = File::open(cache.join(name)).map_err(|source| Error::Io {
                    operation: format!("open {name}"),
                    source,
                })?;
                let mut checking = crate::lake_hash::Checking::new(file, member.bytes());
                // Tar pulls small reads. Batch large artifacts, but never
                // limit the reader to the planned size: the hash check
                // must see any extra bytes too.
                if member.bytes() >= BLOCK_BYTES as u64 {
                    let reader = io::BufReader::with_capacity(BLOCK_BYTES, &mut checking);
                    tar.append_data(&mut header, name, reader)
                } else {
                    tar.append_data(&mut header, name, &mut checking)
                }
                .operation("write seed chunk")?;
                // Every file a seed takes from the cache is an artifact,
                // which no host may restore under a name its bytes are not.
                let artifact = name
                    .strip_prefix("artifacts/")
                    .ok_or_else(|| invalid(format!("seed member {name} is no artifact")))?;
                crate::lake_hash::expect(artifact, checking.finish())?;
            }
        }
    }
    drop(reading);
    let hashing = tar
        .into_inner()
        .operation("finish seed archive")?
        .finish()
        .operation("finish seed chunk")?;
    let (mut staged, sha256, bytes) = hashing.finish();
    staged.rewind().operation("rewind seed chunk")?;
    Ok((
        staged,
        Chunk {
            sha256: data_encoding::HEXLOWER.encode(&sha256),
            bytes,
            files,
        },
    ))
}

/// Publish a seed of the recorded build, unless a slot holds one already.
pub(crate) fn publish(
    project: &Project,
    kv: &dyn Kv,
    receipt: &Receipt,
    cache: &Path,
    level: i32,
) -> Result<Value> {
    put(
        kv,
        &receipt.identity,
        &project.namespace(),
        cache,
        level,
        || contents(project, receipt, dependencies::snapshots(project)?, cache),
    )
}

/// The upstream snapshots a seed holds every mapping of. It is written
/// before its slot's manifest and names the commit, so a reader that races
/// a publish finds another commit and asks upstream as before.
#[derive(Deserialize, Serialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
struct Upstream {
    commit: String,
    snapshots: Vec<Snapshot>,
}

/// The mapping lists Lake kept for a seed's upstream snapshots
/// (`revisions/<package>/<revision>.jsonl`), so a host the seed fills keeps
/// them as `lake cache get` would, and a seed it publishes in turn still holds
/// those snapshots. A separate object, which older readers never read.
#[derive(Deserialize, Serialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
struct Revisions {
    commit: String,
    /// Each file's text, by its path under `revisions/`.
    files: BTreeMap<String, String>,
}

// Write the same compact JSON as Revisions, but keep only the compressed
// object and a block of the current file. A list can span millions of links.
fn compress_revisions(cache: &Path, commit: &str, upstream: &[Snapshot]) -> Result<Bytes> {
    let mut paths = BTreeMap::new();
    for snapshot in upstream {
        let path = snapshot.revisions(cache);
        let relative = path
            .strip_prefix(cache.join("revisions"))
            .ok()
            .and_then(Path::to_str)
            .ok_or_else(|| invalid("upstream mapping list outside the cache"))?;
        paths.insert(relative.to_owned(), path);
    }
    let compress = "compress upstream mapping lists";
    let mut frame = zstd::Encoder::new(Vec::new(), REVISIONS_LEVEL).operation(compress)?;
    frame.write_all(b"{\"commit\":").operation(compress)?;
    frame.write_all(&encode(&commit)?).operation(compress)?;
    frame.write_all(b",\"files\":{").operation(compress)?;
    for (i, (name, path)) in paths.into_iter().enumerate() {
        if i != 0 {
            frame.write_all(b",").operation(compress)?;
        }
        frame.write_all(&encode(&name)?).operation(compress)?;
        frame.write_all(b":\"").operation(compress)?;
        let read = || format!("read {}", path.display());
        let file = File::open(&path).operation(read())?;
        write_list(file, &mut frame).operation(read())?;
        frame.write_all(b"\"").operation(compress)?;
    }
    frame.write_all(b"}}").operation(compress)?;
    Ok(Bytes::from(frame.finish().operation(compress)?))
}

// JSON escaping is independent for each complete UTF-8 fragment. Leave
// the surrounding quotes to the caller and carry a split scalar forward.
fn write_list(mut file: impl Read, frame: &mut impl Write) -> io::Result<()> {
    let mut block = Vec::with_capacity(BLOCK_BYTES + 4);
    let mut escaped = Vec::new();
    loop {
        let read = file
            .by_ref()
            .take(BLOCK_BYTES as u64)
            .read_to_end(&mut block)?;
        if block.is_empty() {
            return Ok(());
        }
        let text = match str::from_utf8(&block) {
            Ok(text) => text,
            Err(error) if read != 0 && error.error_len().is_none() => {
                str::from_utf8(&block[..error.valid_up_to()]).expect("valid UTF-8 prefix")
            }
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "stream did not contain valid UTF-8",
                ));
            }
        };
        escaped.clear();
        serde_json::to_writer(&mut escaped, text)?;
        frame.write_all(&escaped[1..escaped.len() - 1])?;
        block.drain(..text.len());
    }
}

/// Publish `members` of `cache` as the seed of `identity`, holding every
/// mapping of the `upstream` snapshots.
fn put(
    kv: &dyn Kv,
    identity: &Identity,
    repository: &str,
    cache: &Path,
    level: i32,
    plan: impl FnOnce() -> Result<(Vec<Member>, Vec<Snapshot>)>,
) -> Result<Value> {
    let scope = &identity.scope;
    let commit = identity.revision.as_str();
    let started = Instant::now();
    let slots = manifests(kv, scope, repository)?;
    if slots
        .iter()
        .any(|(_, manifest)| manifest.as_ref().is_some_and(|m| m.commit == commit))
    {
        return Ok(serde_json::json!({ "skipped": "already seeded" }));
    }
    let slot = slots
        .into_iter()
        .min_by_key(|(_, manifest)| manifest.as_ref().map(|m| m.published))
        .map(|(slot, _)| slot)
        .ok_or_else(|| invalid("no seed slots"))?;
    let prefix = prefix(scope, repository, slot)?;
    // Slot selection is optimistic: another publisher can take the slot
    // during planning or packing. Readers still check the chunk hashes.
    // A retry needs neither the local outputs nor their archives. Only plan
    // on a miss, keeping that work outside the seed transfer timer as before.
    let lookup = started.elapsed();
    let (mut members, upstream) = plan()?;
    let started = Instant::now();
    let bins = chunks(&mut members);
    // Sixteen simultaneous opens in one disk directory can spend more
    // CPU contending than packing. Stripe just the small-file tails across
    // four lanes. Never hold a lane over a KV call.
    let lanes = [const { Mutex::new(()) }; SMALL_FILE_STREAMS];
    let share = !storage::on_tmpfs(&cache.join("artifacts"));
    let chunks = parallel(&bins, |index, files| {
        let files = files.iter().copied();
        let lane = (share && long_tail(files.clone())).then(|| &lanes[index % lanes.len()]);
        let (mut staged, chunk) = write_chunk(files, cache, level, lane)?;
        kv.put_from(
            format!("{prefix}/{index}.tar.zst").as_bytes(),
            &mut staged,
            chunk.bytes,
        )
        .map_err(store_error("upload seed chunk"))?;
        Ok(chunk)
    })?;
    drop(bins);
    drop(members);
    kv.put(
        format!("{prefix}/revisions.json.zst").as_bytes(),
        compress_revisions(cache, commit, &upstream)?,
    )
    .map_err(store_error("publish seed upstream mapping lists"))?;
    let record = Upstream {
        commit: commit.to_owned(),
        snapshots: upstream,
    };
    kv.put(
        format!("{prefix}/upstream.json").as_bytes(),
        Bytes::from(encode(&record)?),
    )
    .map_err(store_error("publish seed upstream snapshots"))?;
    let manifest = Manifest {
        commit: commit.to_owned(),
        published: SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_err(|_| invalid("clock precedes the epoch"))?
            .as_secs(),
        chunks,
    };
    kv.put(
        format!("{prefix}/manifest.json").as_bytes(),
        Bytes::from(encode(&manifest)?),
    )
    .map_err(store_error("publish seed manifest"))?;
    Ok(serde_json::json!({
        "slot": slot,
        "files": manifest.chunks.iter().map(|c| c.files).sum::<usize>(),
        "bytes": manifest.chunks.iter().map(|c| c.bytes).sum::<u64>(),
        "upstream": record.snapshots.len(),
        "seconds": (lookup + started.elapsed()).as_secs_f64(),
    }))
}

/// The inputs a seed mapped, by package; restores leave them alone.
pub(crate) type Seeded = BTreeMap<String, BTreeSet<String>>;

/// A seed unpacked beside Lake's cache.
pub(crate) struct Staged {
    replace_outputs: bool,
    directory: tempfile::TempDir,
    /// The seed's upstream mapping lists, by path under `revisions/`.
    revisions: BTreeMap<String, String>,
    files: usize,
    bytes: u64,
    seconds: f64,
}

#[derive(Clone, Copy)]
struct Destination<'a> {
    directory: &'a Path,
    artifacts: &'a Path,
    tmpfs: bool,
}

/// Unpack a chunk: each artifact straight into Lake's `artifacts` folder,
/// unless it holds it already, and each output file into `directory`, which
/// [`Staged::install`] moves into place once upstream mappings are in. Every
/// artifact it adds goes into `added`, so a chunk that fails its check can
/// take them back.
fn unpack(reader: impl Read, target: Destination<'_>, added: &mut String) -> Result<usize> {
    let Destination {
        directory,
        artifacts,
        tmpfs,
    } = target;
    let mut archive = tar::Archive::new(reader);
    let mut name = String::new();
    let mut last_parent = PathBuf::new();
    let mut buffer = tmpfs.then(Vec::new);
    let mut files = 0;
    fs::create_dir_all(artifacts).operation("create Lake artifact directory")?;
    let folder = Folder::open(artifacts).operation("open Lake artifact directory")?;
    for entry in archive.entries().operation("read seed chunk")? {
        let mut entry = entry.operation("read seed entry")?;
        let path = entry.path().operation("read seed entry path")?;
        let Some(relative) = path.to_str().filter(|name| member(name)) else {
            return Err(invalid("seed holds an unexpected path"));
        };
        if entry.header().entry_type() != tar::EntryType::Regular {
            return Err(invalid("seed holds a non-file entry"));
        }
        // Release the borrow of the entry before reading its body.
        relative.clone_into(&mut name);
        files += 1;
        if let Some(artifact) = name.strip_prefix("artifacts/") {
            let len = entry.size();
            if add(&folder, artifact, &mut entry, len, buffer.as_mut())? {
                // Validated artifact names never contain '/'. Keep just the
                // names until verification, not an allocated path per file.
                added.push_str(artifact);
                added.push('/');
            }
            continue;
        }
        let destination = directory.join(&name);
        if let Some(parent) = destination.parent()
            && parent != last_parent
        {
            fs::create_dir_all(parent).operation("create seed directory")?;
            parent.clone_into(&mut last_parent);
        }
        let mut file = File::create_new(&destination).operation("create seed file")?;
        io::copy(&mut entry, &mut file).operation("write seed file")?;
        crate::outputs::installed(&file)?;
    }
    // Drain past tar padding to check the final Zstandard frame and let
    // the download finish hashing the compressed stream.
    io::copy(&mut archive.into_inner(), &mut io::sink()).operation("read seed chunk")?;
    Ok(files)
}

/// Drain warm entries too. Only new names belong to the rollback list.
fn add(
    folder: &Folder<'_>,
    name: &str,
    reader: &mut impl Read,
    len: u64,
    buffer: Option<&mut Vec<u8>>,
) -> Result<bool> {
    let Some(mut staged) = folder
        .stage_missing(name)
        .operation("stage seed artifact")?
    else {
        io::copy(reader, &mut io::sink()).operation("skip seed artifact")?;
        return Ok(false);
    };
    let mut checking = crate::lake_hash::Checking::new(reader, len);
    if let Some(buffer) = buffer {
        // Grow only on misses. Small files need less scratch; even an
        // empty entry needs a nonempty read buffer to check for EOF.
        let needed = len.clamp(1, WRITE_BLOCK as u64) as usize;
        if buffer.len() < needed {
            *buffer = vec![0; needed.next_power_of_two()];
        }
        copy_blocks(&mut checking, staged.writer(), buffer).operation("write seed artifact")?;
    } else {
        io::copy(&mut checking, staged.writer()).operation("write seed artifact")?;
    }
    crate::lake_hash::expect(name, checking.finish())?;
    staged.commit().operation("name seed artifact")
}

/// Coalesce short decoder reads without allocating a writer per artifact.
/// Read through EOF so the Lake hash also checks the actual length.
fn copy_blocks(
    reader: &mut impl Read,
    writer: &mut dyn Write,
    buffer: &mut [u8],
) -> io::Result<()> {
    let mut filled = 0;
    loop {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) => {
                writer.write_all(&buffer[..filled])?;
                return writer.flush();
            }
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
        if filled == buffer.len() {
            writer.write_all(buffer)?;
            filled = 0;
        }
    }
}

/// Download, check and unpack one chunk: its artifacts into `artifacts`,
/// the rest into `directory`. A chunk that fails takes its artifacts back.
fn fetch_chunk(kv: &dyn Kv, key: &str, chunk: &Chunk, target: Destination<'_>) -> Result<usize> {
    let mut added = String::new();
    let result = fetch_checked(kv, key, chunk, target, &mut added);
    if result.is_err() {
        for name in added.split_terminator('/') {
            let path = target.artifacts.join(name);
            if let Err(error) = fs::remove_file(&path) {
                eprintln!(
                    "Lake cache: could not take back {} of a failed seed chunk: {error}",
                    path.display()
                );
            }
        }
    }
    result
}

fn fetch_checked(
    kv: &dyn Kv,
    key: &str,
    chunk: &Chunk,
    target: Destination<'_>,
    added: &mut String,
) -> Result<usize> {
    // Send compressed blocks, not the much larger decoded tar. At most
    // 2 MiB queued over all 16 downloads, plus the active buffers.
    let (reader, writer) = crate::blobs::archive_pipe::<BLOCK_BYTES>(2);
    thread::scope(|scope| {
        let unpacking = scope.spawn(move || {
            let decoder = zstd::stream::read::Decoder::new(reader).operation("start Zstandard")?;
            unpack(decoder, target, added)
        });
        // Flush the final partial block on success. Drop the writer before
        // joining on every path, or the reader can wait forever for EOF.
        let downloaded = (|| {
            let mut hashing = Hashing::new(writer);
            let found = kv
                .get_to(key.as_bytes(), &mut hashing)
                .map_err(store_error("download seed chunk"))?;
            let (mut writer, sha256, bytes) = hashing.finish();
            writer.flush().operation("finish seed chunk")?;
            Ok::<_, Error>((found, sha256, bytes))
        })();
        let unpacked = unpacking.join().unwrap_or(Err(Error::Worker));
        let (found, sha256, bytes) = match (downloaded, &unpacked) {
            (Ok(downloaded), _) => downloaded,
            // Either side failing breaks the other's stream; report both.
            (Err(download), Err(unpack)) => {
                return Err(invalid(format!("{download}; {unpack}")));
            }
            (Err(download), Ok(_)) => return Err(download),
        };
        if found.is_none() {
            return Err(invalid("seed chunk is missing"));
        }
        if bytes != chunk.bytes || data_encoding::HEXLOWER.encode(&sha256) != chunk.sha256 {
            return Err(invalid("seed chunk failed its hash check"));
        }
        let files = unpacked?;
        if files != chunk.files {
            return Err(invalid("seed chunk holds the wrong number of files"));
        }
        Ok(files)
    })
}

/// The seed for a restore that searched `commits`, nearest first: the
/// nearest of them that has one, else the newest. A seed of any commit is
/// sound, since Lake checks every trace and the pool's maps add each input
/// it lacks; the nearer, the fewer they are. Slots turn over on every
/// publish, so an older checkout often has no seeded commit in its history.
fn choose(
    slots: Vec<(&'static str, Option<Manifest>)>,
    commits: &[String],
) -> Option<(&'static str, Manifest)> {
    slots
        .into_iter()
        .filter_map(|(slot, manifest)| manifest.map(|manifest| (slot, manifest)))
        .min_by_key(|(_, manifest)| {
            (
                commits
                    .iter()
                    .position(|commit| *commit == manifest.commit)
                    .unwrap_or(usize::MAX),
                Reverse(manifest.published),
            )
        })
}

/// A published seed a restore chose.
pub(crate) struct Remote {
    // A seed without a matching revision map is only a cache fill. Keep
    // local output records, just as a by-input lookup would.
    replace_outputs: bool,
    slot: &'static str,
    manifest: Manifest,
    /// The upstream snapshots it holds every mapping of.
    pub upstream: BTreeSet<Snapshot>,
}

/// Pick a seed even if no revision map matched (see [`choose`]). Without
/// a map, fill only missing outputs; otherwise install ahead of the map.
pub(crate) fn find(
    kv: &dyn Kv,
    scope: &str,
    repository: &str,
    commit: Option<&str>,
    commits: &[String],
) -> Result<Option<Remote>> {
    let Some((slot, manifest)) = choose(manifests(kv, scope, repository)?, commits) else {
        let target = commit.unwrap_or(repository);
        println!("Lake cache: no seed for {target}; falling back to per-artifact restore");
        return Ok(None);
    };
    if let Some(commit) = commit
        && manifest.commit != commit
    {
        let distance = commits
            .iter()
            .position(|c| *c == manifest.commit)
            .map_or_else(
                || "not an ancestor".to_owned(),
                |n| format!("{n} commits behind HEAD"),
            );
        println!(
            "Lake cache: no seed for {commit}; seeding from {} ({distance}), then the pool's maps",
            manifest.commit
        );
    } else if commit.is_none() {
        println!(
            "Lake cache: no matching revision map; seeding from {} before checking targets",
            manifest.commit
        );
    }
    let key = format!("{}/upstream.json", prefix(scope, repository, slot)?);
    let upstream = kv
        .get(key.as_bytes())
        .map_err(store_error("read seed upstream snapshots"))?
        .map(|bytes| json::<Upstream>(&bytes))
        .transpose()?
        .filter(|record| record.commit == manifest.commit)
        .map(|record| record.snapshots.into_iter().collect())
        .unwrap_or_default();
    Ok(Some(Remote {
        replace_outputs: commit.is_some(),
        slot,
        manifest,
        upstream,
    }))
}

// Count even unrelated entries and private files. Stop at the cutoff,
// without reading file metadata, and keep full parallelism on probe errors.
fn fewer_artifacts(path: &Path, limit: usize) -> bool {
    let mut entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) => return error.kind() == io::ErrorKind::NotFound,
    };
    for _ in 0..limit {
        match entries.next() {
            None => return true,
            Some(Err(_)) => return false,
            Some(Ok(_)) => {}
        }
    }
    false
}

// On a fresh disk cache the streams contend to create files in one folder.
// For thousands of files per single-range chunk, favor fewer writers even
// at the cost of extra request rounds. Manifest hints only affect scheduling.
fn unpack_width(chunks: &[Chunk], offline: bool, target: Destination<'_>) -> usize {
    if target.tmpfs {
        return storage::WORKERS;
    }
    let (width, limit) = if offline || chunks.iter().all(|chunk| chunk.bytes > TWO_RANGES) {
        (COLD_DISK_STREAMS, 1)
    } else if chunks
        .iter()
        .all(|chunk| chunk.files >= DENSE_CHUNK_FILES && chunk.bytes <= ONE_RANGE)
    {
        // A few files left by an interrupted seed do not make a warm
        // cache. Treat fewer entries than a quarter of the minimum member
        // count as cold. Cap the probe at 8,192 even for a bogus manifest.
        let limit = chunks.len().min(CHUNKS) * DENSE_CHUNK_FILES / 4;
        (SMALL_FILE_STREAMS, limit)
    } else {
        return storage::WORKERS;
    };
    if fewer_artifacts(target.artifacts, limit) {
        width
    } else {
        storage::WORKERS
    }
}

// Decode the escapes used by JSONL. The closing quote and each escape
// may be split from the preceding bytes by a decoder buffer boundary.
fn read_list(input: &mut impl BufRead) -> Option<String> {
    let mut text = Vec::new();
    let mut escaped = false;
    loop {
        let block = input.fill_buf().ok()?;
        if block.is_empty() {
            return None;
        }
        for (i, &byte) in block.iter().enumerate() {
            if escaped {
                text.push(match byte {
                    b'"' | b'\\' => byte,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    _ => return None,
                });
                escaped = false;
            } else {
                match byte {
                    b'"' => {
                        input.consume(i + 1);
                        return String::from_utf8(text).ok();
                    }
                    b'\\' => escaped = true,
                    0..=0x1f => return None,
                    _ => text.push(byte),
                }
            }
        }
        let len = block.len();
        input.consume(len);
    }
}

// The publisher writes a compact envelope, with sorted paths known from
// upstream.json. Match its structural bytes exactly, decoding each list
// directly into its final allocation. Other encodings, racing slots and
// errors go through the general decoder below, before installing anything.
fn compact_revisions(
    bytes: &[u8],
    commit: &str,
    upstream: &BTreeSet<Snapshot>,
) -> Option<Revisions> {
    if upstream.is_empty() {
        return None;
    }
    let names = upstream
        .iter()
        .map(|snapshot| {
            format!(
                "{}/{}.jsonl",
                package_name(&snapshot.package),
                snapshot.revision
            )
        })
        .collect::<BTreeSet<_>>();
    let decoder = zstd::Decoder::with_buffer(bytes).ok()?;
    let mut input = io::BufReader::with_capacity(BLOCK_BYTES, decoder);
    let mut actual = Vec::new();
    let mut prefix = b"{\"commit\":".to_vec();
    prefix.extend(encode(&commit).ok()?);
    prefix.extend(b",\"files\":{");
    let mut files = BTreeMap::new();
    for name in names {
        prefix.extend(encode(&name).ok()?);
        prefix.extend(b":\"");
        actual.resize(prefix.len(), 0);
        input.read_exact(&mut actual).ok()?;
        if actual != prefix {
            return None;
        }
        files.insert(name, read_list(&mut input)?);
        prefix.clear();
        prefix.push(b',');
    }
    // Require both the end of the JSON and a clean end of the zstd stream.
    let mut end = [0; 2];
    input.read_exact(&mut end).ok()?;
    if &end != b"}}" || !input.fill_buf().ok()?.is_empty() {
        return None;
    }
    Some(Revisions {
        commit: commit.to_owned(),
        files,
    })
}

fn decode_revisions(
    bytes: Bytes,
    commit: &str,
    upstream: &BTreeSet<Snapshot>,
) -> Result<Revisions> {
    if let Some(lists) = compact_revisions(&bytes, commit, upstream) {
        return Ok(lists);
    }
    let raw = zstd::decode_all(&bytes[..]).operation("decode upstream mapping lists")?;
    drop(bytes);
    json(&raw)
}

impl Remote {
    /// Download the seed, its artifacts straight into Lake's cache in `cache`
    /// and its output files beside it.
    pub fn fetch(
        &self,
        kv: &dyn Kv,
        scope: &str,
        repository: &str,
        cache: &Path,
        offline: bool,
    ) -> Result<Staged> {
        let started = Instant::now();
        let state = cache.join("covalence");
        fs::create_dir_all(&state).operation("create local pool directory")?;
        let directory = tempfile::tempdir_in(&state).operation("create seed directory")?;
        let prefix = prefix(scope, repository, self.slot)?;
        let artifacts = cache.join("artifacts");
        let target = Destination {
            directory: directory.path(),
            artifacts: &artifacts,
            tmpfs: storage::on_tmpfs(cache),
        };
        let width = unpack_width(&self.manifest.chunks, offline, target);
        let files = storage::parallel_with(width, &self.manifest.chunks, |index, chunk| {
            fetch_chunk(kv, &format!("{prefix}/{index}.tar.zst"), chunk, target)
        })?;
        let revisions = if self.upstream.is_empty() {
            BTreeMap::new()
        } else {
            let key = format!("{prefix}/revisions.json.zst");
            kv.get(key.as_bytes())
                .map_err(store_error("read seed upstream mapping lists"))?
                .map(|bytes| decode_revisions(bytes, &self.manifest.commit, &self.upstream))
                .transpose()?
                // Another commit's lists raced the reader: leave them out.
                .filter(|lists| lists.commit == self.manifest.commit)
                .map(|lists| lists.files)
                .unwrap_or_default()
        };
        Ok(Staged {
            replace_outputs: self.replace_outputs,
            directory,
            revisions,
            files: files.into_iter().sum(),
            bytes: self.manifest.chunks.iter().map(|c| c.bytes).sum(),
            seconds: started.elapsed().as_secs_f64(),
        })
    }
}

impl Staged {
    /// Move the seed's output files into Lake's cache, after the artifacts
    /// they name. Returns the inputs it mapped.
    pub fn install(self, cache: &Path) -> Result<Seeded> {
        let started = Instant::now();
        for (relative, text) in self.revisions {
            let mut parts = relative.split('/');
            let (Some(package), Some(file), None) = (parts.next(), parts.next(), parts.next())
            else {
                return Err(invalid("invalid upstream mapping list path"));
            };
            mapping::segment_path(package)?;
            if !file
                .strip_suffix(".jsonl")
                .is_some_and(|revision| mapping::hex(revision, 40))
            {
                return Err(invalid("invalid upstream mapping list name"));
            }
            let path = cache.join("revisions").join(package).join(file);
            if !path.exists() {
                fs::create_dir_all(cache.join("revisions").join(package))
                    .operation("create upstream mapping directory")?;
                crate::atomic::write(&path, text, "write upstream mapping list")?;
            }
        }
        let seeded = install_outputs(
            &self.directory.path().join("outputs"),
            &cache.join("outputs"),
            self.replace_outputs,
        )?;
        println!(
            "Lake cache: seeded {} files ({:.1} GB) in {:.1} s, installed {} output files in {:.1} s",
            self.files,
            self.bytes as f64 / 1e9,
            self.seconds,
            seeded.values().map(BTreeSet::len).sum::<usize>(),
            started.elapsed().as_secs_f64(),
        );
        Ok(seeded)
    }
}

// Collect the exact package and input names before publishing the private
// tree. Only unpacked, regular output files belong here, never artifacts.
fn staged_outputs(source: &Path) -> Result<Vec<(String, Vec<String>)>> {
    let mut packages = Vec::new();
    match source.symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(packages),
        Err(error) => return Err(error).operation("inspect seed outputs"),
        Ok(metadata) if !metadata.is_dir() => {
            return Err(invalid("invalid seed outputs directory"));
        }
        _ => {}
    }
    for entry in fs::read_dir(source).operation("read seed directory")? {
        let entry = entry.operation("read seed directory")?;
        let package = entry
            .file_name()
            .into_string()
            .map_err(|_| invalid("invalid seed package"))?;
        mapping::segment_path(&package)?;
        if !entry
            .file_type()
            .operation("read seed entry type")?
            .is_dir()
        {
            return Err(invalid("seed output file outside a package"));
        }
        let mut files = Vec::new();
        for file in fs::read_dir(entry.path()).operation("read seed package")? {
            let file = file.operation("read seed package")?;
            let name = file
                .file_name()
                .into_string()
                .map_err(|_| invalid("invalid seed output name"))?;
            let kind = file.file_type().operation("read seed entry type")?;
            if !kind.is_file() || !output_name(&name) {
                return Err(invalid("invalid seed output file"));
            }
            files.push(name);
        }
        packages.push((package, files));
    }
    Ok(packages)
}

// Never replace even an empty directory: Lake may already be using it.
// If another writer won or the filesystem lacks this operation, fall back
// to publishing the contents individually.
#[cfg(target_os = "linux")]
fn move_new_directory(source: &Path, destination: &Path) -> bool {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, source, CWD, destination, RenameFlags::NOREPLACE).is_ok()
}

#[cfg(not(target_os = "linux"))]
fn move_new_directory(_source: &Path, _destination: &Path) -> bool {
    false
}

fn install_outputs(source: &Path, outputs: &Path, replace: bool) -> Result<Seeded> {
    let packages = staged_outputs(source)?;
    let mut seeded = Seeded::new();
    if packages.is_empty() {
        return Ok(seeded);
    }
    // A shared cache may have outputs for other packages but none for
    // this one. Publish the largest missing subtree in one step.
    let moved_tree = move_new_directory(source, outputs);
    for (package, files) in packages {
        let from = source.join(&package);
        let to = outputs.join(&package);
        let moved = moved_tree || move_new_directory(&from, &to);
        if !moved {
            fs::create_dir_all(&to).operation("create Lake cache directory")?;
        }
        let mut inputs = BTreeSet::new();
        for mut file in files {
            if !moved {
                if replace {
                    fs::rename(from.join(&file), to.join(&file)).operation("install seed file")?;
                } else if let Err(error) = fs::hard_link(from.join(&file), to.join(&file)) {
                    if error.kind() == io::ErrorKind::AlreadyExists {
                        continue;
                    }
                    return Err(error).operation("link seed file");
                }
            }
            file.truncate(file.len() - ".json".len());
            inputs.insert(file);
        }
        if !inputs.is_empty() {
            seeded.insert(package, inputs);
        }
    }
    Ok(seeded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use covalence_kv_memory::MemoryKv;

    const SCOPE: &str = "linux-x86_64/t";

    fn fetch(
        kv: &Arc<dyn Kv>,
        scope: &str,
        repository: &str,
        commit: &str,
        commits: &[String],
        cache: &Path,
    ) -> Result<Option<Staged>> {
        find(&**kv, scope, repository, Some(commit), commits)?
            .map(|remote| remote.fetch(&**kv, scope, repository, cache, false))
            .transpose()
    }
    const REPOSITORY: &str = "o/r";
    const OUTPUT: &str = "outputs/p/00000000000000aa.json";

    fn commit(n: u8) -> String {
        format!("{n:040}")
    }

    /// A publisher's Lake cache with one unpacked module, its archive and a
    /// native object, and the receipt of the build that checked them.
    fn publisher() -> (tempfile::TempDir, Project, Receipt) {
        let dir = tempfile::tempdir().unwrap();
        let files: [(&str, &[u8]); 9] = [
            ("cache/artifacts/1c5115b155354754.olean", &[1; 300_000]),
            ("cache/artifacts/a84401232eb136a6.ilean", b"ilean"),
            ("cache/artifacts/0000000000000003.ltar", &[3; 70_000]),
            ("cache/artifacts/e6f0e8e9581aa794.o", b"object"),
            (
                "cache/outputs/p/00000000000000aa.json",
                br#"{"service": null, "data": {"o": ["1c5115b155354754.olean"], "i": "a84401232eb136a6.ilean", "l": "0000000000000003.ltar"}}"#,
            ),
            (
                "cache/outputs/p/00000000000000bb.json",
                br#"{"service": null, "data": "e6f0e8e9581aa794.o"}"#,
            ),
            ("cache/artifacts/0000000000000005", b"executable"),
            (
                "cache/outputs/p/00000000000000cc.json",
                br#"{"service": null, "data": "0000000000000005"}"#,
            ),
            (
                "record/packages/p.jsonl",
                b"\"2026-03-17\"\n[\"00000000000000aa\",\"0000000000000003.ltar\"]\n[\"00000000000000bb\",\"e6f0e8e9581aa794.o\"]\n[\"00000000000000cc\",\"0000000000000005\"]\n",
            ),
        ];
        for (name, bytes) in files {
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        let project = Project {
            root: dir.path().to_owned(),
            workspace: String::new(),
            repository: REPOSITORY.into(),
            record: dir.path().join("record"),
            lean: Default::default(),
        };
        let receipt = Receipt {
            identity: Identity {
                scope: SCOPE.into(),
                revision: commit(1),
            },
            packages: BTreeMap::from([("p".into(), String::new())]),
            artifacts: dir.path().join("cache/artifacts"),
            targets: Vec::new(),
            pooled: BTreeSet::new(),
        };
        (dir, project, receipt)
    }

    #[test]
    fn seed_modules_keep_record_bytes_and_require_all_seven_files() {
        let (dir, _, _) = publisher();
        let cache = dir.path().join("cache");
        let input = "0123456789abcdef";
        let path = cache.join(format!("outputs/p/{input}.json"));
        let data = r#"{
            "rs":"0000000000000007.ir.sig", "r":"0000000000000006.ir",
            "o":["0000000000000003.olean", "0000000000000004.olean.server",
                 "0000000000000005.olean.private"],
            "m":true, "i":"0000000000000002.ilean", "c":"0000000000000001.c"
        }"#;
        let text = format!(r#"{{"service":null, "schemaVersion":"2026-02-25", "data":{data}}}"#);
        fs::write(&path, &text).unwrap();
        let output: Value = json(text.as_bytes()).unwrap();
        let descriptor = output["data"].to_string();
        let names = mapping::names(&output["data"]).unwrap();
        let plan = |recorded: Option<&str>| {
            let mut seed = Contents::new(&cache);
            let complete = seed
                .add_package(
                    "p",
                    std::iter::once((input.into(), recorded.map(str::to_owned))),
                )
                .unwrap();
            (complete, seed.replaced, seed.finish().unwrap())
        };
        for name in &names[..6] {
            fs::write(cache.join("artifacts").join(name), b"module").unwrap();
        }
        let (complete, _, members) = plan(Some(&descriptor));
        assert!(!complete && members.is_empty());
        let (complete, _, members) = plan(None);
        assert!(complete);
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].inline().unwrap(), encode(&output).unwrap());
        fs::write(cache.join("artifacts").join(&names[6]), b"module").unwrap();
        for recorded in [
            None,
            Some(descriptor.as_str()),
            Some(r#""0000000000000000.ltar""#),
        ] {
            let (complete, replaced, members) = plan(recorded);
            assert!(complete);
            assert_eq!(replaced, 0);
            assert_eq!(members.len(), 8);
            assert_eq!(members[0].inline().unwrap(), encode(&output).unwrap());
        }
        let changed = descriptor.replace("true", "false");
        let (_, replaced, members) = plan(Some(&changed));
        assert_eq!(replaced, 1);
        assert_eq!(
            members[0].inline().unwrap(),
            output.to_string().replace("true", "false").as_bytes()
        );

        // The same seven names in a positional array must stay an array.
        let data = &output["data"];
        let array = serde_json::json!({
            "service": null, "schemaVersion": "2026-02-25",
            "data": [data["c"], data["i"], true, data["o"], data["r"], data["rs"]]
        });
        let bytes = encode(&array).unwrap();
        fs::write(path, &bytes).unwrap();
        let (_, _, members) = plan(None);
        assert_eq!(members[0].inline().unwrap(), bytes);
    }

    #[test]
    fn an_incomplete_output_contributes_none_of_its_artifacts() {
        let (dir, project, receipt) = publisher();
        let cache = dir.path().join("cache");
        // The olean is present, but the second name is not a file.
        let path = cache.join("artifacts/a84401232eb136a6.ilean");
        fs::remove_file(&path).unwrap();
        fs::create_dir(path).unwrap();
        let (members, _) = contents(&project, &receipt, Vec::new(), &cache).unwrap();
        let names: BTreeSet<_> = members.iter().map(|m| m.name()).collect();
        assert_eq!(
            names,
            BTreeSet::from([
                "outputs/p/00000000000000bb.json".into(),
                "artifacts/e6f0e8e9581aa794.o".into(),
            ])
        );
    }

    #[test]
    fn planning_follows_leaf_links_and_checks_even_late_records_of_incomplete_snapshots() {
        use std::os::unix::fs::symlink;

        let (dir, _, _) = publisher();
        let cache = dir.path().join("cache");
        let outputs = cache.join("outputs/p");
        let artifacts = cache.join("artifacts");
        let rows = || (0..64).map(|i| (format!("{i:016x}"), None));
        // Only the last record exists. Still include it, but not the snapshot.
        let record = outputs.join("record");
        symlink("record", outputs.join("000000000000003f.json")).unwrap();
        let link = "0000000000000007.ir";
        symlink("target", artifacts.join(link)).unwrap();
        fs::write(artifacts.join("target"), b"contents").unwrap();
        let text = format!(r#"{{"data":"{link}"}}"#);
        fs::write(&record, &text).unwrap();
        let mut seed = Contents::new(&cache);
        assert!(!seed.add_package("p", rows()).unwrap());
        assert_eq!(seed.artifacts.by_suffix[".ir"][&7], 8);
        assert_eq!(seed.members.len(), 1);

        let mut bad = text.into_bytes();
        bad.resize(2 * BLOCK_BYTES, b' ');
        bad.push(b'!');
        fs::write(outputs.join("000000000000003e.json"), bad).unwrap();
        assert!(matches!(
            Contents::new(&cache).add_package("p", rows()),
            Err(Error::Json { .. })
        ));
    }

    #[test]
    fn batched_planning_preserves_errors_coverage_and_recorded_outputs() {
        let (dir, _, _) = publisher();
        let cache = dir.path().join("cache");
        let end = PLAN_BATCH * PLAN_BATCHES;
        let output = |i: usize| format!("outputs/q/{i:016x}.json");
        let rows = || (0..end + 1).map(|i| (format!("{i:016x}"), None));
        fs::create_dir(cache.join("outputs/q")).unwrap();
        let early = cache.join(output(PLAN_BATCH - 1));
        let late = cache.join(output(PLAN_BATCH));
        fs::write(&early, r#"{"data":"../bad"}"#).unwrap();
        fs::write(&late, "{").unwrap();
        for workers in [1, 4] {
            // Missing inputs don't hide errors, and the earlier batch wins.
            let error = Contents::new(&cache)
                .add_package_with("outputs/q", rows(), workers)
                .unwrap_err();
            assert_eq!(error.to_string(), "invalid artifact filename");
        }
        for workers in [1, 4] {
            for i in [0, PLAN_BATCH, end] {
                fs::write(cache.join(output(i)), r#"{"data":"e6f0e8e9581aa794.o"}"#).unwrap();
            }
            fs::write(&early, r#"{"data":"0000000000000003.ltar"}"#).unwrap();
            let mut seed = Contents::new(&cache);
            let recorded = rows().enumerate().map(|(i, (input, _))| {
                let data = (i == end).then(|| r#"["e6f0e8e9581aa794.o"]"#.into());
                (input, data)
            });
            assert!(
                !seed
                    .add_package_with("outputs/q", recorded, workers)
                    .unwrap()
            );
            // Already selected records must not be reopened for a later snapshot.
            fs::write(&late, "{").unwrap();
            assert!(!seed.add_package_with("outputs/q", rows(), workers).unwrap());
            assert_eq!(seed.outputs.len(), 4);
            assert_eq!(seed.archived.len(), 1);
            assert!(seed.archived.contains_key(&output(PLAN_BATCH - 1)));
            assert_eq!(
                seed.artifacts
                    .by_suffix
                    .values()
                    .map(HashMap::len)
                    .sum::<usize>(),
                1
            );
            assert_eq!(seed.artifacts.by_suffix[".o"][&0xe6f0e8e9581aa794], 6);
            assert_eq!(seed.replaced, 1);
            assert_eq!(seed.members.len(), 3);
            for (member, i) in seed.members.iter().zip([0, PLAN_BATCH, end]) {
                assert_eq!(member.name(), output(i));
            }
            assert_eq!(
                seed.members[2].inline().unwrap(),
                br#"{"data":["e6f0e8e9581aa794.o"]}"#
            );
        }
    }

    #[test]
    fn detached_directories_cannot_supply_seed_members() {
        for (relative, workers) in [
            ("outputs/p", 1),
            ("artifacts", 1),
            ("outputs/p", 4),
            ("artifacts", 4),
        ] {
            let (dir, _, _) = publisher();
            let cache = dir.path().join("cache");
            let rows = (0..2 * PLAN_BATCH).map(|i| {
                if i == 32 {
                    fs::rename(cache.join(relative), cache.join("old")).unwrap();
                    fs::create_dir(cache.join(relative)).unwrap();
                }
                (format!("{i:016x}"), None)
            });
            let error = Contents::new(&cache)
                .add_package_with("outputs/p", rows, workers)
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                "cache directory changed during seed planning"
            );
        }
    }

    #[test]
    fn grouped_artifacts_preserve_full_names_lengths_and_tar_order() {
        let mut first = Artifacts::default();
        let mut later = Artifacts::default();
        let mut expected = BTreeMap::new();
        // Same hash across different outputs can name several distinct files.
        for hash in [0, 1, 0xf, 0x10, u64::MAX] {
            for suffix in ["", ".o", ".olean.private", ".O-1_..private"] {
                let name = format!("{hash:016x}{suffix}");
                first.entry(&name).insert_entry(7);
                expected.insert(format!("artifacts/{name}"), 7);
            }
        }
        let changed = "0000000000000001.o";
        later.entry(changed).insert_entry(10);
        expected.insert(format!("artifacts/{changed}"), 10);
        first.merge(later);
        // Expanding an archive fills only missing names.
        first.entry(changed).or_insert(9);
        let output = "outputs/p/0000000000000000.json";
        expected.insert(output.to_owned(), 7);
        let mut members = vec![Member::Output {
            name: output.into(),
            data: Box::new([0; 7]),
        }];
        first.append_to(&mut members);
        chunks(&mut members);
        let mut expected: Vec<_> = expected.into_iter().collect();
        expected.sort_by_key(|(_, len)| Reverse(*len));
        let actual: Vec<_> = members.iter().map(|m| (m.name(), m.bytes())).collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn seed_bins_preserve_order_and_payloads_on_ties() {
        assert_eq!(chunks(&mut []).len(), 1);
        // Equal totals choose the first bin, equal sizes sort by name.
        // Zero-length files do not change which bin is lightest.
        let mut members: Vec<_> = (0..2 * CHUNKS + 2)
            .rev()
            .map(|i| {
                let len = match i / CHUNKS {
                    0 => 4096,
                    1 => 9,
                    _ => 0,
                };
                Member::Output {
                    name: format!("outputs/p/{i:016x}.json").into_boxed_str(),
                    data: vec![i as u8; len as usize].into_boxed_slice(),
                }
            })
            .collect();
        let bins = chunks(&mut members);
        assert_eq!(bins.len(), CHUNKS);
        for (i, bin) in bins.iter().enumerate() {
            let mut expected = vec![i, i + CHUNKS];
            if i == 0 {
                expected.extend([2 * CHUNKS, 2 * CHUNKS + 1]);
            }
            assert_eq!(bin.len(), expected.len());
            for (member, index) in bin.iter().zip(expected) {
                assert_eq!(member.name(), format!("outputs/p/{index:016x}.json"));
                let body = member.inline().unwrap();
                assert_eq!(body.len() as u64, member.bytes());
                assert!(body.iter().all(|&byte| byte == index as u8));
            }
        }
    }

    #[test]
    fn packing_a_shared_tail_preserves_bytes_and_checks_the_last_file() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path();
        fs::create_dir(cache.join("artifacts")).unwrap();
        let artifact = |bytes: &[u8]| {
            let name = format!("artifacts/{:016x}.ir", crate::lake_hash::of(bytes));
            fs::write(cache.join(&name), bytes).unwrap();
            Member::Artifact {
                hash: crate::lake_hash::of(bytes),
                suffix: ".ir".into(),
                bytes: bytes.len() as u64,
            }
        };
        let mut members = vec![
            artifact(&vec![1; SMALL_ARTIFACT as usize + 1]),
            artifact(&vec![2; SMALL_ARTIFACT as usize]),
            Member::Output {
                name: "outputs/p/0000000000000001.json".into(),
                data: Box::new([0; 16]),
            },
        ];
        members.extend((0..MIN_SMALL_FILES - 2).map(|i| artifact(&i.to_le_bytes())));
        assert!(!long_tail(members.iter()));
        members.push(artifact(b"last"));
        assert!(long_tail(members.iter()));

        let lane = Mutex::new(());
        let pack = |lane| {
            let (mut file, chunk) = write_chunk(members.iter(), cache, 3, lane)?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).unwrap();
            Ok::<_, Error>((bytes, chunk.sha256, chunk.bytes, chunk.files))
        };
        let expected = pack(None).unwrap();
        assert_eq!(pack(Some(&lane)).unwrap(), expected);
        let last = cache.join(members.last().unwrap().name());
        for bad in [b"lost".as_slice(), b"las", b"last!"] {
            fs::write(&last, bad).unwrap();
            assert!(pack(Some(&lane)).is_err());
            assert!(lane.try_lock().is_ok());
        }
        fs::write(last, b"last").unwrap();
        assert_eq!(pack(Some(&lane)).unwrap(), expected);
    }

    #[test]
    fn a_change_after_planning_cannot_publish_a_seed() {
        let kv = MemoryKv::default();
        publish_at(&kv, 1);
        let (dir, project, mut receipt) = publisher();
        receipt.identity.revision = commit(2);
        let cache = dir.path().join("cache");
        let ilean = "artifacts/a84401232eb136a6.ilean";
        let olean = "artifacts/1c5115b155354754.olean";
        // The large file crosses several read buffers. Check both a
        // corrupted last byte and growth beyond the planned length.
        let mut changed = vec![1; 300_000];
        changed[299_999] = 2;
        for (name, bytes, reason) in [
            (ilean, b"wrong".as_slice(), "holds other bytes"),
            (ilean, b"cut", "changed while"),
            (olean, &changed, "holds other bytes"),
            (olean, &vec![1; 300_001], "changed while"),
        ] {
            let path = cache.join(name);
            let original = fs::read(&path).unwrap();
            let (members, _) = contents(&project, &receipt, Vec::new(), &cache).unwrap();
            fs::write(&path, bytes).unwrap();
            let error = put(&kv, &receipt.identity, REPOSITORY, &cache, 6, || {
                Ok((members, vec![]))
            })
            .unwrap_err();
            assert!(error.to_string().contains(reason), "{error}");
            fs::write(&path, original).unwrap();
        }
        let kept = manifests(&kv, SCOPE, REPOSITORY)
            .unwrap()
            .into_iter()
            .filter_map(|(_, manifest)| manifest.map(|m| m.commit))
            .collect::<Vec<_>>();
        assert_eq!(kept, [commit(1)]);
    }

    #[test]
    fn a_seed_holds_the_recorded_outputs_not_another_builds_local_record() {
        let (dir, project, receipt) = publisher();
        let cache = dir.path().join("cache");
        let named = |bytes: &[u8]| format!("{:016x}.olean", crate::lake_hash::of(bytes));
        let (recorded, other) = (named(b"this build's module"), named(b"an older module"));
        fs::write(
            cache.join("artifacts").join(&recorded),
            b"this build's module",
        )
        .unwrap();
        fs::write(cache.join("artifacts").join(&other), b"an older module").unwrap();
        // Lake's local file for the input names another build's olean.
        fs::write(
            cache.join("outputs/p/00000000000000ee.json"),
            format!(r#"{{"service": null, "data": {{"o": ["{other}"]}}}}"#),
        )
        .unwrap();
        let mapping = project.mapping("p");
        let mut rows = fs::read_to_string(&mapping).unwrap();
        rows.push_str(&format!(
            "[\"00000000000000ee\",{{\"o\":[\"{recorded}\"]}}]\n"
        ));
        fs::write(&mapping, rows).unwrap();
        let (members, _) = contents(&project, &receipt, Vec::new(), &cache).unwrap();
        let output = members
            .iter()
            .find(|member| member.name() == "outputs/p/00000000000000ee.json")
            .and_then(|member| member.inline())
            .map(|bytes| json::<Value>(bytes).unwrap())
            .unwrap();
        assert_eq!(output["data"]["o"][0], recorded.as_str());
        let names: BTreeSet<_> = members.iter().map(|member| member.name()).collect();
        assert!(names.contains(format!("artifacts/{recorded}").as_str()));
        assert!(!names.contains(format!("artifacts/{other}").as_str()));
    }

    #[test]
    fn streamed_revisions_match_the_original_json_across_utf8_boundaries() {
        let cache = tempfile::tempdir().unwrap();
        let mut files = BTreeMap::new();
        let mut snapshots = Vec::new();
        for (i, package) in ["z", "mathlib", "batteries", "Cli"].into_iter().enumerate() {
            let snapshot = Snapshot {
                package: package.into(),
                revision: commit(1),
                scope: "t/upstream".into(),
            };
            let path = snapshot.revisions(cache.path());
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut text = String::new();
            if i != 0 {
                text.push_str(&"a".repeat(BLOCK_BYTES - i));
                text.push_str("🦀\"\\\r\n\t\0λ");
                text.push_str(&"\n".repeat(BLOCK_BYTES));
            }
            fs::write(path, &text).unwrap();
            files.insert(format!("{package}/{}.jsonl", snapshot.revision), text);
            snapshots.push(snapshot);
        }
        snapshots.push(snapshots[0].clone());
        let expected = Revisions {
            commit: commit(2),
            files,
        };
        let compressed = compress_revisions(cache.path(), &expected.commit, &snapshots).unwrap();
        let raw = zstd::decode_all(&compressed[..]).unwrap();
        assert_eq!(raw, encode(&expected).unwrap());
    }

    #[test]
    fn compact_lists_decode_split_escapes_and_utf8_in_path_order() {
        let cache = tempfile::tempdir().unwrap();
        let mut files = BTreeMap::new();
        let mut upstream = Vec::new();
        for package in ["«a»", "z", "b"] {
            let snapshot = Snapshot {
                package: package.into(),
                revision: commit(1),
                scope: "t/upstream".into(),
            };
            let path = snapshot.revisions(cache.path());
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let name = format!("{}/{}.jsonl", package_name(package), snapshot.revision);
            let text = if package == "b" {
                String::new()
            } else {
                "🦀\"\\\r\n\tλ".repeat(BLOCK_BYTES)
            };
            fs::write(path, &text).unwrap();
            files.insert(name, text);
            upstream.push(snapshot);
        }
        let bytes = compress_revisions(cache.path(), &commit(2), &upstream).unwrap();
        let lists = compact_revisions(&bytes, &commit(2), &upstream.into_iter().collect()).unwrap();
        assert_eq!(lists.files, files);
    }

    #[test]
    fn revision_reader_requires_complete_valid_json_and_frames() {
        let upstream = BTreeSet::from([Snapshot {
            package: "p".into(),
            revision: commit(1),
            scope: "t/upstream".into(),
        }]);
        let name = format!("p/{}.jsonl", commit(1));
        let prefix = format!(r#"{{"commit":"c","files":{{"{name}":""#);
        let frame = |raw: &[u8]| zstd::encode_all(raw, 1).unwrap();
        for tail in [
            br#"\q"}}"#.as_slice(),
            b"\t\"}}",
            b"\xff\"}}",
            b"x\"}",
            b"x\"}}0",
        ] {
            let bytes = frame(&[prefix.as_bytes(), tail].concat());
            assert!(decode_revisions(bytes.into(), "c", &upstream).is_err());
        }
        let mut bytes = frame(format!(r#"{prefix}x"}}}}"#).as_bytes());
        bytes.push(0);
        assert!(decode_revisions(bytes.into(), "c", &upstream).is_err());

        // Valid JSON outside the compact subset still uses serde's semantics.
        let bytes = frame(format!(r#"{prefix}\u03bb"}}}}"#).as_bytes());
        let lists = decode_revisions(bytes.into(), "c", &upstream).unwrap();
        assert_eq!(lists.files[&name], "λ");
    }

    #[test]
    fn a_bad_final_revision_block_does_not_publish_the_seed() {
        let (dir, _, receipt) = publisher();
        let cache = dir.path().join("cache");
        let snapshot = Snapshot {
            package: "mathlib".into(),
            revision: commit(1),
            scope: "t/upstream".into(),
        };
        let path = snapshot.revisions(&cache);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let kv = MemoryKv::default();
        let prefix = prefix(SCOPE, REPOSITORY, "a").unwrap();
        for tail in [0xff, 0xf0] {
            let mut bytes = vec![b' '; BLOCK_BYTES];
            bytes.push(tail);
            fs::write(&path, bytes).unwrap();
            let err = put(&kv, &receipt.identity, REPOSITORY, &cache, 3, || {
                Ok((vec![], vec![snapshot.clone()]))
            })
            .unwrap_err();
            assert!(
                matches!(err, Error::Io { source, .. } if source.kind() == io::ErrorKind::InvalidData)
            );
            for file in ["revisions.json.zst", "upstream.json", "manifest.json"] {
                assert!(
                    kv.get(format!("{prefix}/{file}").as_bytes())
                        .unwrap()
                        .is_none()
                );
            }
        }
    }

    #[test]
    fn a_seed_holds_every_mapping_of_a_complete_upstream_snapshot() {
        let (dir, project, receipt) = publisher();
        let cache = dir.path().join("cache");
        let snapshot = |package: &str| Snapshot {
            package: package.into(),
            revision: "1".repeat(40),
            scope: "t/upstream".into(),
        };
        let files: [(&str, &[u8]); 6] = [
            // Lake fetched only one artifact of the snapshot.
            ("artifacts/d3c53e49d9978999.o", b"upstream object"),
            (
                "outputs/mathlib/00000000000000e1.json",
                br#"{"service": "upstream", "data": "00000000000000f1.ltar"}"#,
            ),
            (
                "outputs/mathlib/00000000000000e2.json",
                br#"{"service": "upstream", "data": "d3c53e49d9978999.o"}"#,
            ),
            (
                "revisions/mathlib/1111111111111111111111111111111111111111.jsonl",
                b"\"2026-03-17\"\n[\"00000000000000e1\",\"00000000000000f1.ltar\"]\n[\"00000000000000e2\",\"d3c53e49d9978999.o\"]\n",
            ),
            // A snapshot one of whose mappings is not here is not a seed's.
            (
                "outputs/cslib/00000000000000e3.json",
                br#"{"service": "upstream", "data": "00000000000000f3.ltar"}"#,
            ),
            (
                "revisions/cslib/1111111111111111111111111111111111111111.jsonl",
                b"\"2026-03-17\"\n[\"00000000000000e3\",\"00000000000000f3.ltar\"]\n[\"00000000000000e4\",\"00000000000000f4.ltar\"]\n",
            ),
        ];
        for (name, bytes) in files {
            let path = cache.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        let (members, covered) = contents(
            &project,
            &receipt,
            vec![snapshot("mathlib"), snapshot("cslib")],
            &cache,
        )
        .unwrap();
        assert_eq!(covered, [snapshot("mathlib")]);
        let names = members.iter().map(|m| m.name()).collect::<BTreeSet<_>>();
        for name in [
            "outputs/mathlib/00000000000000e1.json",
            "outputs/mathlib/00000000000000e2.json",
            "artifacts/d3c53e49d9978999.o",
        ] {
            assert!(names.contains(name), "{name}");
        }
        assert!(!names.contains("artifacts/00000000000000f1.ltar"));
        let kv = MemoryKv::default().into_dyn();
        put(&*kv, &receipt.identity, REPOSITORY, &cache, 3, || {
            Ok((members, covered.clone()))
        })
        .unwrap();
        let remote = find(&*kv, SCOPE, REPOSITORY, Some(&commit(1)), &[commit(1)])
            .unwrap()
            .unwrap();
        assert_eq!(remote.upstream, BTreeSet::from([snapshot("mathlib")]));
        let host = tempfile::tempdir().unwrap();
        let seeded = remote
            .fetch(&*kv, SCOPE, REPOSITORY, host.path(), false)
            .unwrap()
            .install(host.path())
            .unwrap();
        assert_eq!(seeded["mathlib"].len(), 2);
        // The host keeps the snapshot's mapping list, so a seed it publishes
        // still holds the snapshot.
        let list = "revisions/mathlib/1111111111111111111111111111111111111111.jsonl";
        assert_eq!(
            fs::read(host.path().join(list)).unwrap(),
            fs::read(cache.join(list)).unwrap()
        );
        assert!(!host.path().join("revisions/cslib").exists());
        // Another commit's lists must not be installed even if the upstream
        // record still belongs to the manifest we read.
        let key = format!(
            "{}/revisions.json.zst",
            prefix(SCOPE, REPOSITORY, remote.slot).unwrap()
        );
        let other = compress_revisions(&cache, &commit(2), &covered).unwrap();
        kv.put(key.as_bytes(), other).unwrap();
        let fresh = tempfile::tempdir().unwrap();
        remote
            .fetch(&*kv, SCOPE, REPOSITORY, fresh.path(), false)
            .unwrap()
            .install(fresh.path())
            .unwrap();
        assert!(!fresh.path().join("revisions").exists());
        // A publish racing the reader leaves another commit's record.
        let key = format!(
            "{}/upstream.json",
            prefix(SCOPE, REPOSITORY, remote.slot).unwrap()
        );
        let record = Upstream {
            commit: commit(2),
            snapshots: vec![snapshot("mathlib")],
        };
        kv.put(key.as_bytes(), Bytes::from(encode(&record).unwrap()))
            .unwrap();
        let raced = find(&*kv, SCOPE, REPOSITORY, Some(&commit(1)), &[commit(1)])
            .unwrap()
            .unwrap();
        assert!(raced.upstream.is_empty());
    }

    fn publish_at(kv: &dyn Kv, n: u8) -> Value {
        let (dir, project, mut receipt) = publisher();
        receipt.identity.revision = commit(n);
        publish(&project, kv, &receipt, &dir.path().join("cache"), 6).unwrap()
    }

    #[test]
    fn an_existing_output_directory_is_never_replaced() {
        use std::os::unix::fs::MetadataExt;

        let host = tempfile::tempdir().unwrap();
        let outputs = host.path().join("outputs");
        fs::create_dir(&outputs).unwrap();
        let original = outputs.metadata().unwrap().ino();
        let input = "00000000000000aa";
        let name = format!("p/{input}.json");
        for (replace, bytes, installed) in [
            (false, "first", true),
            (false, "skip", false),
            (true, "last", true),
        ] {
            let stage = tempfile::tempdir_in(host.path()).unwrap();
            fs::create_dir(stage.path().join("p")).unwrap();
            fs::write(stage.path().join(&name), bytes).unwrap();
            let seeded = install_outputs(stage.path(), &outputs, replace).unwrap();
            assert_eq!(outputs.metadata().unwrap().ino(), original);
            if installed {
                assert_eq!(seeded["p"], BTreeSet::from([input.into()]));
                assert_eq!(fs::read(outputs.join(&name)).unwrap(), bytes.as_bytes());
            } else {
                assert!(seeded.is_empty());
                assert_eq!(fs::read(outputs.join(&name)).unwrap(), b"first");
            }
        }
    }

    #[test]
    fn new_packages_and_existing_directories_share_an_output_tree() {
        use std::os::unix::fs::MetadataExt;

        for replace in [false, true] {
            let host = tempfile::tempdir().unwrap();
            let outputs = host.path().join("outputs");
            let stage = host.path().join("stage");
            fs::create_dir_all(outputs.join("empty")).unwrap();
            fs::create_dir(outputs.join("local")).unwrap();
            let original = outputs.join("empty").metadata().unwrap().ino();
            let input = "00000000000000aa";
            let file = format!("{input}.json");
            fs::write(outputs.join("local").join(&file), b"local").unwrap();
            for package in ["empty", "local", "new"] {
                fs::create_dir_all(stage.join(package)).unwrap();
                fs::write(stage.join(package).join(&file), b"seed").unwrap();
            }
            // Check the package move itself where no-clobber renames work.
            let probe = host.path().join("probe");
            fs::create_dir(&probe).unwrap();
            let can_move = move_new_directory(&probe, &outputs.join("probe"));
            let new = stage.join("new").metadata().unwrap().ino();
            let seeded = install_outputs(&stage, &outputs, replace).unwrap();
            if can_move {
                assert_eq!(outputs.join("new").metadata().unwrap().ino(), new);
            }
            assert_eq!(outputs.join("empty").metadata().unwrap().ino(), original);
            for package in ["empty", "new"] {
                assert_eq!(seeded[package], BTreeSet::from([input.into()]));
                assert_eq!(
                    fs::read(outputs.join(package).join(&file)).unwrap(),
                    b"seed"
                );
            }
            let local = fs::read(outputs.join("local").join(&file)).unwrap();
            if replace {
                assert_eq!(local, b"seed");
                assert_eq!(seeded["local"], BTreeSet::from([input.into()]));
            } else {
                assert_eq!(local, b"local");
                assert!(!seeded.contains_key("local"));
            }
        }
    }

    #[test]
    fn invalid_staged_entries_prevent_tree_publication() {
        let host = tempfile::tempdir().unwrap();
        let outputs = host.path().join("outputs");
        let source = host.path().join("stage");
        let package = source.join("p");
        fs::create_dir_all(&package).unwrap();
        fs::write(package.join("00000000000000aa.json"), b"valid").unwrap();
        let bad = package.join("other.json");
        fs::write(&bad, b"invalid").unwrap();
        assert!(install_outputs(&source, &outputs, true).is_err());
        assert!(!outputs.exists());
        fs::remove_file(bad).unwrap();
        std::os::unix::fs::symlink("outside", package.join("00000000000000bb.json")).unwrap();
        assert!(install_outputs(&source, &outputs, false).is_err());
        assert!(!outputs.exists());
    }

    #[test]
    fn without_a_map_a_seed_only_fills_missing_outputs() {
        let kv = MemoryKv::default().into_dyn();
        publish_at(&*kv, 1);
        let host = tempfile::tempdir().unwrap();
        let remote = find(&*kv, SCOPE, REPOSITORY, None, &[commit(2)])
            .unwrap()
            .unwrap();
        let staged = remote
            .fetch(&*kv, SCOPE, REPOSITORY, host.path(), false)
            .unwrap();
        // A second package needs its own directory, even for the same input.
        let other = "outputs/q/00000000000000aa.json";
        fs::create_dir_all(staged.directory.path().join("outputs/q")).unwrap();
        fs::write(staged.directory.path().join(other), b"other").unwrap();
        // A local record appeared during the download. Do not replace it
        // or tell the map installer that the seed supplied this input.
        fs::create_dir_all(host.path().join("outputs/p")).unwrap();
        fs::write(host.path().join(OUTPUT), b"local").unwrap();
        let installed = staged.install(host.path()).unwrap();
        assert_eq!(fs::read(host.path().join(OUTPUT)).unwrap(), b"local");
        assert_eq!(fs::read(host.path().join(other)).unwrap(), b"other");
        assert_eq!(installed["q"], BTreeSet::from(["00000000000000aa".into()]));
        assert_eq!(installed["p"], BTreeSet::from(["00000000000000bb".into()]));
        assert!(
            host.path()
                .join("outputs/p/00000000000000bb.json")
                .is_file()
        );
    }

    #[test]
    fn a_seed_restores_unpacked_outputs_without_their_archives() {
        let kv = MemoryKv::default().into_dyn();
        assert_eq!(publish_at(&*kv, 1)["files"], 5);
        assert_eq!(publish_at(&*kv, 1)["skipped"], "already seeded");
        let host = tempfile::tempdir().unwrap();
        let seeded = fetch(
            &kv,
            SCOPE,
            REPOSITORY,
            &commit(1),
            &[commit(1)],
            host.path(),
        )
        .unwrap()
        .unwrap()
        .install(host.path())
        .unwrap();
        assert_eq!(
            seeded,
            Seeded::from([(
                "p".into(),
                BTreeSet::from(["00000000000000aa".into(), "00000000000000bb".into()])
            )])
        );
        let (publisher, ..) = publisher();
        for name in [
            "artifacts/1c5115b155354754.olean",
            "artifacts/a84401232eb136a6.ilean",
            "artifacts/e6f0e8e9581aa794.o",
        ] {
            assert_eq!(
                fs::read(host.path().join(name)).unwrap(),
                fs::read(publisher.path().join("cache").join(name)).unwrap(),
                "{name}"
            );
        }
        assert!(!host.path().join("artifacts/0000000000000003.ltar").exists());
        // Executables stay in the pool.
        assert!(!host.path().join("artifacts/0000000000000005").exists());
        assert!(!host.path().join("outputs/p/00000000000000cc.json").exists());
        let output: Value = json(&fs::read(host.path().join(OUTPUT)).unwrap()).unwrap();
        assert_eq!(
            output["data"],
            serde_json::json!({"o": ["1c5115b155354754.olean"], "i": "a84401232eb136a6.ilean"})
        );
    }

    #[test]
    fn a_seed_holds_the_files_of_an_output_that_is_only_an_archive() {
        let (dir, project, receipt) = publisher();
        let cache = dir.path().join("cache");
        // A module archive Lake packed, its files named by their bytes.
        let archive = "cd9cef913c0321f4.ltar";
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(archive),
            cache.join("artifacts").join(archive),
        )
        .unwrap();
        // As Lake leaves a module it restored from the pool's archive alone.
        fs::write(
            cache.join("outputs/p/00000000000000dd.json"),
            format!(r#"{{"service": "covalence", "data": "{archive}"}}"#),
        )
        .unwrap();
        let mapping = project.mapping("p");
        let mut rows = fs::read_to_string(&mapping).unwrap();
        rows.push_str(&format!("[\"00000000000000dd\",\"{archive}\"]\n"));
        fs::write(&mapping, rows).unwrap();
        let kv = MemoryKv::default().into_dyn();
        publish(&project, &*kv, &receipt, &cache, 6).unwrap();
        let host = tempfile::tempdir().unwrap();
        let seeded = fetch(
            &kv,
            SCOPE,
            REPOSITORY,
            &commit(1),
            &[commit(1)],
            host.path(),
        )
        .unwrap()
        .unwrap()
        .install(host.path())
        .unwrap();
        assert!(seeded["p"].contains("00000000000000dd"));
        let output: Value =
            json(&fs::read(host.path().join("outputs/p/00000000000000dd.json")).unwrap()).unwrap();
        assert!(
            output["data"]["c"]
                .as_str()
                .is_some_and(|c| c.ends_with(".c"))
        );
        for name in mapping::names(&output["data"]).unwrap() {
            assert!(
                host.path().join("artifacts").join(&name).is_file(),
                "{name}"
            );
        }
        assert!(!host.path().join("artifacts").join(archive).exists());
    }

    #[test]
    fn a_bad_member_after_a_buffer_boundary_rolls_back_only_new_artifacts() {
        let host = tempfile::tempdir().unwrap();
        let artifacts = host.path().join("artifacts");
        fs::create_dir(&artifacts).unwrap();
        let warm = artifacts.join("6de4304e616908fa.olean");
        fs::write(&warm, b"first").unwrap();

        // Inline bytes let us build a valid chunk with one misnamed member.
        let member = |name: &str, bytes: Vec<u8>| Member::Output {
            name: format!("artifacts/{name}").into_boxed_str(),
            data: bytes.into_boxed_slice(),
        };
        let members = [
            member("6de4304e616908fa.olean", b"first".to_vec()),
            member("1c5115b155354754.olean", vec![1; 300_000]),
            member("21c42906adea99f5.ir.sig", vec![]),
            member("a84401232eb136a6.ilean", b"wrong".to_vec()),
            // Leave more compressed data than the queue can hold. The
            // failed unpack must unblock the download before rollback.
            member(
                "8ffce7b4372bd7df.o",
                (0..200_000_u32).flat_map(u32::to_le_bytes).collect(),
            ),
        ];
        let (mut file, chunk) = write_chunk(members.iter(), host.path(), 1, None).unwrap();
        assert!(chunk.bytes > 3 * BLOCK_BYTES as u64);
        let kv = MemoryKv::default();
        kv.put_from(b"chunk", &mut file, chunk.bytes).unwrap();
        for tmpfs in [false, true] {
            let target = Destination {
                directory: host.path(),
                artifacts: &artifacts,
                tmpfs,
            };
            let error = fetch_chunk(&kv, "chunk", &chunk, target).unwrap_err();
            assert!(
                error.to_string().contains("a84401232eb136a6.ilean"),
                "{error}"
            );
            assert_eq!(fs::read(&warm).unwrap(), b"first");
            assert_eq!(fs::read_dir(&artifacts).unwrap().count(), 1);
        }
    }

    #[test]
    fn a_bad_count_takes_back_only_new_names_across_a_long_chunk() {
        let cache = tempfile::tempdir().unwrap();
        let artifacts = cache.path().join("artifacts");
        fs::create_dir(&artifacts).unwrap();
        let target = Destination {
            directory: cache.path(),
            artifacts: &artifacts,
            tmpfs: false,
        };
        let mut members = Vec::new();
        for i in 0..256_u32 {
            let bytes = i.to_le_bytes();
            let suffix = ["", ".o", ".olean.private"][i as usize % 3];
            let name = format!("{:016x}{suffix}", crate::lake_hash::of(&bytes));
            if i == 128 {
                fs::write(artifacts.join(&name), bytes).unwrap();
            }
            members.push(Member::Output {
                name: format!("artifacts/{name}").into_boxed_str(),
                data: Box::new(bytes),
            });
        }
        let (mut file, mut chunk) = write_chunk(members.iter(), cache.path(), 1, None).unwrap();
        let kv = MemoryKv::default();
        kv.put_from(b"chunk", &mut file, chunk.bytes).unwrap();
        chunk.files += 1;
        let error = fetch_chunk(&kv, "chunk", &chunk, target).unwrap_err();
        assert!(error.to_string().contains("wrong number of files"));
        assert_eq!(fs::read_dir(&artifacts).unwrap().count(), 1);
        assert_eq!(
            fs::read(cache.path().join(members[128].name())).unwrap(),
            128_u32.to_le_bytes()
        );
        chunk.files -= 1;
        assert_eq!(
            fetch_chunk(&kv, "chunk", &chunk, target).unwrap(),
            members.len()
        );
        assert_eq!(fs::read_dir(&artifacts).unwrap().count(), members.len());
    }

    #[test]
    fn a_truncated_frame_after_tar_padding_rolls_back_a_matching_chunk() {
        use sha2::Digest;

        let host = tempfile::tempdir().unwrap();
        let artifacts = host.path().join("artifacts");
        let target = Destination {
            directory: host.path(),
            artifacts: &artifacts,
            tmpfs: false,
        };
        let name = "6de4304e616908fa.olean";
        let member = Member::Output {
            name: format!("artifacts/{name}").into_boxed_str(),
            data: Box::new(*b"first"),
        };
        let (mut file, _) = write_chunk(std::iter::once(&member), host.path(), 1, None).unwrap();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        bytes.extend(zstd::encode_all(&[0; 512][..], 1).unwrap());
        let fetch = |mut data: &[u8]| {
            let kv = MemoryKv::default();
            let chunk = Chunk {
                bytes: data.len() as u64,
                sha256: data_encoding::HEXLOWER.encode(&sha2::Sha256::digest(data)),
                files: 1,
            };
            kv.put_from(b"chunk", &mut data, chunk.bytes).unwrap();
            fetch_chunk(&kv, "chunk", &chunk, target)
        };
        assert!(fetch(&bytes[..bytes.len() - 1]).is_err());
        assert_eq!(fs::read_dir(&artifacts).unwrap().count(), 0);
        assert_eq!(fetch(&bytes).unwrap(), 1);
        assert_eq!(fs::read(artifacts.join(name)).unwrap(), b"first");
    }

    #[test]
    fn large_bucket_chunks_share_the_cold_disk_limit_only_on_fresh_hosts() {
        let host = tempfile::tempdir().unwrap();
        let artifacts = host.path().join("artifacts");
        let disk = Destination {
            directory: host.path(),
            artifacts: &artifacts,
            tmpfs: false,
        };
        let mut chunks: Vec<_> = (0..CHUNKS)
            .map(|_| Chunk {
                sha256: "0".repeat(64),
                bytes: TWO_RANGES + 1,
                files: 1,
            })
            .collect();
        assert_eq!(unpack_width(&chunks, false, disk), COLD_DISK_STREAMS);
        fs::create_dir(&artifacts).unwrap();
        assert_eq!(unpack_width(&chunks, false, disk), COLD_DISK_STREAMS);
        let ram = Destination {
            tmpfs: true,
            ..disk
        };
        assert_eq!(unpack_width(&chunks, false, ram), storage::WORKERS);
        chunks[CHUNKS - 1].bytes = TWO_RANGES;
        assert_eq!(unpack_width(&chunks, false, disk), storage::WORKERS);
        assert_eq!(unpack_width(&chunks, true, disk), COLD_DISK_STREAMS);
        chunks[CHUNKS - 1].bytes += 1;
        fs::write(artifacts.join("existing"), b"warm").unwrap();
        assert_eq!(unpack_width(&chunks, false, disk), storage::WORKERS);
    }

    #[test]
    fn only_dense_single_range_bucket_chunks_use_four_writers_on_sparse_disk() {
        let host = tempfile::tempdir().unwrap();
        let artifacts = host.path().join("artifacts");
        let disk = Destination {
            directory: host.path(),
            artifacts: &artifacts,
            tmpfs: false,
        };
        let mut chunks: Vec<_> = (0..CHUNKS)
            .map(|_| Chunk {
                sha256: "0".repeat(64),
                bytes: ONE_RANGE,
                files: DENSE_CHUNK_FILES,
            })
            .collect();
        let ram = Destination {
            tmpfs: true,
            ..disk
        };
        assert_eq!(unpack_width(&chunks, false, disk), SMALL_FILE_STREAMS);
        assert_eq!(unpack_width(&chunks, true, disk), COLD_DISK_STREAMS);
        assert_eq!(unpack_width(&chunks, false, ram), storage::WORKERS);
        fs::create_dir(&artifacts).unwrap();
        chunks[0].bytes += 1;
        assert_eq!(unpack_width(&chunks, false, disk), storage::WORKERS);
        assert_eq!(unpack_width(&chunks, true, disk), COLD_DISK_STREAMS);
        chunks[0].bytes -= 1;
        chunks[0].files -= 1;
        assert_eq!(unpack_width(&chunks, false, disk), storage::WORKERS);
        chunks[0].files += 1;
        assert_eq!(unpack_width(&chunks, false, disk), SMALL_FILE_STREAMS);
        fs::write(artifacts.join("existing"), b"warm").unwrap();
        assert_eq!(unpack_width(&chunks, false, disk), SMALL_FILE_STREAMS);
        assert_eq!(unpack_width(&chunks, true, disk), storage::WORKERS);
        assert_eq!(unpack_width(&chunks, false, ram), storage::WORKERS);

        // Even a private leftover counts. Check the exact boundary with
        // one chunk rather than creating a full seed's worth of entries.
        for i in 1..DENSE_CHUNK_FILES / 4 - 1 {
            File::create(artifacts.join(i.to_string())).unwrap();
        }
        assert_eq!(unpack_width(&chunks[..1], false, disk), SMALL_FILE_STREAMS);
        File::create(artifacts.join(".covalence-leftover")).unwrap();
        assert_eq!(unpack_width(&chunks[..1], false, disk), storage::WORKERS);
        assert_eq!(unpack_width(&chunks, false, disk), SMALL_FILE_STREAMS);
        let bad = Destination {
            artifacts: &artifacts.join("existing"),
            ..disk
        };
        assert_eq!(unpack_width(&chunks, false, bad), storage::WORKERS);
    }

    #[test]
    fn a_bad_final_chunk_on_a_fresh_host_rolls_back_and_can_be_retried() {
        let kv = MemoryKv::default();
        let host = tempfile::tempdir().unwrap();
        let members = (0..CHUNKS)
            .map(|i| {
                let bytes = i.to_le_bytes();
                Member::Output {
                    name: format!("artifacts/{:016x}.o", crate::lake_hash::of(&bytes))
                        .into_boxed_str(),
                    data: Box::new(bytes),
                }
            })
            .collect();
        let identity = Identity {
            scope: SCOPE.into(),
            revision: commit(1),
        };
        put(&kv, &identity, REPOSITORY, host.path(), 1, || {
            Ok((members, vec![]))
        })
        .unwrap();
        let mut remote = find(&kv, SCOPE, REPOSITORY, Some(&commit(1)), &[])
            .unwrap()
            .unwrap();
        let artifacts = host.path().join("artifacts");
        fs::create_dir(&artifacts).unwrap();
        // Large advertised sizes may change the schedule, but each actual
        // download still has to match. No failed chunk may leave its file.
        for chunk in &mut remote.manifest.chunks {
            chunk.bytes += TWO_RANGES;
        }
        assert!(
            remote
                .fetch(&kv, SCOPE, REPOSITORY, host.path(), false)
                .is_err()
        );
        assert_eq!(fs::read_dir(&artifacts).unwrap().count(), 0);
        for chunk in &mut remote.manifest.chunks {
            chunk.bytes -= TWO_RANGES;
        }

        // Counts that select the small-file schedule still have to match
        // the number of members unpacked, even with a valid digest.
        for chunk in &mut remote.manifest.chunks {
            chunk.files += DENSE_CHUNK_FILES;
        }
        let Err(error) = remote.fetch(&kv, SCOPE, REPOSITORY, host.path(), false) else {
            panic!("accepted inflated file counts");
        };
        assert!(error.to_string().contains("wrong number of files"));
        assert_eq!(fs::read_dir(&artifacts).unwrap().count(), 0);
        // Retry with one complete artifact left by an earlier restore.
        // The count check still applies, and rollback must leave it alone.
        let bytes = 0_usize.to_le_bytes();
        let warm = artifacts.join(format!("{:016x}.o", crate::lake_hash::of(&bytes)));
        fs::write(&warm, bytes).unwrap();
        let Err(error) = remote.fetch(&kv, SCOPE, REPOSITORY, host.path(), false) else {
            panic!("accepted inflated file counts on retry");
        };
        assert!(error.to_string().contains("wrong number of files"));
        assert_eq!(fs::read_dir(&artifacts).unwrap().count(), 1);
        assert_eq!(fs::read(&warm).unwrap(), bytes);
        fs::remove_file(warm).unwrap();
        for chunk in &mut remote.manifest.chunks {
            chunk.files -= DENSE_CHUNK_FILES;
        }

        let last = remote.manifest.chunks.last_mut().unwrap();
        let digest = std::mem::replace(&mut last.sha256, "0".repeat(64));
        let Err(error) = remote.fetch(&kv, SCOPE, REPOSITORY, host.path(), true) else {
            panic!("accepted a corrupt final chunk");
        };
        assert!(
            error
                .to_string()
                .contains("seed chunk failed its hash check")
        );
        assert_eq!(fs::read_dir(&artifacts).unwrap().count(), CHUNKS - 1);
        remote.manifest.chunks.last_mut().unwrap().sha256 = digest;
        remote
            .fetch(&kv, SCOPE, REPOSITORY, host.path(), true)
            .unwrap()
            .install(host.path())
            .unwrap();
        for i in 0..CHUNKS {
            let bytes = i.to_le_bytes();
            let name = format!("{:016x}.o", crate::lake_hash::of(&bytes));
            assert_eq!(fs::read(artifacts.join(name)).unwrap(), bytes);
        }
    }

    #[test]
    fn either_seed_slot_skips_planning_but_a_miss_still_checks_local_outputs() {
        let kv = MemoryKv::default();
        publish_at(&kv, 1);
        publish_at(&kv, 2);
        let (dir, project, mut receipt) = publisher();
        let cache = dir.path().join("cache");
        fs::write(cache.join(OUTPUT), b"not JSON").unwrap();
        for n in [1, 2] {
            receipt.identity.revision = commit(n);
            let report = publish(&project, &kv, &receipt, &cache, 6).unwrap();
            assert_eq!(report, serde_json::json!({"skipped": "already seeded"}));
        }
        receipt.identity.revision = commit(3);
        assert!(publish(&project, &kv, &receipt, &cache, 6).is_err());
        let slots = manifests(&kv, SCOPE, REPOSITORY).unwrap();
        let commits: Vec<_> = slots.into_iter().map(|(_, m)| m.unwrap().commit).collect();
        assert_eq!(commits, [commit(1), commit(2)]);
    }

    #[test]
    fn a_hit_does_not_hide_a_broken_second_manifest() {
        let kv = MemoryKv::default();
        publish_at(&kv, 1);
        let key = format!("{}/manifest.json", prefix(SCOPE, REPOSITORY, "b").unwrap());
        kv.put(key.as_bytes(), Bytes::from_static(b"not JSON"))
            .unwrap();
        let (dir, project, receipt) = publisher();
        assert!(publish(&project, &kv, &receipt, &dir.path().join("cache"), 6).is_err());
    }

    #[test]
    fn publishes_rotate_two_slots_and_a_torn_chunk_fails() {
        let kv = MemoryKv::default().into_dyn();
        for n in 1..=3 {
            publish_at(&*kv, n);
        }
        let kept = manifests(&*kv, SCOPE, REPOSITORY)
            .unwrap()
            .into_iter()
            .map(|(_, manifest)| manifest.unwrap().commit)
            .collect::<BTreeSet<_>>();
        assert_eq!(kept, BTreeSet::from([commit(2), commit(3)]));
        let host = tempfile::tempdir().unwrap();
        // A chunk overwritten under a reader no longer matches its manifest.
        let (slot, _) = manifests(&*kv, SCOPE, REPOSITORY)
            .unwrap()
            .into_iter()
            .find(|(_, m)| m.as_ref().unwrap().commit == commit(3))
            .unwrap();
        let prefix = prefix(SCOPE, REPOSITORY, slot).unwrap();
        let other = kv
            .get(format!("{prefix}/1.tar.zst").as_bytes())
            .unwrap()
            .unwrap();
        kv.put(format!("{prefix}/0.tar.zst").as_bytes(), other)
            .unwrap();
        assert!(
            fetch(
                &kv,
                SCOPE,
                REPOSITORY,
                &commit(3),
                &[commit(3)],
                host.path()
            )
            .is_err()
        );
    }

    #[test]
    fn a_restore_takes_the_nearest_seed_in_its_history_else_the_newest() {
        let slots = |seeds: &[(u8, u64)]| {
            seeds
                .iter()
                .zip(SLOTS)
                .map(|((n, published), slot)| {
                    let manifest = Manifest {
                        commit: commit(*n),
                        published: *published,
                        chunks: Vec::new(),
                    };
                    (slot, Some(manifest))
                })
                .collect::<Vec<_>>()
        };
        let chosen = |seeds: &[(u8, u64)], commits: &[u8]| {
            let commits = commits.iter().map(|n| commit(*n)).collect::<Vec<_>>();
            choose(slots(seeds), &commits).map(|(_, manifest)| manifest.commit)
        };
        let seeds = [(3, 30), (5, 50)];
        // Its own seed, else the nearest seeded ancestor, though older.
        assert_eq!(chosen(&seeds, &[5, 4, 3]), Some(commit(5)));
        assert_eq!(chosen(&seeds, &[4, 3]), Some(commit(3)));
        assert_eq!(chosen(&seeds, &[6, 5, 3]), Some(commit(5)));
        // No seeded ancestor: the newest seed, of a later commit.
        assert_eq!(chosen(&seeds, &[2, 1]), Some(commit(5)));
        assert_eq!(chosen(&[(5, 50), (3, 30)], &[2, 1]), Some(commit(5)));
        assert_eq!(chosen(&[], &[2, 1]), None);

        let kv = MemoryKv::default().into_dyn();
        let host = tempfile::tempdir().unwrap();
        assert!(
            fetch(
                &kv,
                SCOPE,
                REPOSITORY,
                &commit(2),
                &[commit(2)],
                host.path()
            )
            .unwrap()
            .is_none()
        );
        publish_at(&*kv, 3);
        let seeded = fetch(
            &kv,
            SCOPE,
            REPOSITORY,
            &commit(2),
            &[commit(2)],
            host.path(),
        )
        .unwrap()
        .unwrap()
        .install(host.path())
        .unwrap();
        assert_eq!(seeded["p"].len(), 2);
    }

    #[test]
    fn artifacts_appear_whole_once_and_read_only() {
        for tmpfs in [false, true] {
            let cache = tempfile::tempdir().unwrap();
            let artifacts = cache.path().join("artifacts");
            fs::create_dir(&artifacts).unwrap();
            let folder = Folder::open(&artifacts).unwrap();
            let mut buffer = tmpfs.then(Vec::new);
            let mut write = |name: &str, mut bytes: &[u8]| {
                let len = bytes.len() as u64;
                add(&folder, name, &mut bytes, len, buffer.as_mut())
            };
            let name = "6de4304e616908fa.olean";
            assert!(write(name, b"first").unwrap());
            // A folder that holds a name keeps its bytes.
            assert!(!write(name, b"second").unwrap());
            let path = artifacts.join(name);
            assert_eq!(fs::read(&path).unwrap(), b"first");
            assert!(fs::metadata(&path).unwrap().permissions().readonly());
            assert_eq!(fs::read_dir(&artifacts).unwrap().count(), 1);
            // Bytes another name's are never named this one.
            let error = write("1c5115b155354754.olean", b"first").unwrap_err();
            assert!(error.to_string().contains("holds other bytes"), "{error}");
            assert_eq!(fs::read_dir(&artifacts).unwrap().count(), 1);
        }
    }

    #[test]
    fn tmpfs_blocks_check_the_tail_and_reuse_only_the_scratch_space() {
        let cache = tempfile::tempdir().unwrap();
        let folder = Folder::open(cache.path()).unwrap();
        let mut buffer = Vec::new();
        let empty = "21c42906adea99f5.olean";
        assert!(add(&folder, empty, &mut &b"x"[..], 0, Some(&mut buffer)).is_err());
        assert!(!cache.path().join(empty).exists());
        let bytes: Vec<_> = (0..WRITE_BLOCK * 2 + 13).map(|n| (n % 251) as u8).collect();
        let name = format!("{:016x}.olean", crate::lake_hash::of(&bytes));
        let len = bytes.len() as u64;
        let path = cache.path().join(&name);
        let mut corrupt = bytes.clone();
        corrupt[2 * WRITE_BLOCK] ^= 1;
        for (mut input, size) in [
            (&bytes[..bytes.len() - 1], len),
            (&bytes[..], len - 1),
            (&corrupt[..], len),
        ] {
            assert!(add(&folder, &name, &mut input, size, Some(&mut buffer)).is_err());
            assert!(!path.exists());
        }
        for data in [bytes.as_slice(), &bytes[..WRITE_BLOCK], b"short", b""] {
            let name = format!("{:016x}.olean", crate::lake_hash::of(data));
            let mut input = data;
            assert!(
                add(
                    &folder,
                    &name,
                    &mut input,
                    data.len() as u64,
                    Some(&mut buffer)
                )
                .unwrap()
            );
            assert_eq!(fs::read(cache.path().join(name)).unwrap(), data);
        }
    }

    #[test]
    fn tmpfs_blocks_report_a_write_error_in_the_last_partial_block() {
        let mut block = [0; 4];
        let mut output = [0; 5];
        let error = copy_blocks(&mut &b"abcdef"[..], &mut &mut output[..], &mut block).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WriteZero);
        assert_eq!(&output, b"abcde");
    }

    #[test]
    fn members_are_flat_artifacts_and_package_outputs() {
        assert!(member("artifacts/0123456789abcdef.olean.private"));
        assert!(member("outputs/riscv-zkvm/0123456789abcdef.json"));
        for path in [
            "artifacts/../x",
            "artifacts/0123456789abcdef/x",
            "outputs/../0123456789abcdef.json",
            "outputs/a/0123456789abcdef.txt",
            "outputs/a/0123456789abcdef.json/extra",
            "outputs/a/0123456789abcdef.json/",
            "artifacts/0123456789abcdef.ir/",
            "covalence/nodes.db",
            "/etc/passwd",
        ] {
            assert!(!member(path), "{path}");
        }
    }
}
