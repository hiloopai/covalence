//! One immutable batch of by-input outputs. The workspace pointer is a hint,
//! never evidence that a revision built successfully.

mod flat;
mod packs;
mod stream;

use std::{
    borrow::Borrow,
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    io::{self, BufWriter, Read, Write},
    ops::Range,
    path::Path,
    sync::Arc,
};

use covalence_cas_kv::{Compression, KvCas};
use covalence_cas_trait::Cas;
use covalence_kv_trait::Kv;
use covalence_lib_cid::{Blake3, Format, Sha256};
use covalence_lib_serde::{Deserialize, Serialize};
use tempfile::{SpooledData, spooled_tempfile};

use flat::{FlatMap, Record};

use crate::{
    blobs, demand,
    error::{Error, IoResult, Result, invalid},
    lake_hash, mapping, modules, outputs,
    outputs::prefetch,
    pool,
    project::{Package, Project},
    storage,
};

// Larger roots spill to a private temporary file. The row reader uses a
// small root directly as its window. Neither path parses a byte until
// read_block has checked the entire block against the BLAKE3 address.
const MEMORY_ROOT: usize = 8 * 1024 * 1024;

const VERSION: &str = "cov-lake/build-snapshot/v1";

// Spend more CPU once on the root and packs read by many cold clients.
// The level is a writer choice, not part of either key or the v1 format.
const ZSTD_LEVEL: i32 = 6;

// Writers move the measured strings into the table. The reference decoder
// borrows both strings per artifact: canonical names and CIDs need no escapes.
#[derive(Deserialize, Serialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
struct BuildSnapshot<'a, S: Ord = String> {
    format: String,
    scope: String,
    workspace: String,
    #[serde(borrow)]
    packages: BTreeMap<String, PackageOutputs<'a>>,
    artifacts: FlatMap<S, Artifact<S>>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
struct PackageOutputs<'a> {
    index: modules::Index,
    #[serde(borrow)]
    records: BTreeMap<String, Record<'a>>,
}

#[derive(PartialEq, Eq, Deserialize, Serialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
struct Artifact<S = String> {
    cid: S,
    bytes: u64,
}

impl<S: Borrow<str>> Artifact<S> {
    fn id(&self) -> Result<Sha256> {
        self.cid
            .borrow()
            .parse()
            .map_err(|_| invalid("invalid snapshot artifact CID"))
    }
}

#[derive(Serialize)]
#[serde(
    crate = "covalence_lib_serde::serde",
    tag = "status",
    rename_all = "snake_case"
)]
pub(crate) enum Report {
    Skipped,
    Published {
        root: String,
        records: usize,
        artifacts: usize,
    },
    Restored {
        root: String,
        installed: usize,
        downloaded: usize,
    },
    Miss,
    Fallback,
}

fn pointer(scope: &str, workspace: &str) -> Result<String> {
    mapping::segment_path(scope)?;
    mapping::segment_path(workspace)?;
    Ok(format!("lake/{scope}/snapshots/{workspace}/latest"))
}

fn store_error(source: covalence_kv_trait::Error) -> Error {
    Error::Store {
        operation: "access build snapshot pointer".into(),
        source,
    }
}

fn cas_error(source: covalence_cas_trait::Error) -> Error {
    Error::Cas {
        operation: "access build snapshot".into(),
        source,
    }
}

// Compare the serializer's output directly with the verified CAS bytes. A
// mismatch or bytes left at the end reject the root, just like Vec equality.
struct MatchBytes<'a>(&'a [u8]);

impl io::Write for MatchBytes<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .strip_prefix(bytes)
            .ok_or(io::ErrorKind::InvalidData)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Whether the complete JSON encoding equals `bytes`, without another buffer.
pub(crate) fn matches_encoding(bytes: &[u8], value: &impl Serialize) -> bool {
    let mut canonical = MatchBytes(bytes);
    serde_json::to_writer(&mut canonical, value).is_ok() && canonical.0.is_empty()
}

fn check_encoding(bytes: &[u8], value: &impl Serialize) -> Result<()> {
    if !matches_encoding(bytes, value) {
        return Err(invalid("noncanonical build snapshot"));
    }
    Ok(())
}

impl<S: Borrow<str> + Ord> BuildSnapshot<'_, S> {
    // The artifact table is shared. Every name must be accounted for in
    // both directions, before any record or artifact can reach the cache.
    fn validate(&self, scope: &str, workspace: &str) -> Result<()> {
        if self.format != VERSION || self.scope != scope || self.workspace != workspace {
            return Err(invalid("incompatible build snapshot"));
        }
        // Remove first references in constant expected time. Only repeated
        // names need a binary search to distinguish them from missing ones.
        let mut unused = self
            .artifacts
            .entries()
            .iter()
            .map(|(k, _)| k.borrow())
            .collect::<HashSet<&str>>();
        let mismatch = || invalid("snapshot artifacts disagree with records");
        for (package, outputs) in &self.packages {
            mapping::segment_path(package)?;
            if package.contains('/')
                || outputs.records.is_empty()
                || outputs
                    .index
                    .modules
                    .values()
                    .any(|input| !outputs.records.contains_key(input))
            {
                return Err(invalid("invalid snapshot package or module index"));
            }
            for (input, record) in &outputs.records {
                if !mapping::hex(input, 16) || !record.local() {
                    return Err(invalid("invalid snapshot input or service"));
                }
                for name in record.names()? {
                    let name = name.as_ref();
                    if !unused.remove(name) && self.artifacts.get(name).is_none() {
                        return Err(mismatch());
                    }
                }
            }
        }
        if self.packages.is_empty() || !unused.is_empty() {
            return Err(mismatch());
        }
        for (name, artifact) in self.artifacts.entries() {
            // Only unpacked outputs. The legacy path checks archive bindings.
            if name.borrow().ends_with(".ltar") {
                return Err(invalid("unexpected archive in snapshot"));
            }
            artifact.id()?;
        }
        Ok(())
    }
}

impl BuildSnapshot<'_> {
    // Buffer the many short writes from the canonical JSON serializer, both
    // when measuring the root and when feeding it to the store.
    fn write_root(&self, writer: impl Write) -> Result<()> {
        let mut writer = BufWriter::with_capacity(64 * 1024, writer);
        serde_json::to_writer(&mut writer, self).map_err(|source| Error::Json {
            operation: "encode build snapshot".into(),
            source,
        })?;
        writer.flush().operation("flush build snapshot")
    }

    // Serialize again only on a miss. The pipe bounds outstanding JSON;
    // KvCas checks the length, EOF and digest before the conditional write.
    fn upload(&self, cas: &KvCas, root: &Blake3, len: u64) -> Result<()> {
        std::thread::scope(|scope| {
            let (mut reader, writer) = io::pipe().operation("open build snapshot pipe")?;
            let encoding = std::thread::Builder::new()
                .spawn_scoped(scope, move || self.write_root(writer))
                .operation("start build snapshot encoder")?;
            let stored = cas.put_stream(root, &mut reader, len).map_err(cas_error);
            // Release a blocked writer even if the store stopped reading.
            drop(reader);
            let encoded = encoding.join().map_err(|_| Error::Worker)?;
            stored.and(encoded)
        })
    }

    fn publish(&self, kv: &Arc<dyn Kv>, artifacts: &Path) -> Result<Report> {
        self.validate(&self.scope, &self.workspace)?;
        // Even an existing v1 root can gain packs without moving the hint.
        if let Err(error) = packs::publish(self, kv.as_ref(), artifacts) {
            eprintln!("Lake cache: incomplete snapshot packs: {error}");
        }
        let key = pointer(&self.scope, &self.workspace)?;
        // A matching hint and block need just the address. Do not retain
        // a second copy of every record and diagnostic to compute it.
        let mut hash = blake3::Hasher::new();
        self.write_root(&mut hash)?;
        let root = Blake3::new(Format::BLAKE3, hash.finalize().as_bytes()).map_err(|source| {
            Error::Cid {
                operation: "address build snapshot".into(),
                source,
            }
        })?;
        let cas =
            pool::store(kv.clone(), &self.scope)?.with_compression(Compression::zstd(ZSTD_LEVEL));
        // An identical retry needs no writes. Concurrent publishers can
        // replace the hint but cannot mix two snapshots or change a root.
        if kv.get(key.as_bytes()).map_err(store_error)?.as_deref()
            != Some(root.to_string().as_bytes())
            || !cas.has(&root.into()).map_err(cas_error)?
        {
            self.upload(&cas, &root, hash.count())?;
            kv.put(key.as_bytes(), root.to_string().into())
                .map_err(store_error)?;
        }
        Ok(Report::Published {
            root: root.to_string(),
            records: self.packages.values().map(|p| p.records.len()).sum(),
            artifacts: self.artifacts.entries().len(),
        })
    }
}

fn fetch(kv: &Arc<dyn Kv>, scope: &str, workspace: &str) -> Result<Option<(Blake3, SpooledData)>> {
    let key = pointer(scope, workspace)?;
    let Some(bytes) = kv.get(key.as_bytes()).map_err(store_error)? else {
        return Ok(None);
    };
    let root: Blake3 = str::from_utf8(&bytes)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| invalid("invalid build snapshot pointer"))?;
    let cas = pool::store(kv.clone(), scope)?;
    let mut bytes = spooled_tempfile(MEMORY_ROOT);
    Ok(cas
        .read_block(&root, &mut bytes)
        .map_err(cas_error)?
        .map(|_| (root, bytes.into_inner())))
}

// Keep the independent whole-document decoder as a test oracle.
#[cfg(test)]
impl<'a> BuildSnapshot<'a, &'a str> {
    fn decode(bytes: &'a [u8], scope: &str, workspace: &str) -> Result<Self> {
        let snapshot: Self = serde_json::from_slice(bytes).map_err(|source| Error::Json {
            operation: "read build snapshot".into(),
            source,
        })?;
        check_encoding(bytes, &snapshot)?;
        snapshot.validate(scope, workspace)?;
        Ok(snapshot)
    }
}

/// Seal the measured entries from this `put` into one immutable object.
pub(crate) fn publish(
    project: &Project,
    kv: &Arc<dyn Kv>,
    scope: &str,
    entries: Vec<outputs::Resolved>,
) -> Result<Report> {
    if entries.is_empty() {
        return Ok(Report::Skipped);
    }
    let mut packages = BTreeMap::<String, PackageOutputs>::new();
    let mut artifacts = Vec::new();
    for outputs::Resolved {
        package,
        input,
        record,
        artifacts: measured,
    } in entries
    {
        packages
            .entry(package)
            .or_default()
            .records
            .insert(input, Record::from_output(record)?);
        for (name, cid, bytes) in measured {
            artifacts.push((name, Artifact { cid, bytes }));
        }
    }
    let mut snapshot = BuildSnapshot {
        format: VERSION.into(),
        scope: scope.into(),
        workspace: project.namespace(),
        packages,
        artifacts: artifact_table(artifacts)?,
    };
    for package in project.packages()? {
        if let Some(batch) = snapshot.packages.get_mut(&package.name) {
            let build = project.root.join(&package.dir).join(".lake/build");
            batch.index =
                modules::Index::traced(&build, |input| batch.records.contains_key(input))?;
        }
    }
    snapshot.publish(kv, &project.cache_dir()?.join("artifacts"))
}

// The v1 order determines pack boundaries and keys. Collapse only exact
// duplicates; repeated names with different lengths or CIDs must fail.
fn artifact_table(mut items: Vec<(String, Artifact)>) -> Result<FlatMap<String, Artifact>> {
    items.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    items.dedup();
    if items.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err(invalid("one Lake name has conflicting snapshot artifacts"));
    }
    Ok(FlatMap(items.into_boxed_slice()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Placement {
    Downloaded,
    Local,
    Missing,
}

// Indexed by the validated artifact table, not by the order of references.
// A retained pack may include rows no outstanding record needs. Never
// promote those rows on the strength of a listing or a successful decode.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Hint {
    Unused,
    Missing,
    Present,
}

fn row<S: Borrow<str>>(entries: &[(S, Artifact<S>)], name: &str) -> Option<usize> {
    entries
        .binary_search_by_key(&name, |(key, _)| key.borrow())
        .ok()
}

// Bound the directory scan by the number of requested files. Fall back to
// individual probes on an incomplete scan. Only materialize verifies hits.
fn probe_files<S: Borrow<str>>(dir: &Path, entries: &[(S, Artifact<S>)], hints: &mut [Hint]) {
    let needed = hints.iter().filter(|&&h| h == Hint::Missing).count();
    if needed >= 512
        && let Ok(mut listing) = fs::read_dir(dir)
    {
        for _ in 0..=needed {
            let Some(entry) = listing.next() else { return };
            let Ok(entry) = entry else { break };
            if let Some(name) = entry.file_name().to_str()
                && let Some(i) = row(entries, name)
                && hints[i] == Hint::Missing
            {
                hints[i] = Hint::Present;
            }
        }
    }
    for ((name, _), hint) in entries.iter().zip(hints) {
        if *hint == Hint::Missing && dir.join(name.borrow()).exists() {
            *hint = Hint::Present;
        }
    }
}

// After pack placement, most remaining downloads can be files too large
// to pack. Each can hold a 2 MiB range alongside a live decoder. Budget
// 96 MiB of in-flight ranges for those batches, keeping the wider fanout
// for small GETs and local checks. The listing only affects scheduling.
const LARGE_READERS: usize = 48;

fn bucket_readers<S>(pending: &[usize], entries: &[(S, Artifact<S>)], hints: &[Hint]) -> usize {
    if pending.len() <= LARGE_READERS {
        return prefetch::WORKERS;
    }
    let large = pending
        .iter()
        .filter(|&&i| hints[i] == Hint::Missing && !packs::Size::eligible(entries[i].1.bytes))
        .count();
    if large > pending.len() / 2 {
        LARGE_READERS
    } else {
        prefetch::WORKERS
    }
}

/// Install a file only after both its CID and its Lake name check out.
/// A concurrent writer wins; check its bytes just like a local hit.
fn materialize<S: Borrow<str>>(
    staging: &outputs::Staging,
    dir: &Path,
    name: &str,
    artifact: &Artifact<S>,
) -> Result<Placement> {
    let path = dir.join(name);
    let cid = artifact.id()?;
    let mut file = fs::File::open(&path);
    if matches!(&file, Err(e) if e.kind() == io::ErrorKind::NotFound) {
        let Some(staged) = staging.stage_snapshot(name, &cid, artifact.bytes)? else {
            return Ok(Placement::Missing);
        };
        if staged
            .as_file()
            .metadata()
            .operation("stat snapshot artifact")?
            .len()
            != artifact.bytes
        {
            return Err(invalid("wrong-length snapshot artifact"));
        }
        match staged.persist_noclobber(&path) {
            Ok(_) => return Ok(Placement::Downloaded),
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
                file = fs::File::open(&path)
            }
            Err(e) => return Err(e.error).operation("place snapshot artifact"),
        }
    }
    let file = file.map_err(|source| Error::Io {
        operation: format!("open {}", path.display()),
        source,
    })?;
    // The snapshot already supplies the length needed to start the Lake
    // hash. Count the bytes read instead of asking the filesystem again.
    // Read one extra byte so a matching prefix can never pass as a hit.
    let mut hashing = blobs::Hashing::new(io::sink());
    let hash = lake_hash::hash_file(
        file.take(artifact.bytes.saturating_add(1)),
        artifact.bytes,
        &mut hashing,
    )
    .operation("hash Lake artifact")?;
    let (_, digest, len) = hashing.finish();
    if len != artifact.bytes {
        return Err(invalid(format!(
            "cannot verify Lake hash for {name}: expected {} bytes, stopped after {len}",
            artifact.bytes
        )));
    }
    lake_hash::expect(name, hash)?;
    if &digest != cid.digest() {
        return Err(invalid("local artifact does not match snapshot"));
    }
    Ok(Placement::Local)
}

// Bound both the scratch space and the work outstanding on a failed check.
const HIT_BATCH: usize = 4096;
const MIN_PARALLEL_HITS: usize = 512;

fn check_hits(
    hits: &[usize],
    placements: &mut [Placement],
    check: impl Fn(usize) -> Result<Placement> + Sync,
) -> Result<()> {
    if hits.len() < MIN_PARALLEL_HITS {
        for &i in hits {
            placements[i] = check(i)?;
        }
        return Ok(());
    }
    // Keep each scan contiguous. Return each run's result in input order
    // so multiple corrupt hits still report the first failure by name.
    const READERS: usize = 4;
    let runs = hits
        .chunks(hits.len().div_ceil(READERS))
        .collect::<Vec<_>>();
    let checked = storage::parallel_with(READERS, &runs, |_, run| {
        Ok(run.iter().copied().map(&check).collect::<Result<Vec<_>>>())
    })?;
    for (rows, results) in runs.into_iter().zip(checked) {
        for (&i, placement) in rows.iter().zip(results?) {
            placements[i] = placement;
        }
    }
    Ok(())
}

type Closure = BTreeMap<String, BTreeSet<String>>;

// Keep all selected input keys in wire order for the install lock. None denotes a
// confirmed output hit, which needs no record body or artifact bindings.
type Batch = Vec<(stream::Input, Option<stream::Span>)>;

// One index per reference stays live across all transfers. Size it for the
// projected artifact table, not the (potentially much larger) reference count.
// Keep offsets into this list full width even when the indices are small.
enum FileRows {
    Small(Vec<u16>),
    Medium(Vec<u32>),
    Large(Vec<usize>),
}

impl FileRows {
    fn new(entries: usize) -> Self {
        let last = entries.saturating_sub(1);
        if u16::try_from(last).is_ok() {
            Self::Small(Vec::new())
        } else if u32::try_from(last).is_ok() {
            Self::Medium(Vec::new())
        } else {
            Self::Large(Vec::new())
        }
    }

    fn push(&mut self, row: usize) {
        match self {
            Self::Small(v) => v.push(u16::try_from(row).expect("row in small table")),
            Self::Medium(v) => v.push(u32::try_from(row).expect("row in medium table")),
            Self::Large(v) => v.push(row),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Small(v) => v.len(),
            Self::Medium(v) => v.len(),
            Self::Large(v) => v.len(),
        }
    }

    // An expired artifact is a miss for its records alone.
    fn local(&self, range: Range<usize>, placements: &[Placement]) -> Option<usize> {
        let count = |n, i: usize| match placements[i] {
            Placement::Missing => None,
            Placement::Local => Some(n + 1),
            Placement::Downloaded => Some(n),
        };
        match self {
            Self::Small(v) => v[range].iter().map(|&i| usize::from(i)).try_fold(0, count),
            Self::Medium(v) => v[range].iter().map(|&i| i as usize).try_fold(0, count),
            Self::Large(v) => v[range].iter().copied().try_fold(0, count),
        }
    }
}

// A validated projection is not a publishable BuildSnapshot. Never form
// packs across gaps left by discarded rows of the original artifact table.
struct Selection<S> {
    scope: String,
    records: BTreeMap<String, Batch>,
    artifacts: FlatMap<S, Artifact<S>>,
    pack_ranges: Vec<Range<usize>>,
}

impl<S: Borrow<str> + Serialize + Sync> Selection<S> {
    // One host can start many checkouts of the same snapshot together.
    // Stripe by root and selected inputs so unrelated work can progress,
    // without leaving an inode for every root or target combination. A
    // collision only delays a scan: the files never carry cache state.
    fn install_lock(&self, cache: &Path, root: &Blake3) -> Result<fs::File> {
        use std::hash::{DefaultHasher, Hash, Hasher};

        let mut hash = DefaultHasher::new();
        root.digest().hash(&mut hash);
        for (package, records) in &self.records {
            package.hash(&mut hash);
            for (input, _) in records {
                input.as_str().hash(&mut hash);
            }
        }
        let folder = cache.join("covalence/locks");
        fs::create_dir_all(&folder).operation("create snapshot lock folder")?;
        let file = fs::File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(folder.join(format!("snapshot-{:02x}.lock", hash.finish() as u8)))
            .operation("open snapshot install lock")?;
        // Followers resume together. Even a failed or incomplete install
        // must not turn N retries into N sequential remote timeouts.
        match file.try_lock() {
            Ok(()) => (),
            Err(fs::TryLockError::WouldBlock) => {
                file.lock_shared().operation("wait for snapshot install")?;
            }
            Err(fs::TryLockError::Error(error)) => {
                return Err(error).operation("lock snapshot install");
            }
        }
        Ok(file)
    }

    fn install(
        &self,
        window: &mut stream::Window,
        root: &Blake3,
        project: &Project,
        packages: &[Package],
        kv: &Arc<dyn Kv>,
        cache: &Path,
    ) -> Result<(usize, usize)> {
        let mut batches = Vec::new();
        let entries = self.artifacts.entries();
        let mut hints = vec![Hint::Unused; entries.len()];
        let mut files = FileRows::new(entries.len());
        let mut lock = None;
        for package in packages {
            let Some(batch) = self.records.get(&package.name).filter(|r| !r.is_empty()) else {
                continue;
            };
            let dir = cache.join("outputs").join(&package.name);
            fs::create_dir_all(&dir).operation("create snapshot outputs directory")?;
            if dir.canonicalize().operation("locate snapshot outputs")? != dir {
                return Err(invalid("unsafe snapshot outputs directory"));
            }
            // Keep one checked directory per package, not a full destination
            // path per missing output. Reuse the probe path for placement.
            let mut records = Vec::new();
            let mut path = dir;
            for entry @ (input, record) in batch {
                let Some(record) = record else { continue };
                input.push_json(&mut path);
                let mut hit = path.exists();
                // Do not delay a fully warm checkout. On the first miss,
                // wait before planning any transfers, then check again. A
                // previous installer may have exited at any point. Keep
                // verifying every remaining file and using atomic creates.
                if !hit && lock.is_none() {
                    lock = Some(self.install_lock(cache, root)?);
                    hit = path.exists();
                }
                if !hit {
                    // Resolve each reference once. Shared files keep one job
                    // and placement but still count for every installed record.
                    for name in flat::encoded_names(window.bytes(*record)?)? {
                        let i = row(entries, &name)
                            .ok_or_else(|| invalid("unknown snapshot artifact"))?;
                        hints[i] = Hint::Missing;
                        files.push(i);
                    }
                    // Borrow the pair as a unit and keep only the end offset.
                    records.push((entry, files.len()));
                }
                path.pop();
            }
            if !records.is_empty() {
                batches.push((&package.name, path, records));
            }
        }
        if batches.is_empty() {
            return Ok((0, 0));
        }
        // Check the selected files before installing records. Use the same
        // bounded, single-range readers as report prefetch for bucket I/O.
        let local = storage::local_pool()?.is_some();
        let store = if local {
            kv.clone()
        } else {
            prefetch::bucket()?
        };
        let artifacts = cache.join("artifacts");
        probe_files(&artifacts, entries, &mut hints);
        let mut placements = vec![Placement::Missing; entries.len()];
        let blobs = pool::blobs(store.clone(), &self.scope)?;
        let staging = outputs::Staging::plain(artifacts.clone(), blobs);
        let check = |i: usize| {
            let (name, artifact) = &entries[i];
            materialize(&staging, &artifacts, name.borrow(), artifact)
        };
        let checked = packs::restore(
            self,
            store.as_ref(),
            &artifacts,
            &hints,
            &mut placements,
            check,
        )?;
        // Don't put 128 network workers on tiny local reads. Broad tmpfs
        // scans can overlap hashing before the first individual download;
        // on disk parallel opens in the same directory contend instead.
        let batch_hits = hints.iter().filter(|&&h| h == Hint::Present).count() >= MIN_PARALLEL_HITS
            && storage::on_tmpfs(&artifacts);
        let mut hits = Vec::new();
        let mut pending = Vec::new();
        let mut small_downloads = 0;
        for (i, &hint) in hints.iter().enumerate() {
            if hint == Hint::Unused || placements[i] == Placement::Downloaded {
                continue;
            }
            let small = entries[i].1.bytes <= 64 * 1024;
            if !small || hint == Hint::Missing {
                small_downloads += usize::from(small);
                pending.push(i);
            } else if batch_hits {
                hits.push(i);
                if hits.len() == HIT_BATCH {
                    check_hits(&hits, &mut placements, check)?;
                    hits.clear();
                }
            } else {
                placements[i] = check(i)?;
            }
        }
        // Many small creates in one tmpfs directory contend on metadata.
        const TMPFS_WRITERS: usize = 10;
        let workers = if !local {
            bucket_readers(&pending, entries, &hints)
        } else if pending.len() > TMPFS_WRITERS
            && small_downloads > pending.len() / 2
            && storage::on_tmpfs(&artifacts)
        {
            TMPFS_WRITERS
        } else {
            storage::WORKERS
        };
        // Size the reader pool using the original mix. Completing the large
        // jobs early must not widen the remaining batch. A missing blob is
        // a final result too, not a reason to issue the same GET again.
        if !checked.is_empty() {
            for (i, placement) in checked {
                placements[i] = placement;
                hints[i] = Hint::Unused;
            }
            pending.retain(|&i| hints[i] != Hint::Unused);
        }
        drop(hints);
        check_hits(&hits, &mut placements, check)?;
        let fetched = storage::parallel_with(workers, &pending, |_, &i| check(i))?;
        for (i, placement) in pending.into_iter().zip(fetched) {
            placements[i] = placement;
        }
        let downloaded = placements
            .iter()
            .filter(|p| **p == Placement::Downloaded)
            .count();
        let served = outputs::served_list(project);
        let mut installed = 0;
        // One continuous list across packages. Advance even for expired
        // records and lost install races; empty records repeat the offset.
        let mut start = 0;
        for (package, mut path, records) in batches {
            for ((input, record), end) in records {
                let range = start..end;
                start = end;
                let Some(local) = files.local(range.clone(), &placements) else {
                    continue;
                };
                let record = record.expect("planned output has a record");
                input.push_json(&mut path);
                let placed = outputs::install_record(&path, window.bytes(record)?, true)?;
                path.pop();
                if !placed {
                    continue;
                }
                outputs::note(&served, package, input.as_str())?;
                installed += 1;
                demand::installed(range.len(), local);
            }
        }
        Ok((installed, downloaded))
    }
}

pub(crate) fn restore(
    project: &Project,
    kv: &Arc<dyn Kv>,
    scope: &str,
    packages: &[Package],
    closure: Option<&Closure>,
    cache: &Path,
) -> Result<Report> {
    // Metadata is a hint; a bad root must not disable a legacy pool. Once
    // we start installing, never mask a corrupt file or a local I/O error.
    let fallback = |error| {
        eprintln!("Lake cache: restoring without the build snapshot: {error}");
        Ok(Report::Fallback)
    };
    let workspace = project.namespace();
    let (root, bytes) = match fetch(kv, scope, &workspace) {
        Ok(Some(loaded)) => loaded,
        Ok(None) => return Ok(Report::Miss),
        Err(error) => return fallback(error),
    };
    let mut storage = Vec::new();
    let mut window = stream::Window::new(bytes);
    let selection = match stream::read(
        &mut window,
        scope,
        &workspace,
        packages,
        closure,
        Some(cache),
        &mut storage,
    ) {
        Ok(snapshot) => snapshot,
        Err(error) => return fallback(error),
    };
    let (installed, downloaded) =
        selection.install(&mut window, &root, project, packages, kv, cache)?;
    Ok(Report::Restored {
        root: root.to_string(),
        installed,
        downloaded,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::encode;
    use covalence_cas_trait::{Get, Put};
    use covalence_kv_memory::MemoryKv;
    use serde_json::json;

    fn memory(data: &SpooledData) -> &[u8] {
        let SpooledData::InMemory(bytes) = data else {
            panic!("unexpected spill")
        };
        bytes.get_ref()
    }

    fn example() -> BuildSnapshot<'static> {
        BuildSnapshot::deserialize(json!({
            "format": VERSION, "scope": "a/b", "workspace": "o/r",
            "packages": {"demo": {
                "records": {"0123456789abcdef": {"data": null}},
                "index": {"modules": {"Demo": "0123456789abcdef"}}
            }}, "artifacts": {}
        }))
        .unwrap()
    }

    fn spilled<'a>(
        text: &[u8],
        closure: Option<&Closure>,
        storage: &'a mut Vec<String>,
    ) -> Result<Selection<&'a str>> {
        spill_with_cache(text, closure, None, storage)
    }

    fn spill_with_cache<'a>(
        text: &[u8],
        closure: Option<&Closure>,
        cache: Option<&Path>,
        storage: &'a mut Vec<String>,
    ) -> Result<Selection<&'a str>> {
        read_demo(&mut disk(text), closure, cache, storage)
    }

    fn disk(bytes: &[u8]) -> stream::Window {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(bytes).unwrap();
        stream::Window::new(SpooledData::OnDisk(file))
    }

    fn in_memory<'a>(
        bytes: &[u8],
        cache: Option<&Path>,
        storage: &'a mut Vec<String>,
    ) -> Result<Selection<&'a str>> {
        read_demo(&mut resident(bytes), None, cache, storage)
    }

    fn resident(bytes: &[u8]) -> stream::Window {
        let mut spool = spooled_tempfile(MEMORY_ROOT);
        spool.write_all(bytes).unwrap();
        let data = spool.into_inner();
        assert!(matches!(data, SpooledData::InMemory(_)));
        stream::Window::new(data)
    }

    fn read_demo<'a>(
        data: &mut stream::Window,
        closure: Option<&Closure>,
        cache: Option<&Path>,
        storage: &'a mut Vec<String>,
    ) -> Result<Selection<&'a str>> {
        let demo = Package {
            name: "demo".into(),
            dir: Default::default(),
            source: crate::project::Source::Repository,
        };
        stream::read(data, "a/b", "o/r", &[demo], closure, cache, storage)
    }

    #[test]
    fn both_windows_match_full_root_canonical_checks_and_nesting_limit() {
        let text = String::from_utf8(encode(&example()).unwrap()).unwrap();
        let check = |text: &str, valid| {
            assert_eq!(
                BuildSnapshot::decode(text.as_bytes(), "a/b", "o/r").is_ok(),
                valid
            );
            assert_eq!(
                spilled(text.as_bytes(), None, &mut Vec::new()).is_ok(),
                valid
            );
            assert_eq!(
                in_memory(text.as_bytes(), None, &mut Vec::new()).is_ok(),
                valid
            );
        };
        check(&text, true);
        for bad in [
            text.replace("a/b", "wrong"),
            text.replace("o/r", "o/other"),
            text.replace("demo", "../demo"),
            text.replacen("0123456789abcdef", "0000000000000000", 1),
            text.replace("0123456789abcdef", "0123456789abcdeF"),
            text.replace("0123456789abcdef", "0123456789abcde/"),
            text.replace("0123456789abcdef", "0123456789abcde"),
            text.replace("null", r#"null,"data":null"#),
            text.replace("null", r#"null,"service":"other""#),
            text.replace("null", r#"null,"x":{"z":0,"a":1}"#),
            text.replace("null", "-1"),
            text.replace("null", "1"),
            text.replace("null", " null"),
            text.replace("null", r#""0123456789abcdef.../file""#),
            text.replace("null", r#"null,"x":"\u0061""#),
            text[..text.len() - 1].to_owned(),
            format!("{text}\n"),
        ] {
            check(&bad, false);
        }
        for depth in [122, 123] {
            let data = format!("{}null{}", "[".repeat(depth), "]".repeat(depth));
            check(&text.replace("null", &data), depth == 122);
        }
    }

    #[test]
    fn resident_root_checks_the_entire_window_even_for_an_empty_selection() {
        let text = String::from_utf8(encode(&example()).unwrap()).unwrap();
        let field = r#"null,"message":"""#;
        let len = MEMORY_ROOT - text.replace("null", field).len();
        let bytes = text.replace("null", &format!(r#"null,"message":"{}""#, "a".repeat(len)));
        assert_eq!(bytes.len(), MEMORY_ROOT);
        let read = |raw: &[u8]| {
            let mut storage = Vec::new();
            read_demo(
                &mut resident(raw),
                Some(&Closure::new()),
                None,
                &mut storage,
            )
            .map(|selection| selection.records["demo"].is_empty())
        };
        assert!(read(bytes.as_bytes()).unwrap());
        assert!(read(&bytes.as_bytes()[..MEMORY_ROOT - 1]).is_err());
        let mut corrupt = bytes.into_bytes();
        corrupt[MEMORY_ROOT / 2] = 0xff;
        assert!(read(&corrupt).is_err());
    }

    #[test]
    fn install_rows_count_shared_files_and_isolate_misses_at_the_width_boundary() {
        for last in [65535, 65536] {
            let mut files = FileRows::new(last + 1);
            let mut placements = vec![Placement::Missing; last + 1];
            placements[1] = Placement::Downloaded;
            placements[last] = Placement::Local;
            // Reference offsets can outgrow the row type. The boundary
            // index must not wrap to zero (the missing file).
            for _ in 0..65536 {
                files.push(last);
            }
            for i in [1, 0, last, last, 1] {
                files.push(i);
            }
            assert_eq!(files.local(0..65536, &placements), Some(65536));
            assert_eq!(files.local(65536..65539, &placements), None);
            assert_eq!(files.local(65539..65539, &placements), Some(0));
            assert_eq!(files.local(65539..files.len(), &placements), Some(1));
        }
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn install_rows_preserve_full_width_indices_for_oversize_tables() {
        let last = u32::MAX as usize;
        let mut files = FileRows::new(last + 1);
        files.push(last);
        assert!(matches!(files, FileRows::Medium(v) if v == [u32::MAX]));
        let mut files = FileRows::new(last + 2);
        files.push(last + 1);
        assert!(matches!(files, FileRows::Large(v) if v == [last + 1]));
    }

    #[test]
    fn both_readers_install_exact_record_bytes_without_clobbering() {
        let mut snapshot = example();
        let input = "0123456789abcdef";
        let mut value = json!({
            "data": {"a": [null, false], "z": true},
            "diagnostics": [{"message": "λ\n\t", "n": u64::MAX}, -1.25],
            "service": null,
            "unknown": {"data": "not an artifact"},
        });
        value.sort_all_objects();
        let expected = encode(&value).unwrap();
        snapshot
            .packages
            .get_mut("demo")
            .unwrap()
            .records
            .insert(input.into(), Record::from_output(value).unwrap());
        let bytes = encode(&snapshot).unwrap();
        let small = BuildSnapshot::decode(&bytes, "a/b", "o/r").unwrap();
        let mut storage = Vec::new();
        let parsed = &small.packages["demo"].records[input];
        assert!(parsed.names().unwrap().next().is_none());
        assert_eq!(encode(parsed).unwrap(), expected);
        for mut window in [resident(&bytes), disk(&bytes)] {
            let selection = read_demo(&mut window, None, None, &mut storage).unwrap();
            let body = window
                .bytes(selection.records["demo"][0].1.unwrap())
                .unwrap();
            assert!(flat::encoded_names(body).unwrap().next().is_none());
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("record.json");
            assert!(outputs::install_record(&path, body, true).unwrap());
            assert_eq!(
                fs::metadata(&path).unwrap().modified().unwrap(),
                std::time::UNIX_EPOCH
            );
            assert!(!outputs::install_record(&path, b"{}", true).unwrap());
            assert_eq!(fs::read(path).unwrap(), expected);
        }
    }

    #[test]
    fn spill_validates_unselected_records_and_retains_original_pack_members() {
        let mut snapshot = example();
        let names = (0..10).map(|i| format!("{i:016x}.art")).collect::<Vec<_>>();
        let cid = Sha256::of(b"x").to_string();
        let mib = 1024 * 1024;
        // First pack is sparse, the next is skipped, and the last needs a
        // non-selected member. The oversized file must not split that pack.
        let sizes = [
            1,
            mib - 1,
            mib,
            1,
            mib - 1,
            mib / 4,
            mib + 1,
            mib / 4,
            mib / 2,
            1,
        ];
        snapshot.artifacts = artifact_table(
            names
                .iter()
                .zip(sizes)
                .map(|(k, bytes)| {
                    (
                        k.clone(),
                        Artifact {
                            cid: cid.clone(),
                            bytes,
                        },
                    )
                })
                .collect(),
        )
        .unwrap();
        let batch = snapshot.packages.get_mut("demo").unwrap();
        let input = "0123456789abcdef";
        let record = json!({"data":[0,5,6,7],"extra":{"a\nb":["λ", 1.25]}});
        batch
            .records
            .insert(input.into(), Record::from_output(record.clone()).unwrap());
        let other = "ffffffffffffffff";
        batch.records.insert(
            other.into(),
            Record::from_output(json!({"data":names})).unwrap(),
        );
        let closure = Closure::from([("demo".into(), BTreeSet::from(["Demo".into()]))]);
        let bytes = encode(&snapshot).unwrap();
        BuildSnapshot::decode(&bytes, "a/b", "o/r").unwrap();
        let mut storage = Vec::new();
        let mut window = disk(&bytes);
        let selected = read_demo(&mut window, Some(&closure), None, &mut storage).unwrap();
        assert_eq!(selected.records["demo"].len(), 1);
        let (key, body) = &selected.records["demo"][0];
        assert_eq!(key.as_str(), input);
        assert_eq!(
            window.bytes(body.unwrap()).unwrap(),
            encode(&record).unwrap()
        );
        let files = selected
            .artifacts
            .entries()
            .iter()
            .map(|(k, _)| *k)
            .collect::<Vec<_>>();
        assert_eq!(files, [0, 5, 6, 7, 8].map(|i| names[i].as_str()));
        assert_eq!(selected.pack_ranges.len(), 1);
        assert_eq!(selected.pack_ranges[0], 1..5);
        let empty = spilled(&bytes, Some(&Closure::new()), &mut storage).unwrap();
        assert!(empty.records["demo"].is_empty() && empty.artifacts.entries().is_empty());
        snapshot.artifacts.0[3].1.cid = Blake3::of(b"x").to_string();
        assert!(spilled(&encode(&snapshot).unwrap(), Some(&closure), &mut storage).is_err());
    }

    #[test]
    fn listed_outputs_keep_lock_keys_and_validate_even_discarded_bindings() {
        let cache = tempfile::tempdir().unwrap();
        let cache = cache.path().canonicalize().unwrap();
        let dir = cache.join("outputs/demo");
        fs::create_dir_all(&dir).unwrap();
        let mut snapshot = example();
        let package = snapshot.packages.get_mut("demo").unwrap();
        for i in 0..512 {
            let input = format!("{i:016x}");
            package.index.modules.insert(format!("T{i}"), input.clone());
            let data = if i == 0 { json!([0, 1]) } else { json!([1]) };
            let record = Record::from_output(json!({"data": data})).unwrap();
            if i == 0 {
                fs::write(dir.join(format!("{input}.json")), encode(&record).unwrap()).unwrap();
            }
            package.records.insert(input, record);
        }
        // An oversized binding belonging only to the hit can go, but
        // the other inputs still need the shared binding.
        snapshot.artifacts = artifact_table(
            (0..2)
                .map(|i| {
                    (
                        format!("{i:016x}.art"),
                        Artifact {
                            cid: Sha256::of(b"x").to_string(),
                            bytes: 2 * 1024 * 1024,
                        },
                    )
                })
                .collect(),
        )
        .unwrap();
        let bytes = encode(&snapshot).unwrap();
        let mut storage = Vec::new();
        let cold = spilled(&bytes, None, &mut storage).unwrap();
        let mut warm_storage = Vec::new();
        let warm = spill_with_cache(&bytes, None, Some(&cache), &mut warm_storage).unwrap();
        assert!(warm.records["demo"][0].1.is_none());
        assert!(warm.records["demo"][1].1.is_some());
        assert_eq!(warm.artifacts.entries().len(), 1);
        assert!(warm.artifacts.get("0000000000000001.art").is_some());
        let mut chunks = Vec::new();
        let resident = in_memory(&bytes, Some(&cache), &mut chunks).unwrap();
        assert!(resident.records["demo"][0].1.is_none());
        assert_eq!(
            encode(&resident.artifacts).unwrap(),
            encode(&warm.artifacts).unwrap()
        );
        let root = Blake3::of(&bytes);
        // A process with String keys must contend on the same stripe,
        // including listed keys and leading zeroes in wire order.
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut legacy = DefaultHasher::new();
        root.digest().hash(&mut legacy);
        for (name, package) in &snapshot.packages {
            name.hash(&mut legacy);
            for key in package.records.keys() {
                key.hash(&mut legacy);
            }
        }
        let stripe = format!("snapshot-{:02x}.lock", legacy.finish() as u8);
        drop(resident.install_lock(&cache, &root).unwrap());
        drop(cold.install_lock(&cache, &root).unwrap());
        drop(warm.install_lock(&cache, &root).unwrap());
        assert!(cache.join("covalence/locks").join(stripe).is_file());
        assert_eq!(
            fs::read_dir(cache.join("covalence/locks")).unwrap().count(),
            1
        );

        #[cfg(unix)]
        {
            // Force a listing hit that fails confirmation. Replaying
            // without hints must recover *both* bodies and bindings.
            std::os::unix::fs::symlink("gone", dir.join("0000000000000001.json")).unwrap();
            let retry = spill_with_cache(&bytes, None, Some(&cache), &mut warm_storage).unwrap();
            assert!(retry.records["demo"].iter().all(|(_, r)| r.is_some()));
            assert_eq!(retry.artifacts.entries().len(), 2);
            let replay = in_memory(&bytes, Some(&cache), &mut chunks).unwrap();
            assert!(replay.records["demo"].iter().all(|(_, r)| r.is_some()));
            assert_eq!(
                encode(&replay.artifacts).unwrap(),
                encode(&cold.artifacts).unwrap()
            );
        }
        snapshot.artifacts.0[0].1.cid = root.to_string();
        assert!(in_memory(&encode(&snapshot).unwrap(), Some(&cache), &mut chunks).is_err());
        assert!(
            spill_with_cache(
                &encode(&snapshot).unwrap(),
                None,
                Some(&cache),
                &mut warm_storage
            )
            .is_err()
        );
    }

    #[test]
    fn spill_merges_shared_and_interleaved_names_exactly_once() {
        let mut snapshot = example();
        let package = snapshot.packages.get_mut("demo").unwrap();
        let closure = Closure::from([("demo".into(), BTreeSet::from(["Demo".into()]))]);
        // Selected-only, skipped-only and shared names, repeated on each side.
        for (input, files) in [
            ("0123456789abcdef", vec![1, 3, 5]),
            ("1111111111111111", vec![0, 2, 3, 4]),
            ("2222222222222222", vec![2, 3]),
            ("3333333333333333", vec![1, 3]),
        ] {
            package.records.insert(
                input.into(),
                Record::from_output(json!({"data": files})).unwrap(),
            );
        }
        package
            .index
            .modules
            .insert("Demo:c".into(), "3333333333333333".into());
        // Keep files outside packs so only selected keys survive.
        let name = |i| format!("{i:016x}.art");
        let artifact = || Artifact {
            cid: Sha256::of(b"x").to_string(),
            bytes: 2 * 1024 * 1024,
        };
        let mut read = |ids: &[usize]| {
            let rows = ids.iter().map(|&i| (name(i), artifact())).collect();
            snapshot.artifacts = artifact_table(rows).unwrap();
            let mut storage = Vec::new();
            let selected = spilled(&encode(&snapshot).unwrap(), Some(&closure), &mut storage)?;
            Ok::<_, Error>(
                selected
                    .artifacts
                    .entries()
                    .iter()
                    .map(|(key, _)| key.to_string())
                    .collect::<Vec<_>>(),
            )
        };
        let keys = read(&[0, 1, 2, 3, 4, 5]).unwrap();
        assert_eq!(keys, [1, 3, 5].map(name));
        assert!(read(&[0, 1, 2, 3, 4, 5, 6]).is_err());
        assert!(read(&[0, 1, 3, 4, 5]).is_err());
    }

    #[test]
    fn verified_large_root_crosses_windows_and_bad_address_fails_before_decode() {
        let kv = MemoryKv::default().into_dyn();
        let cas = pool::store(kv.clone(), "a/b").unwrap();
        let text = String::from_utf8(encode(&example()).unwrap())
            .unwrap()
            .replace(
                "null",
                &format!(r#"null,"x":"{}""#, "a".repeat(MEMORY_ROOT)),
            );
        let root = Put::<Blake3>::put(&cas, text.into()).unwrap();
        let key = pointer("a/b", "o/r").unwrap();
        kv.put(key.as_bytes(), root.to_string().into()).unwrap();
        let (_, data) = fetch(&kv, "a/b", "o/r").unwrap().unwrap();
        assert!(matches!(data, SpooledData::OnDisk(_)));
        let mut storage = Vec::new();
        let mut window = stream::Window::new(data);
        let empty = stream::read(&mut window, "a/b", "o/r", &[], None, None, &mut storage).unwrap();
        assert!(empty.records.is_empty());
        kv.put(
            cas.key(&root).as_bytes(),
            zstd::bulk::compress(&encode(&example()).unwrap(), 1)
                .unwrap()
                .into(),
        )
        .unwrap();
        assert!(fetch(&kv, "a/b", "o/r").is_err());
    }

    #[test]
    fn streamed_publication_checks_the_entire_second_encoding_before_storage() {
        let kv = MemoryKv::default().into_dyn();
        let cas = pool::store(kv.clone(), "a/b")
            .unwrap()
            .with_compression(Compression::zstd(ZSTD_LEVEL));
        let mut snapshot = example();
        snapshot.packages.get_mut("demo").unwrap().records.insert(
            "0123456789abcdef".into(),
            Record::from_output(json!({"data": null, "log": ["λ\n".repeat(100_000)]})).unwrap(),
        );
        let bytes = encode(&snapshot).unwrap();
        let root = Blake3::of(&bytes);
        let len = bytes.len() as u64;
        // The first case closes the pipe while the encoder still has work.
        for (id, size) in [(root, 1), (root, len + 1), (Blake3::of(b"other"), len)] {
            assert!(snapshot.upload(&cas, &id, size).is_err());
            assert!(!cas.has(&id.into()).unwrap());
        }
        snapshot.publish(&kv, Path::new(".")).unwrap();
        let (published, stored) = fetch(&kv, "a/b", "o/r").unwrap().unwrap();
        assert_eq!(published, root);
        assert_eq!(memory(&stored), bytes);
    }

    #[test]
    fn new_publication_moves_only_the_hint() {
        let kv = MemoryKv::default().into_dyn();
        let mut snapshot = example();
        let first = encode(&snapshot).unwrap();
        let root = Blake3::of(&first);
        snapshot.publish(&kv, Path::new(".")).unwrap();
        snapshot.publish(&kv, Path::new(".")).unwrap();
        let read = || {
            let (id, bytes) = fetch(&kv, "a/b", "o/r").unwrap().unwrap();
            BuildSnapshot::decode(memory(&bytes), "a/b", "o/r").unwrap();
            id
        };
        assert_eq!(read(), root);
        snapshot
            .packages
            .get_mut("demo")
            .unwrap()
            .index
            .modules
            .clear();
        snapshot.publish(&kv, Path::new(".")).unwrap();
        assert_ne!(read(), root);
        let cas = pool::store(kv.clone(), "a/b").unwrap();
        assert_eq!(cas.get(&root).unwrap().unwrap(), first);
        let key = pointer("a/b", "o/r/other").unwrap();
        kv.put(key.as_bytes(), root.to_string().into()).unwrap();
        let (_, bytes) = fetch(&kv, "a/b", "o/r/other").unwrap().unwrap();
        assert!(BuildSnapshot::decode(memory(&bytes), "a/b", "o/r/other").is_err());
    }

    #[test]
    fn matching_cid_does_not_excuse_noncanonical_json() {
        let kv = MemoryKv::default().into_dyn();
        let cas = pool::store(kv.clone(), "a/b").unwrap();
        let key = pointer("a/b", "o/r").unwrap();
        let canonical = String::from_utf8(encode(&example()).unwrap()).unwrap();
        for text in [
            format!("{canonical}\n"),
            canonical.replace(r#""data":null"#, r#""data":null,"data":null"#),
            canonical.replace(r#""data":null"#, r#""data":{"z":true,"a":false}"#),
            canonical.replace(r#""data":null"#, r#""data":null,"extra":[{"z":1,"a":2}]"#),
            canonical.replace(r#""data":null"#, r#""data":[{"a":1,"a":1}]"#),
        ] {
            let root = Put::<Blake3>::put(&cas, text.into()).unwrap();
            kv.put(key.as_bytes(), root.to_string().into()).unwrap();
            let (_, bytes) = fetch(&kv, "a/b", "o/r").unwrap().unwrap();
            assert!(
                matches!(BuildSnapshot::decode(memory(&bytes), "a/b", "o/r"),
                Err(Error::Invalid { message }) if message == "noncanonical build snapshot")
            );
        }
    }

    #[test]
    fn borrowed_table_preserves_v1_bytes_and_rejects_ambiguous_entries() {
        let mut snapshot = example();
        let name = "0123456789abcdef.art";
        let cid = Sha256::of(b"demo").to_string();
        // Only the artifact table is restricted to unescaped text. Record
        // keys and module names can still require JSON escapes.
        let package = snapshot.packages.get_mut("demo").unwrap();
        let input = "0123456789abcdef";
        package.index.modules.insert("A.\"B".into(), input.into());
        package.records.insert(
            input.into(),
            Record::from_output(json!({"data": {"a\nb": name}})).unwrap(),
        );
        snapshot.artifacts = artifact_table(vec![(
            name.into(),
            Artifact {
                cid: cid.clone(),
                bytes: 4,
            },
        )])
        .unwrap();
        let text = String::from_utf8(encode(&snapshot).unwrap()).unwrap();
        let decoded = BuildSnapshot::decode(text.as_bytes(), "a/b", "o/r").unwrap();
        assert_eq!(encode(&decoded).unwrap(), text.as_bytes());
        let (key, artifact) = decoded.artifacts.entries().first().unwrap();
        for field in [*key, artifact.cid] {
            assert!(text.as_bytes().as_ptr_range().contains(&field.as_ptr()));
        }

        let entry = format!(r#""{name}":{{"cid":"{cid}","bytes":4}}"#);
        for bad in [
            text.replace(&entry, &format!("{entry},{entry}")),
            text.replace(&entry, &entry.replace(name, r"\u0030123456789abcdef.art")),
            text.replace(&cid, &cid.replacen('b', r"\u0062", 1)),
            text.replace(&cid, &Blake3::of(b"demo").to_string()),
        ] {
            assert!(BuildSnapshot::decode(bad.as_bytes(), "a/b", "o/r").is_err());
            assert!(spilled(bad.as_bytes(), None, &mut Vec::new()).is_err());
        }
    }

    #[test]
    fn publication_sorts_and_shares_only_identical_bindings() {
        let entry = |name: &str, bytes: &[u8], len| {
            (
                name.to_owned(),
                Artifact {
                    cid: Sha256::of(bytes).to_string(),
                    bytes: len,
                },
            )
        };
        let a = || entry("0000000000000001.art", b"a", 1);
        let b = || entry("0000000000000002.art", b"b", 1);
        let table = artifact_table(vec![b(), a(), b(), a()]).unwrap();
        let legacy = BTreeMap::from([a(), b()]);
        assert_eq!(encode(&table).unwrap(), encode(&legacy).unwrap());
        for conflict in [entry(&a().0, b"b", 1), entry(&a().0, b"a", 2)] {
            assert!(artifact_table(vec![a(), b(), conflict, a()]).is_err());
        }
    }

    #[test]
    fn wire_order_matters_even_when_the_graph_is_valid() {
        let mut s = example();
        let a = "0000000000000001.art";
        let b = "0000000000000002.art";
        let record = Record::from_output(json!({"data": [a,b], "service": null})).unwrap();
        s.packages
            .get_mut("demo")
            .unwrap()
            .records
            .insert("0123456789abcdef".into(), record);
        let artifact = || Artifact {
            cid: Sha256::of(b"a").to_string(),
            bytes: 1,
        };
        s.artifacts = artifact_table(vec![(b.into(), artifact()), (a.into(), artifact())]).unwrap();
        let text = String::from_utf8(encode(&s).unwrap()).unwrap();
        let decode =
            |bytes: &str| BuildSnapshot::decode(bytes.as_bytes(), "a/b", "o/r").map(|_| ());
        decode(&text).unwrap();
        let (head, tail) = text.split_once(r#""artifacts":"#).unwrap();
        let swapped = tail.replace(a, "swap").replace(b, a).replace("swap", b);
        assert!(decode(&format!(r#"{head}"artifacts":{swapped}"#)).is_err());
        let data = format!(r#""data":["{a}","{b}"]"#);
        let service = r#""service":null"#;
        assert!(
            decode(&text.replace(&format!("{data},{service}"), &format!("{service},{data}")))
                .is_err()
        );
        assert!(decode(&text.replace(service, r#""service":{}"#)).is_err());
    }

    #[test]
    fn references_may_repeat_but_must_cover_exactly_the_artifact_table() {
        let mut snapshot = example();
        let name = "0123456789abcdef.art";
        let records = &mut snapshot.packages.get_mut("demo").unwrap().records;
        for input in ["0123456789abcdef", "fedcba9876543210"] {
            records.insert(
                input.into(),
                Record::from_output(json!({"data": name})).unwrap(),
            );
        }
        let artifact = || Artifact {
            cid: Sha256::of(b"demo").to_string(),
            bytes: 4,
        };
        snapshot.artifacts = artifact_table(vec![(name.into(), artifact())]).unwrap();
        snapshot.validate("a/b", "o/r").unwrap();
        let extra = || ("fedcba9876543210.art".into(), artifact());
        snapshot.artifacts = artifact_table(vec![extra(), (name.into(), artifact())]).unwrap();
        assert!(snapshot.validate("a/b", "o/r").is_err());
        snapshot.artifacts = artifact_table(vec![extra()]).unwrap();
        assert!(snapshot.validate("a/b", "o/r").is_err());
    }

    #[test]
    fn even_a_correctly_addressed_root_requires_a_valid_graph() {
        let invalid = |s: BuildSnapshot| assert!(s.validate("a/b", "o/r").is_err());
        let mut s = example();
        s.format.push('2');
        invalid(s);
        let mut s = example();
        let outputs = s.packages.remove("demo").unwrap();
        s.packages.insert("../unsafe".into(), outputs);
        invalid(s);
        let mut s = example();
        s.packages
            .get_mut("demo")
            .unwrap()
            .index
            .modules
            .insert("Demo".into(), "0000000000000000".into());
        invalid(s);
        for name in ["../unsafe", "0123456789abcdef.olean"] {
            let mut s = example();
            s.packages.get_mut("demo").unwrap().records.insert(
                "0123456789abcdef".into(),
                Record::from_output(json!({"data": name})).unwrap(),
            );
            invalid(s);
        }
    }

    #[test]
    fn broad_scan_and_bounded_fallback_find_the_same_missing_members() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let entries = (0..600)
            .map(|i| {
                (
                    format!("{i:016x}.art"),
                    Artifact {
                        cid: String::new(),
                        bytes: 0,
                    },
                )
            })
            .collect::<Vec<_>>();
        let check = |len, present: bool| {
            let mut hints = vec![Hint::Missing; len];
            // Pack-only rows must stay unused, whether listed or absent.
            if len > 3 {
                hints[2..4].fill(Hint::Unused);
            }
            probe_files(dir, &entries[..len], &mut hints);
            for (i, hint) in hints.into_iter().enumerate() {
                let expected = match i {
                    2 | 3 => Hint::Unused,
                    _ if present && i % 2 == 0 => Hint::Present,
                    _ => Hint::Missing,
                };
                assert!(hint == expected, "row {i}");
            }
        };
        check(entries.len(), false);
        for (name, _) in entries.iter().step_by(2) {
            fs::write(dir.join(name), b"").unwrap();
        }
        check(entries.len(), true);
        // More unrelated entries than the scan budget. No dependence on
        // native directory order, including when no selected entry is seen.
        for (name, _) in &entries {
            fs::write(dir.join(format!("other-{name}")), b"").unwrap();
        }
        check(entries.len(), true);
        check(2, true);
    }

    #[test]
    fn bucket_fanout_only_narrows_for_a_majority_of_large_misses() {
        let mut entries = (0..128)
            .map(|i| {
                (
                    format!("{i:016x}.art"),
                    Artifact {
                        cid: String::new(),
                        bytes: 1024 * 1024 + 1,
                    },
                )
            })
            .collect::<Vec<_>>();
        let pending = (0..128).collect::<Vec<_>>();
        let mut hints = vec![Hint::Present; 128];
        hints[..64].fill(Hint::Missing);
        assert_eq!(
            bucket_readers(&pending, &entries, &hints),
            prefetch::WORKERS
        );
        hints[64] = Hint::Missing;
        assert_eq!(bucket_readers(&pending, &entries, &hints), LARGE_READERS);
        entries[64].1.bytes -= 1;
        assert_eq!(
            bucket_readers(&pending, &entries, &hints),
            prefetch::WORKERS
        );
    }

    #[test]
    fn loose_snapshot_downloads_verify_empty_files_and_partial_hash_blocks() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let kv = MemoryKv::default().into_dyn();
        let blobs = pool::blobs(kv.clone(), "a/b").unwrap();
        let staging =
            outputs::Staging::plain(tmp.path().to_owned(), pool::blobs(kv, "a/b").unwrap());
        let src = tmp.path().join("src");
        for size in [0, 7, 16_384, 32_769, 131_075] {
            let mut bytes = vec![0; size];
            blake3::Hasher::new().finalize_xof().fill(&mut bytes);
            let name = format!("{:016x}.art", lake_hash::of(&bytes));
            let cid = Sha256::of(&bytes);
            fs::write(&src, &bytes).unwrap();
            blobs.put_file(&cid, &src).unwrap();
            let path = tmp.path().join(&name);
            let mut artifact = Artifact {
                cid: cid.to_string(),
                bytes: u64::MAX,
            };
            let place = |a: &Artifact<String>| materialize(&staging, tmp.path(), &name, a);
            assert!(place(&artifact).is_err());
            assert!(!path.exists());
            artifact.bytes = size as u64;
            assert!(matches!(place(&artifact), Ok(Placement::Downloaded)));
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o400
            );
            assert_eq!(fs::read(&path).unwrap(), bytes);
            fs::remove_file(path).unwrap();
        }
        fs::remove_file(src).unwrap();
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    #[test]
    fn oversized_download_checks_both_hashes_and_exact_length_before_retry() {
        let tmp = tempfile::tempdir().unwrap();
        let kv = MemoryKv::default().into_dyn();
        let blobs = pool::blobs(kv.clone(), "a/b").unwrap();
        let staging = outputs::Staging::plain(tmp.path().to_owned(), blobs);
        let mut bytes = vec![42; 1024 * 1024 + 1];
        let name = format!("{:016x}.art", lake_hash::of(&bytes));
        let cid = Sha256::of(&bytes);
        let key = KvCas::with_prefix(kv.clone(), "lake/a/b/cas")
            .unwrap()
            .with_hash()
            .with_compression(Compression::zstd(1))
            .key(&cid);
        let len = bytes.len() as u64;
        let place = |name: &str, bytes| {
            materialize(
                &staging,
                tmp.path(),
                name,
                &Artifact {
                    cid: cid.to_string(),
                    bytes,
                },
            )
        };
        assert!(matches!(place(&name, len), Ok(Placement::Missing)));
        let put = |data: &[u8]| {
            kv.put(key.as_bytes(), zstd::encode_all(data, 1).unwrap().into())
                .unwrap()
        };
        *bytes.last_mut().unwrap() ^= 1;
        let other = format!("{:016x}.art", lake_hash::of(&bytes));
        put(&bytes);
        assert!(place(&other, len).is_err()); // matching Lake name, wrong CID
        *bytes.last_mut().unwrap() ^= 1;
        put(&bytes);
        assert!(place(&other, len).is_err()); // matching CID, wrong Lake name
        assert!(place(&name, len - 1).is_err());
        assert!(place(&name, len + 1).is_err());
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
        assert!(matches!(place(&name, len), Ok(Placement::Downloaded)));
        assert!(matches!(place(&name, len), Ok(Placement::Local)));
        assert_eq!(fs::read(tmp.path().join(name)).unwrap(), bytes);
    }

    #[test]
    fn local_snapshot_hits_require_exact_eof_even_at_a_buffer_boundary() {
        let tmp = tempfile::tempdir().unwrap();
        let blobs = pool::blobs(MemoryKv::default().into_dyn(), "a/b").unwrap();
        let staging = outputs::Staging::plain(tmp.path().to_owned(), blobs);
        for size in [0, 8192, 65_536, 65_537, 128 * 1024, 128 * 1024 + 3] {
            let mut bytes = vec![42; size];
            let name = format!("{:016x}.art", lake_hash::of(&bytes));
            let path = tmp.path().join(&name);
            let artifact = Artifact {
                cid: Sha256::of(&bytes).to_string(),
                bytes: size as u64,
            };
            let place = || materialize(&staging, tmp.path(), &name, &artifact);
            fs::write(&path, &bytes).unwrap();
            assert!(matches!(place(), Ok(Placement::Local)));
            // Both hashes match the prefix. The trailing byte must still fail.
            bytes.push(0);
            fs::write(&path, &bytes).unwrap();
            let error = place().err().unwrap().to_string();
            assert!(error.contains("Lake hash"));
            assert!(error.contains(&format!("stopped after {}", size + 1)));
            assert_eq!(fs::read(&path).unwrap(), bytes);
            if size > 0 {
                fs::write(&path, &bytes[..size - 1]).unwrap();
                assert!(place().is_err());
            }
        }
    }

    #[test]
    fn local_snapshot_checks_both_hashes_through_the_last_partial_block() {
        let tmp = tempfile::tempdir().unwrap();
        let blobs = pool::blobs(MemoryKv::default().into_dyn(), "a/b").unwrap();
        let staging = outputs::Staging::plain(tmp.path().to_owned(), blobs);
        let mut bytes = vec![42; 128 * 1024 + 1];
        let name = format!("{:016x}.art", lake_hash::of(&bytes));
        let path = tmp.path().join(&name);
        let mut artifact = Artifact {
            cid: Sha256::of(&bytes).to_string(),
            bytes: bytes.len() as u64,
        };
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        fs::write(&path, &bytes).unwrap();
        let error = materialize(&staging, tmp.path(), &name, &artifact)
            .err()
            .unwrap();
        assert!(error.to_string().contains("Lake hash"));

        // Correct Lake name and length, but the snapshot addresses other bytes.
        artifact.cid = Sha256::of(&bytes).to_string();
        bytes[last] ^= 1;
        fs::write(&path, &bytes).unwrap();
        let error = materialize(&staging, tmp.path(), &name, &artifact)
            .err()
            .unwrap();
        assert!(error.to_string().contains("does not match snapshot"));
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn batched_hits_recheck_disappearances_and_report_corruption_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let blobs = pool::blobs(MemoryKv::default().into_dyn(), "a/b").unwrap();
        let mut files = BTreeMap::new();
        for i in 0..=MIN_PARALLEL_HITS {
            let bytes = i.to_le_bytes();
            let name = format!("{:016x}.art", lake_hash::of(&bytes));
            fs::write(dir.join(&name), bytes).unwrap();
            files.insert(
                name,
                Artifact {
                    cid: Sha256::of(&bytes).to_string(),
                    bytes: bytes.len() as u64,
                },
            );
        }
        let hits = files
            .iter()
            .map(|(name, artifact)| (name.as_str(), artifact))
            .collect::<Vec<_>>();
        // Two entries disappeared after listing. Only one is in the pool.
        let (first, artifact) = hits[0];
        let last = hits.last().unwrap().0;
        blobs
            .put_file(&artifact.id().unwrap(), &dir.join(first))
            .unwrap();
        fs::remove_file(dir.join(first)).unwrap();
        fs::remove_file(dir.join(last)).unwrap();
        let staging = outputs::Staging::plain(dir.to_owned(), blobs);
        let rows = (0..hits.len()).collect::<Vec<_>>();
        let check = |i: usize| materialize(&staging, dir, hits[i].0, hits[i].1);
        let mut placed = vec![Placement::Missing; hits.len()];
        check_hits(&rows, &mut placed, check).unwrap();
        assert!(placed[0] == Placement::Downloaded);
        assert!(placed[hits.len() - 1] == Placement::Missing);
        assert!(
            placed[1..hits.len() - 1]
                .iter()
                .all(|&p| p == Placement::Local)
        );

        // A failure early in another run must not mask an earlier name.
        let earlier = hits[100].0;
        let later = hits[260].0;
        for name in [earlier, later] {
            fs::write(dir.join(name), [0xff; size_of::<usize>()]).unwrap();
        }
        let error = check_hits(&rows, &mut placed, check).unwrap_err();
        assert!(error.to_string().contains(earlier));
    }

    #[test]
    fn missing_files_and_wrong_lengths_never_install_and_warm_files_are_checked() {
        let kv = MemoryKv::default().into_dyn();
        let blobs = pool::blobs(kv.clone(), "a/b").unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let bytes = b"demo";
        let name = format!("{:016x}.art", crate::lake_hash::of(bytes));
        let src = tmp.path().join("src");
        let dst = tmp.path().join(&name);
        fs::write(&src, bytes).unwrap();
        let (cid, len) = blobs::hash_artifact(&name, &src).unwrap();
        let text = cid.to_string();
        let mut artifact = Artifact {
            cid: text.as_str(),
            bytes: len,
        };
        let staging =
            outputs::Staging::plain(tmp.path().to_owned(), pool::blobs(kv, "a/b").unwrap());
        let place = |a: &Artifact<&str>| materialize(&staging, tmp.path(), &name, a);
        assert!(place(&artifact).unwrap() == Placement::Missing);
        blobs.put_file(&cid, &src).unwrap();
        artifact.bytes += 1;
        assert!(place(&artifact).is_err());
        assert!(!dst.exists());
        artifact.bytes = len;
        assert!(place(&artifact).unwrap() == Placement::Downloaded);
        assert!(place(&artifact).unwrap() == Placement::Local);
        artifact.bytes += 1;
        assert!(place(&artifact).is_err());
        artifact.bytes = len;
        let wrong = Sha256::of(b"oops").to_string();
        assert!(
            place(&Artifact {
                cid: wrong.as_str(),
                bytes: len
            })
            .is_err()
        );
        fs::remove_file(&dst).unwrap();
        // A local error other than NotFound must not turn into a download.
        std::os::unix::fs::symlink(&dst, &dst).unwrap();
        assert!(matches!(place(&artifact), Err(Error::Io { .. })));
        fs::remove_file(&dst).unwrap();
        fs::write(&dst, b"oops").unwrap();
        assert!(place(&artifact).is_err());
        assert_eq!(fs::read(&dst).unwrap(), b"oops");
    }
}
