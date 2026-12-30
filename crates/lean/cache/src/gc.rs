//! Eviction of the toolchain scopes a host stopped using.
//!
//! Lake keeps every scope's artifacts and output records in one cache
//! directory, so a scope is not a directory to delete. Each command records
//! the scope it uses, with the project's `lean-toolchain`, under
//! `covalence/scopes/`. `gc` keeps the scopes used within [`DAYS`] days, the
//! most recently used one, and every scope of a toolchain one of those uses.
//! For the rest it deletes:
//!
//! - the output records (`outputs/<package>/<input>.json`) that only their
//!   installed maps, or the upstream snapshots of their toolchains, name;
//! - the artifacts those records and entries name that no remaining record
//!   and no kept map or snapshot names;
//! - their installed roots, their snapshots' markers and mappings, and their
//!   use records;
//! - the Lean release archives kept for toolchains none of the kept scopes
//!   uses (`covalence/toolchains/<elan's name>/`).
//!
//! Records of local builds belong to no map, so they and their artifacts
//! stay. Every other command holds the cache lock shared while it runs, and
//! `gc` runs only when it can take the lock exclusively, so it never deletes
//! what a running command uses.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashSet},
    env,
    fmt::Write as _,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant, SystemTime},
};

use covalence_cas_prolly::LexiconTree;
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    error::{Error, IoResult, Result, encode, invalid, json},
    local::Local,
    mapping, pool,
    project::package_name,
};

/// Days a scope stays after its last use: 14 unless set.
pub(crate) const DAYS: &str = "COVALENCE_LAKE_GC_DAYS";
/// `get` collects afterwards when the cache's file system has less than this
/// percentage free: 10 unless set; 0 never.
pub(crate) const FREE: &str = "COVALENCE_LAKE_GC_FREE_PERCENT";

/// The local layer's per-scope root directories.
const LEVELS: [&str; 2] = ["mapped", "installed"];

/// Held shared by a command for its whole run.
pub(crate) struct InUse {
    _lock: File,
}

fn lock_file(directory: &Path) -> Result<File> {
    let state = directory.join("covalence");
    fs::create_dir_all(&state).operation("create local pool directory")?;
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(state.join("lock"))
        .operation("open the Lake cache lock")
}

/// Marks the cache in `directory` in use until the result drops.
pub(crate) fn in_use(directory: &Path) -> Result<InUse> {
    let lock = lock_file(directory)?;
    lock.lock_shared().operation("lock the Lake cache")?;
    Ok(InUse { _lock: lock })
}

/// Records that this host uses `scope`, for a project pinning `toolchain`.
pub(crate) fn record_use(directory: &Path, scope: &str, toolchain: Option<&str>) -> Result<()> {
    mapping::segment_path(scope)?;
    let path = directory.join("covalence").join("scopes").join(scope);
    let parent = path
        .parent()
        .ok_or_else(|| invalid("scope record has no parent"))?;
    fs::create_dir_all(parent).operation("create scope record directory")?;
    crate::atomic::write(
        &path,
        toolchain.unwrap_or_default(),
        "record the scope's use",
    )
}

fn setting(name: &str, default: u64) -> Result<u64> {
    match env::var(name) {
        Ok(value) => value
            .parse()
            .map_err(|_| invalid(format!("{name} must be a whole number, not {value:?}"))),
        Err(env::VarError::NotPresent) => Ok(default),
        Err(env::VarError::NotUnicode(_)) => Err(invalid(format!("{name} is not UTF-8"))),
    }
}

/// `cov-lake-cache gc`: collect the scopes unused for [`DAYS`] days.
pub(crate) fn collect(directory: &Path) -> Result<()> {
    let days = setting(DAYS, 14)?;
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(days.saturating_mul(86_400)))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    match sweep(directory, cutoff)? {
        Some(report) => println!(
            "Lake cache gc: {}",
            String::from_utf8_lossy(&encode(&report)?)
        ),
        None => println!("Lake cache gc: skipped while another cov-lake-cache command runs"),
    }
    Ok(())
}

/// After a restore, [`collect`] if the disk is fuller than [`FREE`] allows.
pub(crate) fn after_restore(directory: &Path) -> Result<()> {
    let percent = setting(FREE, 10)?;
    if percent == 0 {
        return Ok(());
    }
    let disk = rustix::fs::statvfs(directory).map_err(|error| Error::Io {
        operation: "read the cache's free space".into(),
        source: error.into(),
    })?;
    if disk.f_bavail.saturating_mul(100) >= disk.f_blocks.saturating_mul(percent) {
        return Ok(());
    }
    collect(directory)
}

#[derive(Debug, Serialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct Report {
    kept: Vec<String>,
    deleted: Vec<String>,
    snapshots: usize,
    records: usize,
    artifacts: usize,
    /// Bytes of the artifacts unlinked; worktrees that hard-link them keep
    /// theirs until they go too.
    bytes: u64,
    seconds: f64,
}

struct Scope {
    used: SystemTime,
    toolchain: Option<String>,
}

/// An upstream snapshot a restore installed.
struct Snapshot {
    marker: PathBuf,
    used: SystemTime,
    package: String,
    toolchain: String,
    /// Lake's mapping file for the snapshot.
    mapping: PathBuf,
}

// A mappings-only install may name millions of files without having any
// of them locally. Under the exclusive cache lock a small directory listing
// can rule out absent hashes before we index, sort or probe those names.
// A hit is only a hint: keep using the full, case-sensitive filename for
// protection and deletion, including aliases, links and non-files.
const LOCAL_LIMIT: usize = 4096;
const PROBE: &str = "0000000000000000000000000000000000000000000000000000000000000000";

// Once we know how many distinct paths would need a lookup, a longer
// listing can pay for itself. Spend at most one extra entry per four
// candidates, still bounding the temporary index for very large caches.
fn listing_limit(candidates: usize) -> usize {
    (candidates / 4).clamp(LOCAL_LIMIT, 256 * 1024)
}

fn local_hashes(directory: &Path, limit: usize) -> Option<HashSet<u64>> {
    // Listing does not imply search permission. Only skip lookups through
    // this length, and fall back on any ambiguity or listing failure.
    if !matches!(directory.join(PROBE).symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound)
    {
        return None;
    }
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Some(HashSet::new()),
        Err(_) => return None,
    };
    let mut hashes = HashSet::new();
    for (i, entry) in entries.enumerate() {
        if i == limit {
            return None;
        }
        let name = entry.ok()?.file_name();
        if !name.is_ascii() {
            return None;
        }
        // Accept uppercase hex as well for case-insensitive volumes.
        if let Some(prefix) = name.to_str()?.get(..16)
            && let Ok(hash) = u64::from_str_radix(prefix, 16)
        {
            hashes.insert(hash);
        }
    }
    Some(hashes)
}

/// Lake maps and snapshots share a handful of suffixes across many files.
/// The full suffix (including an empty one) and the 16 lowercase hex digits
/// together identify the file. Only validated names reach this index.
#[derive(Default)]
struct ArtifactNames {
    groups: BTreeMap<Box<str>, HashSet<u64>>,
    other: HashSet<Box<str>>,
}

impl ArtifactNames {
    fn key(name: &str) -> (u64, &str) {
        let (hash, suffix) = name.split_at(16);
        (mapping::hash_value(hash), suffix)
    }

    fn insert(&mut self, name: &str) -> bool {
        let (hash, suffix) = Self::key(name);
        // A valid mapping can have a different extension for every file.
        // Bound the number of sets; a suffix always keeps its group.
        if let Some(group) = self.groups.get_mut(suffix) {
            group.insert(hash)
        } else if self.groups.len() < 32 {
            self.groups.insert(suffix.into(), HashSet::from([hash]));
            true
        } else {
            self.other.insert(name.into())
        }
    }

    fn contains(&self, name: &str) -> bool {
        let (hash, suffix) = Self::key(name);
        match self.groups.get(suffix) {
            Some(group) => group.contains(&hash),
            None => self.other.contains(name),
        }
    }

    fn remove(&mut self, name: &str) {
        let (hash, suffix) = Self::key(name);
        if let Some(group) = self.groups.get_mut(suffix) {
            group.remove(&hash);
        } else {
            self.other.remove(name);
        }
    }

    fn is_empty(&self) -> bool {
        self.other.is_empty() && self.groups.values().all(HashSet::is_empty)
    }

    fn len(&self) -> usize {
        self.groups.values().map(HashSet::len).sum::<usize>() + self.other.len()
    }

    // Never filter a path longer than the search probe: its lookup may
    // fail even if absent. A prefix hit still needs an exact lookup.
    fn retain_local(&mut self, local: &HashSet<u64>) {
        for (suffix, group) in &mut self.groups {
            if 16 + suffix.len() <= PROBE.len() {
                group.retain(|hash| local.contains(hash));
            }
        }
        self.other
            .retain(|name| name.len() > PROBE.len() || local.contains(&Self::key(name).0));
    }

    // Fixed-width lowercase hex sorts in numeric order. Break ties by the
    // complete suffix, including names beyond the group limit. Release each
    // hash table as we copy its keys into the sort buffer.
    fn remove_files(mut self, filter: ArtifactFilter) -> Result<(usize, u64)> {
        // After excluding surviving records, the final count can justify
        // a larger listing before allocating the sort buffer.
        let mut path = filter.finish(&mut self);
        let mut names = Vec::with_capacity(self.len());
        for (suffix, group) in &mut self.groups {
            names.extend(
                std::mem::take(group)
                    .into_iter()
                    .map(|hash| (hash, suffix.as_ref())),
            );
        }
        names.extend(self.other.iter().map(|name| Self::key(name)));
        names.sort_unstable();

        // Stop at the first unlink error in the original filename order.
        let (mut artifacts, mut bytes) = (0, 0);
        let mut name = String::new();
        for (hash, suffix) in names {
            name.clear();
            write!(name, "{hash:016x}{suffix}").expect("write to String");
            path.push(&name);
            if let Some(size) = remove(&path)? {
                artifacts += 1;
                bytes += size;
            }
            path.pop();
        }
        Ok((artifacts, bytes))
    }
}

/// The output records and snapshot mappings some scopes reach.
#[derive(Default)]
struct Reach {
    inputs: BTreeMap<String, HashSet<u64>>,
    mappings: BTreeSet<PathBuf>,
}

// The initial listing can overflow even when only a small fraction of a
// large revision is installed. Try again as the indexes grow, before we
// retain a whole revision's worth of missing names. Count distinct names
// across both indexes, not references repeated across revisions.
struct ArtifactFilter {
    directory: PathBuf,
    local: Option<HashSet<u64>>,
    indexed: usize,
    tried: usize,
}

impl ArtifactFilter {
    fn new(directory: PathBuf, evict: bool) -> Self {
        Self {
            local: if evict {
                local_hashes(&directory, LOCAL_LIMIT)
            } else {
                None
            },
            directory,
            indexed: 0,
            tried: LOCAL_LIMIT,
        }
    }

    fn absent(&self, name: &str) -> bool {
        name.len() <= PROBE.len()
            && self.local.as_ref().is_some_and(|local| {
                local.is_empty() || !local.contains(&ArtifactNames::key(name).0)
            })
    }

    fn insert(&mut self, names: &mut ArtifactNames, name: &str) {
        if !names.insert(name) || self.local.is_some() {
            return;
        }
        self.indexed += 1;
        // Quadruple the listing budget at most twice during the walk.
        if self.indexed == 16 * LOCAL_LIMIT || self.indexed == 64 * LOCAL_LIMIT {
            let limit = listing_limit(self.indexed);
            // Avoid speculative scans of dense directories. Estimate 24 bytes
            // per entry (16 hex digits plus a short extension and overhead).
            // Directory sizes vary by filesystem: this hint only defers a
            // retry. Only a complete listing can rule out an artifact.
            if self
                .directory
                .metadata()
                .is_ok_and(|m| m.len() <= 24 * limit as u64)
            {
                self.try_listing(names, limit);
            }
        }
    }

    fn try_listing(&mut self, names: &mut ArtifactNames, limit: usize) {
        self.tried = limit;
        self.local = local_hashes(&self.directory, limit);
        if let Some(local) = &self.local {
            names.retain_local(local);
        }
    }

    fn finish(mut self, names: &mut ArtifactNames) -> PathBuf {
        let limit = listing_limit(names.len());
        if self.local.is_none() && limit > self.tried {
            self.try_listing(names, limit);
        }
        self.directory
    }
}

/// All kept maps and snapshots are checked before the first expired one.
enum Track<'a> {
    Validate,
    Keep(&'a mut ArtifactNames, &'a mut ArtifactFilter),
    Expire(
        &'a ArtifactNames,
        &'a mut ArtifactNames,
        &'a mut ArtifactFilter,
    ),
}

impl Track<'_> {
    fn insert(&mut self, name: &str) {
        match self {
            Self::Keep(_, filter) | Self::Expire(_, _, filter) if filter.absent(name) => {}
            Self::Keep(keep, filter) => filter.insert(keep, name),
            Self::Expire(keep, names, filter) if !keep.contains(name) => filter.insert(names, name),
            _ => {}
        }
    }
}

impl Reach {
    fn scope(&mut self, local: &Local, scope: &str, track: &mut Track<'_>) -> Result<()> {
        let mut roots = BTreeSet::new();
        for level in LEVELS {
            let directory = local.directory().join("covalence").join(level).join(scope);
            for (path, package) in children(&directory)? {
                let text = fs::read_to_string(&path).operation("read installed root")?;
                let root: Cid<Bdasl> = text.trim().parse().map_err(|_| {
                    invalid(format!("invalid installed root in {}", path.display()))
                })?;
                roots.insert((package, root));
            }
        }
        for (package, root) in roots {
            // Always validate every key and link. A failed walk aborts the
            // sweep before any of the partial reachability data is used.
            let map = LexiconTree::open(local.nodes(), root);
            if matches!(track, Track::Validate) {
                pool::scan(&map, |_| {}, |_, _| {})?;
            } else {
                // The reachability index outlives the walk, but we never
                // revisit its leaves. Don't retain them alongside it.
                let inputs = self.inputs.entry(package).or_default();
                pool::scan_rows(
                    map.scan(),
                    |input| {
                        inputs.insert(mapping::hash_value(&input));
                    },
                    |name, _| track.insert(name),
                )?;
            }
        }
        Ok(())
    }

    fn snapshot(&mut self, snapshot: &Snapshot, track: &mut Track<'_>) -> Result<()> {
        if !snapshot.mapping.is_file() {
            return Ok(());
        }
        if matches!(track, Track::Validate) {
            mapping::visit_artifacts(&snapshot.mapping, |_| {})?;
            return Ok(());
        }
        // Reachability does not need a per-input list of owned names. A
        // late error still aborts the sweep before using this partial index.
        let inputs = mapping::visit_artifacts(&snapshot.mapping, |name| track.insert(name))?;
        // Keep the checked set itself for the first revision of a package.
        if let Some(existing) = self.inputs.get_mut(&snapshot.package) {
            existing.extend(inputs);
        } else {
            self.inputs.insert(snapshot.package.clone(), inputs);
        }
        self.mappings.insert(snapshot.mapping.clone());
        Ok(())
    }
}

/// The entries of `directory` with their names; none if it is missing.
pub(crate) fn children(directory: &Path) -> Result<Vec<(PathBuf, String)>> {
    let mut children = Vec::new();
    visit_children(directory, |entry, name| children.push((entry.path(), name)))?;
    Ok(children)
}

fn visit_children(directory: &Path, mut visit: impl FnMut(fs::DirEntry, String)) -> Result<()> {
    let list_error = |source| Error::Io {
        operation: format!("list {}", directory.display()),
        source,
    };
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(list_error(source)),
    };
    for entry in entries {
        let entry = entry.map_err(list_error)?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| invalid(format!("non-UTF-8 name in {}", directory.display())))?;
        visit(entry, name);
    }
    Ok(())
}

fn modified(path: &Path) -> Result<SystemTime> {
    path.metadata()
        .and_then(|metadata| metadata.modified())
        .operation(format!("read the age of {}", path.display()))
}

/// The scopes this host used, by name, with when it last did. A scope with
/// installed roots but no use record, from a host that predates the records,
/// gets one now: its clock starts at its first collection.
fn scopes(directory: &Path) -> Result<BTreeMap<String, Scope>> {
    let state = directory.join("covalence");
    let records = state.join("scopes");
    for level in LEVELS {
        for (platform, platform_name) in children(&state.join(level))? {
            for (_, hash) in children(&platform)? {
                let scope = format!("{platform_name}/{hash}");
                if !records.join(&scope).exists() {
                    record_use(directory, &scope, None)?;
                }
            }
        }
    }
    let mut scopes = BTreeMap::new();
    for (platform, platform_name) in children(&records)? {
        for (path, hash) in children(&platform)? {
            let toolchain = fs::read_to_string(&path).operation("read scope record")?;
            let toolchain = Some(toolchain.trim().to_owned()).filter(|t| !t.is_empty());
            scopes.insert(
                format!("{platform_name}/{hash}"),
                Scope {
                    used: modified(&path)?,
                    toolchain,
                },
            );
        }
    }
    Ok(scopes)
}

/// The upstream snapshots this host installed, from their markers.
fn snapshots(directory: &Path) -> Result<Vec<Snapshot>> {
    let mut snapshots = Vec::new();
    for level in LEVELS {
        let markers = directory.join("covalence").join("upstream").join(level);
        for (marker, _) in children(&markers)? {
            let text = fs::read_to_string(&marker).operation("read upstream marker")?;
            let malformed = || invalid(format!("malformed upstream marker {}", marker.display()));
            let [name, revision, scope] = text.lines().collect::<Vec<_>>()[..] else {
                return Err(malformed());
            };
            // The request's scope is `<lean-toolchain>/<upstream repository>`.
            let (toolchain, _) = scope.rsplit_once('/').ok_or_else(malformed)?;
            let package = package_name(name).to_owned();
            mapping::segment_path(&package)?;
            if !mapping::hex(revision, 40) {
                return Err(malformed());
            }
            snapshots.push(Snapshot {
                used: modified(&marker)?,
                mapping: directory
                    .join("revisions")
                    .join(&package)
                    .join(format!("{revision}.jsonl")),
                marker,
                package,
                toolchain: toolchain.to_owned(),
            });
        }
    }
    Ok(snapshots)
}

// Borrow the common single-file and module records from the read buffer.
// Accept only known fields: skipping arbitrary metadata could bypass
// Value's UTF-8 and nesting checks. All other shapes use the full reader.
fn borrowed_names(bytes: &[u8]) -> Option<mapping::Names<'_>> {
    #[derive(Deserialize)]
    #[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
    struct Record<'a, T> {
        data: T,
        #[serde(rename = "service")]
        _service: Option<&'a str>,
        #[serde(rename = "schemaVersion")]
        _schema: Option<&'a str>,
    }

    #[derive(Deserialize)]
    #[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
    struct Module<'a> {
        c: &'a str,
        i: &'a str,
        #[serde(rename = "m")]
        _module: bool,
        #[serde(borrow)]
        o: [&'a str; 3],
        r: &'a str,
        rs: &'a str,
    }

    // Derived structs also accept positional arrays, unlike record.get.
    // A second brace is just a hint to try the module shape. Both readers
    // must consume the entire record and validate every artifact name.
    let rest = bytes.strip_prefix(b"{")?;
    let mut names = mapping::Names::default();
    if rest.contains(&b'{') {
        let module = serde_json::from_slice::<Record<Module>>(bytes).ok()?.data;
        let [olean, server, private] = module.o;
        let files = [
            module.c, module.i, olean, server, private, module.r, module.rs,
        ];
        for (index, file) in files.iter().enumerate() {
            names.file(file).ok()?;
            // Value's traversal order can depend on preserve_order.
            // Leave the first-alias decision to that reader on any tie.
            if files[..index].iter().any(|prev| prev[..16] == file[..16]) {
                return None;
            }
        }
    } else if rest.contains(&b'[') {
        return None;
    } else if rest.contains(&b'.') {
        let file = serde_json::from_slice::<Record<&str>>(bytes).ok()?.data;
        names.file(file).ok()?;
    } else {
        // A numeric hash needs an owned .art name but not a JSON tree.
        // Extensionless filenames still go through the full reader.
        let hash = serde_json::from_slice::<Record<serde_json::Number>>(bytes)
            .ok()?
            .data;
        names.number(&hash).ok()?;
    }
    Some(names)
}

/// The artifact names an output record names.
fn record_names<'a>(bytes: &'a [u8], path: &Path) -> Result<impl Iterator<Item = Cow<'a, str>>> {
    let (borrowed, owned) = if let Some(names) = borrowed_names(bytes) {
        (names, Vec::new())
    } else {
        let record: Value = json(bytes)?;
        let data = record
            .get("data")
            .ok_or_else(|| invalid(format!("Lake output record {} has no data", path.display())))?;
        (mapping::Names::default(), mapping::names(data)?)
    };
    Ok(borrowed
        .into_files()
        .chain(owned.into_iter().map(Cow::Owned)))
}

/// Include any additional artifacts from the on-disk record before unlinking it.
fn remove_record(path: &Path, expire: &mut Track<'_>) -> Result<bool> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(source) => {
            return Err(Error::Io {
                operation: format!("read {}", path.display()),
                source,
            });
        }
    };
    for name in record_names(&bytes, path)? {
        expire.insert(&name);
    }
    Ok(remove(path)?.is_some())
}

/// Protect artifacts named by any remaining record, including local builds.
/// Even with no candidates, check every record before finishing the sweep.
fn exclude_live(outputs: &Path, candidates: &mut ArtifactNames) -> Result<()> {
    // Two readers overlap small file opens without multiplying contention
    // in the same directory. Keep small packages on the calling thread.
    const PARALLEL_RECORDS: usize = 1024;
    let candidates = Mutex::new(candidates);
    let check = |package: &Path, records: &str| -> Result<()> {
        let mut path = package.to_owned();
        let mut protecting = true;
        let mut bytes = Vec::with_capacity(4096);
        for name in records.split_terminator('\0') {
            path.push(name);
            // Reuse the buffer without asking for each file's size. Take
            // uses the generic read loop; its limit exceeds Vec's maximum
            // length, so we still read through EOF, including trailing junk.
            bytes.clear();
            File::open(&path)
                .and_then(|file| file.take(u64::MAX).read_to_end(&mut bytes))
                .operation("read Lake output record")?;
            {
                let names = record_names(&bytes, &path)?;
                // The set can only shrink. Once empty, keep validating every
                // record but stop taking the shared lock for each file.
                if protecting {
                    let mut candidates = candidates.lock().unwrap();
                    for name in names {
                        candidates.remove(&name);
                    }
                    protecting = !candidates.is_empty();
                }
            }
            path.pop();
            // Don't pin an unusually large record for the rest of the scan.
            if bytes.capacity() > 64 * 1024 {
                bytes = Vec::with_capacity(4096);
            }
        }
        Ok(())
    };
    for (package, _) in children(outputs)? {
        // Finish listing before opening any record: a late directory error
        // takes precedence. Store only the basenames, in directory order.
        // A filename cannot contain NUL, even for nonstandard record names.
        let mut records = String::new();
        let mut count = 0;
        visit_children(&package, |_, name| {
            records.push_str(&name);
            records.push('\0');
            count += 1;
        })?;
        if count < PARALLEL_RECORDS {
            check(&package, &records)?;
            continue;
        }
        // Split after a complete name. Both runs must pass before any
        // artifact is removed, and the first run's errors take precedence.
        let middle = records
            .split_inclusive('\0')
            .take(count / 2)
            .map(str::len)
            .sum();
        let (first, second) = records.split_at(middle);
        for result in
            crate::storage::parallel_with(2, &[first, second], |_, run| Ok(check(&package, run)))?
        {
            result?;
        }
    }
    Ok(())
}

/// Delete `path`, if it is there; its size, if it was.
fn remove(path: &Path) -> Result<Option<u64>> {
    let size = match path.symlink_metadata() {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(Error::Io {
                operation: format!("read {}", path.display()),
                source,
            });
        }
    };
    match fs::remove_file(path) {
        Ok(()) => Ok(Some(size)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(Error::Io {
            operation: format!("delete {}", path.display()),
            source,
        }),
    }
}

fn remove_dir(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(Error::Io {
            operation: format!("delete {}", path.display()),
            source: error,
        }),
        _ => Ok(()),
    }
}

/// Collect the scopes last used before `cutoff`; `None` while another
/// command holds the cache.
fn sweep(directory: &Path, cutoff: SystemTime) -> Result<Option<Report>> {
    let lock = lock_file(directory)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(None),
        Err(TryLockError::Error(source)) => {
            return Err(Error::Io {
                operation: "lock the Lake cache".into(),
                source,
            });
        }
    }
    let started = Instant::now();
    let local = Local::at(directory.to_owned())?;
    let state = directory.join("covalence");
    let scopes = scopes(directory)?;
    let newest = scopes
        .iter()
        .max_by_key(|(_, scope)| scope.used)
        .map(|(name, _)| name.clone());
    let recent =
        |name: &String, scope: &Scope| scope.used >= cutoff || Some(name) == newest.as_ref();
    let toolchains = scopes
        .iter()
        .filter(|(name, scope)| recent(name, scope))
        .filter_map(|(_, scope)| scope.toolchain.clone())
        .collect::<BTreeSet<_>>();
    let (kept, deleted): (BTreeMap<_, _>, BTreeMap<_, _>) =
        scopes.into_iter().partition(|(name, scope)| {
            recent(name, scope)
                || scope
                    .toolchain
                    .as_ref()
                    .is_some_and(|toolchain| toolchains.contains(toolchain))
        });
    // A kept scope whose toolchain is unknown may use any snapshot.
    let unknown = kept.values().any(|scope| scope.toolchain.is_none());
    let (kept_snapshots, dead_snapshots): (Vec<_>, Vec<_>) =
        snapshots(directory)?.into_iter().partition(|snapshot| {
            unknown || snapshot.used >= cutoff || toolchains.contains(&snapshot.toolchain)
        });

    // Kept Lean archives of toolchains no kept scope uses.
    if !unknown {
        let wanted = toolchains
            .iter()
            .filter_map(|toolchain| crate::toolchain::elan_directory(toolchain))
            .collect::<BTreeSet<_>>();
        for (path, name) in children(&crate::toolchain::archives(directory))? {
            if !wanted.contains(&name) {
                remove_dir(&path)?;
            }
        }
    }

    // Low disk can trigger a sweep even when nothing has aged out. In
    // that case check the kept maps but don't index their contents.
    let mut protected = ArtifactNames::default();
    let artifacts = directory.join("artifacts");
    let evict = !deleted.is_empty() || !dead_snapshots.is_empty();
    let mut filter = ArtifactFilter::new(artifacts, evict);
    let mut track = if evict {
        Track::Keep(&mut protected, &mut filter)
    } else {
        Track::Validate
    };
    let mut keep = Reach::default();
    for scope in kept.keys() {
        keep.scope(&local, scope, &mut track)?;
    }
    for snapshot in &kept_snapshots {
        keep.snapshot(snapshot, &mut track)?;
    }
    let mut lose = Reach::default();
    let mut candidates = ArtifactNames::default();
    let mut expire = Track::Expire(&protected, &mut candidates, &mut filter);
    for scope in deleted.keys() {
        lose.scope(&local, scope, &mut expire)?;
    }
    for snapshot in &dead_snapshots {
        lose.snapshot(snapshot, &mut expire)?;
    }

    // Records first, so an artifact goes only when no record names it.
    let outputs = directory.join("outputs");
    let mut records = 0;
    // Fixed-width lowercase hex sorts in numeric order. Sort only the
    // expired inputs, one package at a time, before its first deletion.
    let mut filename = String::new();
    let empty = HashSet::new();
    for (package, inputs) in lose.inputs {
        let kept = keep.inputs.get(&package).unwrap_or(&empty);
        let mut path = outputs.join(package);
        let mut expired: Vec<_> = inputs.difference(kept).copied().collect();
        if expired.len() > LOCAL_LIMIT
            && let Some(local) = local_hashes(&path, listing_limit(expired.len()))
        {
            expired.retain(|hash| local.contains(hash));
        }
        expired.sort_unstable();
        for input in expired {
            filename.clear();
            write!(filename, "{input:016x}.json").expect("write to String");
            path.push(&filename);
            if remove_record(&path, &mut expire)? {
                records += 1;
            }
            path.pop();
        }
    }
    drop((keep.inputs, protected));
    exclude_live(&outputs, &mut candidates)?;
    let (artifacts, bytes) = candidates.remove_files(filter)?;
    for snapshot in &dead_snapshots {
        if !keep.mappings.contains(&snapshot.mapping) {
            remove(&snapshot.mapping)?;
        }
        remove(&snapshot.marker)?;
    }
    for scope in deleted.keys() {
        for level in LEVELS {
            remove_dir(&state.join(level).join(scope))?;
        }
        remove_dir(&state.join("seeded").join(scope))?;
        remove(&state.join("scopes").join(scope))?;
    }
    Ok(Some(Report {
        kept: kept.into_keys().collect(),
        deleted: deleted.into_keys().collect(),
        snapshots: dead_snapshots.len(),
        records,
        artifacts,
        bytes,
        seconds: started.elapsed().as_secs_f64(),
    }))
}

#[cfg(test)]
mod tests {
    use std::fs::FileTimes;

    use covalence_lib_cid::Sha256;

    use super::*;
    use crate::{local::Installed, pool::Entry};

    const OLD: &str =
        "linux-x86_64/1111111111111111111111111111111111111111111111111111111111111111";
    const NEW: &str =
        "linux-x86_64/2222222222222222222222222222222222222222222222222222222222222222";
    const DAY: Duration = Duration::from_secs(86_400);

    struct Cache {
        _directory: tempfile::TempDir,
        path: PathBuf,
        local: Local,
    }

    impl Cache {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().to_owned();
            let local = Local::at(path.clone()).unwrap();
            Self {
                _directory: directory,
                path,
                local,
            }
        }

        fn age(&self, path: impl AsRef<Path>, days: u32) {
            let time = SystemTime::now() - DAY * days;
            File::options()
                .write(true)
                .open(self.path.join(path))
                .unwrap()
                .set_times(FileTimes::new().set_modified(time))
                .unwrap();
        }

        /// A scope used `days` ago whose map gives `package` the record
        /// `input`, naming `artifacts`, all written to the cache.
        fn scope(&self, scope: &str, toolchain: &str, days: u32, inputs: &[(&str, &[&str])]) {
            record_use(&self.path, scope, Some(toolchain)).unwrap();
            self.age(format!("covalence/scopes/{scope}"), days);
            let mut entries = BTreeMap::new();
            for (input, artifacts) in inputs {
                entries.insert(input.to_string(), self.record("pkg", input, artifacts));
            }
            let root = pool::build(self.local.nodes(), &entries).unwrap().root();
            for level in [Installed::Mappings, Installed::Artifacts] {
                self.local.set_installed(level, scope, "pkg", root).unwrap();
            }
            for level in LEVELS {
                self.age(format!("covalence/{level}/{scope}/pkg"), days);
            }
        }

        /// The output record of `input` and its artifacts, as an entry.
        fn record(&self, package: &str, input: &str, artifacts: &[&str]) -> Entry {
            let descriptor = serde_json::json!({ "o": artifacts }).to_string();
            let records = self.path.join("outputs").join(package);
            fs::create_dir_all(&records).unwrap();
            fs::write(
                records.join(format!("{input}.json")),
                format!("{{\"service\": null, \"schemaVersion\": \"2026-02-25\", \"data\": {descriptor}}}"),
            )
            .unwrap();
            for artifact in artifacts {
                fs::create_dir_all(self.path.join("artifacts")).unwrap();
                fs::write(self.path.join("artifacts").join(artifact), artifact).unwrap();
            }
            Entry {
                output: descriptor,
                artifacts: artifacts
                    .iter()
                    .map(|name| (name.to_string(), Sha256::of(name.as_bytes())))
                    .collect(),
            }
        }

        /// An upstream snapshot of `package` for `toolchain`, installed
        /// `days` ago, mapping `input` to `artifact`.
        fn snapshot(&self, package: &str, toolchain: &str, days: u32, input: &str, artifact: &str) {
            let revision = format!("{:0>40}", days);
            let request = [package, &revision, &format!("{toolchain}/upstream")];
            self.local
                .set_upstream_installed(Installed::Artifacts, &request)
                .unwrap();
            let markers = self.path.join("covalence/upstream/installed");
            for (marker, _) in children(&markers).unwrap() {
                if fs::read_to_string(&marker).unwrap().contains(&revision) {
                    self.age(&marker, days);
                }
            }
            let mappings = self.path.join("revisions").join(package);
            fs::create_dir_all(&mappings).unwrap();
            fs::write(
                mappings.join(format!("{revision}.jsonl")),
                format!("\"{}\"\n[\"{input}\",\"{artifact}\"]\n", mapping::SCHEMA),
            )
            .unwrap();
            self.record(package, input, &[artifact]);
        }

        fn has(&self, path: &str) -> bool {
            self.path.join(path).exists()
        }
    }

    const OLD_TOOLCHAIN: &str = "leanprover/lean4:v4.1.0";
    const NEW_TOOLCHAIN: &str = "leanprover/lean4:v4.2.0";

    fn cutoff() -> SystemTime {
        SystemTime::now() - DAY * 14
    }

    #[test]
    fn collects_only_what_stale_scopes_alone_reach() {
        let cache = Cache::new();
        cache.scope(
            OLD,
            OLD_TOOLCHAIN,
            30,
            &[
                (
                    "000000000000000a",
                    &["000000000000000a.olean", "00000000000000ff.c"],
                ),
                ("000000000000000b", &["000000000000000b.olean"]),
            ],
        );
        cache.scope(
            NEW,
            NEW_TOOLCHAIN,
            1,
            // Shares an artifact with the old scope.
            &[(
                "000000000000000c",
                &["000000000000000c.olean", "00000000000000ff.c"],
            )],
        );
        for scope in [OLD, NEW] {
            let dir = cache.path.join("covalence/seeded").join(scope);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("workspace"), []).unwrap();
        }
        // A local build's record, in no map.
        cache.record("pkg", "000000000000000d", &["000000000000000d.olean"]);
        cache.snapshot(
            "mathlib",
            OLD_TOOLCHAIN,
            30,
            "00000000000000e1",
            "00000000000000e1.ltar",
        );
        cache.snapshot(
            "mathlib",
            NEW_TOOLCHAIN,
            20,
            "00000000000000e2",
            "00000000000000e2.ltar",
        );

        let report = sweep(&cache.path, cutoff()).unwrap().unwrap();

        assert_eq!(report.kept, [NEW]);
        assert_eq!(report.deleted, [OLD]);
        assert_eq!(
            (report.snapshots, report.records, report.artifacts),
            (1, 3, 3)
        );
        for gone in [
            "outputs/pkg/000000000000000a.json",
            "outputs/pkg/000000000000000b.json",
            "outputs/mathlib/00000000000000e1.json",
            "artifacts/000000000000000a.olean",
            "artifacts/000000000000000b.olean",
            "artifacts/00000000000000e1.ltar",
            &format!("covalence/mapped/{OLD}"),
            &format!("covalence/seeded/{OLD}"),
            &format!("covalence/installed/{OLD}"),
            &format!("covalence/scopes/{OLD}"),
            &format!("revisions/mathlib/{:0>40}.jsonl", 30),
        ] {
            assert!(!cache.has(gone), "{gone} remains");
        }
        for kept in [
            "outputs/pkg/000000000000000c.json",
            "outputs/pkg/000000000000000d.json",
            "outputs/mathlib/00000000000000e2.json",
            "artifacts/000000000000000c.olean",
            "artifacts/000000000000000d.olean",
            "artifacts/00000000000000ff.c",
            "artifacts/00000000000000e2.ltar",
            &format!("covalence/installed/{NEW}/pkg"),
            &format!("covalence/seeded/{NEW}/workspace"),
            &format!("covalence/scopes/{NEW}"),
            &format!("revisions/mathlib/{:0>40}.jsonl", 20),
        ] {
            assert!(cache.has(kept), "{kept} is gone");
        }
        assert!(
            cache
                .local
                .installed(Installed::Mappings, NEW, "pkg")
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn kept_maps_and_local_records_independently_protect_artifacts() {
        let cache = Cache::new();
        let local = "0000000000000001.art";
        let mapped = "0000000000000002.olean";
        let stale = "0000000000000003.ir";
        cache.scope(
            OLD,
            OLD_TOOLCHAIN,
            30,
            &[("000000000000000a", &[local, mapped, stale])],
        );
        cache.scope(NEW, NEW_TOOLCHAIN, 1, &[("000000000000000b", &[mapped])]);
        let outputs = cache.path.join("outputs/pkg");
        fs::remove_file(outputs.join("000000000000000b.json")).unwrap();
        fs::write(outputs.join("000000000000000c.json"), br#"{"data":[1,1]}"#).unwrap();

        let report = sweep(&cache.path, cutoff()).unwrap().unwrap();
        assert_eq!(
            (report.records, report.artifacts, report.bytes),
            (1, 1, stale.len() as u64)
        );
        assert!(!cache.path.join("artifacts").join(stale).exists());
        for name in [local, mapped] {
            assert_eq!(
                fs::read(cache.path.join("artifacts").join(name)).unwrap(),
                name.as_bytes()
            );
        }
    }

    #[test]
    fn protection_uses_full_filenames_across_maps_snapshots_and_deleted_records() {
        let cache = Cache::new();
        let bare = "0000000000000001";
        let mapped = "0000000000000001.olean.private";
        let snapshot = "0000000000000002.custom-A_b";
        cache.scope(NEW, NEW_TOOLCHAIN, 1, &[("000000000000000a", &[mapped])]);
        cache.snapshot("dep", NEW_TOOLCHAIN, 1, "000000000000000b", snapshot);
        // Neither kept reference has an output record to rescue its file.
        fs::remove_dir_all(cache.path.join("outputs")).unwrap();
        cache.scope(OLD, OLD_TOOLCHAIN, 30, &[("000000000000000c", &[bare])]);
        cache.snapshot("dep", OLD_TOOLCHAIN, 30, "000000000000000d", mapped);
        // A deleted record can add a name absent from the expired map.
        cache.record("pkg", "000000000000000c", &[snapshot]);

        let report = sweep(&cache.path, cutoff()).unwrap().unwrap();
        assert_eq!((report.records, report.artifacts, report.bytes), (2, 1, 16));
        assert!(!cache.path.join("artifacts").join(bare).exists());
        for name in [mapped, snapshot] {
            assert_eq!(
                fs::read(cache.path.join("artifacts").join(name)).unwrap(),
                name.as_bytes()
            );
        }
    }

    #[test]
    fn protection_keeps_exact_names_across_many_suffixes() {
        let mut protected = ArtifactNames::default();
        for i in 0..80 {
            protected.insert(&format!("ffffffffffffffff.ext{i}"));
        }
        for i in 0..80 {
            let name = format!("0000000000000000.ext{i}");
            assert!(protected.contains(&format!("ffffffffffffffff.ext{i}")));
            assert!(!protected.contains(&name));
            protected.insert(&name);
            assert!(protected.contains(&name));
            assert!(!protected.contains(&format!("0000000000000000.Ext{i}")));
        }
    }

    #[test]
    fn duplicate_at_end_of_expired_snapshot_does_not_authorize_deletion() {
        let cache = Cache::new();
        cache.scope(NEW, NEW_TOOLCHAIN, 1, &[]);
        let input = "000000000000000a";
        let artifact = "0000000000000001.ir";
        cache.snapshot("dep", OLD_TOOLCHAIN, 30, input, artifact);
        let path = cache.path.join(format!("revisions/dep/{:040}.jsonl", 30));
        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str(&format!("[\"{input}\",false]\n"));
        fs::write(&path, &text).unwrap();
        let error = sweep(&cache.path, cutoff()).unwrap_err();
        assert_eq!(error.to_string(), "invalid or duplicate Lake input mapping");
        assert_eq!(fs::read_to_string(path).unwrap(), text);
        assert!(cache.has(&format!("outputs/dep/{input}.json")));
        assert!(cache.has(&format!("artifacts/{artifact}")));
    }

    #[test]
    fn sparse_snapshot_removes_record_only_links_and_keeps_live_aliases() {
        let cache = Cache::new();
        let input = "ffffffffffffffff";
        let dead = "0000000000000001.ir";
        let live = "0000000000000001.c";
        cache.snapshot("dep", OLD_TOOLCHAIN, 30, input, dead);
        cache.record("local", input, &[live]);
        // Only the on-disk expired record names `dead`. Its input sorts
        // after thousands of absent records, one naming the live alias.
        let mut text = format!("\"{}\"\n", mapping::SCHEMA);
        for i in 0..LOCAL_LIMIT {
            writeln!(text, r#"["{i:016x}","{i:016x}.c"]"#).unwrap();
        }
        writeln!(text, r#"["{input}",null]"#).unwrap();
        let path = cache.path.join(format!("revisions/dep/{:040}.jsonl", 30));
        fs::write(path, text).unwrap();
        let report = sweep(&cache.path, cutoff()).unwrap().unwrap();
        assert_eq!((report.records, report.artifacts, report.bytes), (1, 1, 19));
        assert!(cache.has(&format!("artifacts/{live}")));
        assert!(!cache.has(&format!("artifacts/{dead}")));
    }

    #[test]
    fn a_partial_listing_never_rules_out_a_hash() {
        let cache = Cache::new();
        let files = cache.path.join("artifacts");
        fs::create_dir_all(&files).unwrap();
        fs::write(files.join("FFFFFFFFFFFFFFFF.ir"), []).unwrap();
        assert_eq!(
            local_hashes(&files, LOCAL_LIMIT).unwrap(),
            HashSet::from([u64::MAX])
        );
        for i in 0..LOCAL_LIMIT {
            fs::write(files.join(format!("{i:016x}")), []).unwrap();
        }
        assert!(local_hashes(&files, LOCAL_LIMIT).is_none());
    }

    #[test]
    fn a_listing_during_the_walk_preserves_protection_and_late_record_links() {
        let cache = Cache::new();
        let input = "ffffffffffffffff";
        let kept = "0000000000000000.ir";
        let expired = "0000000000000000.c";
        let late = "ffffffffffffffff.olean";
        cache.snapshot("dep", NEW_TOOLCHAIN, 1, "0000000000000000", kept);
        cache.snapshot("dep", OLD_TOOLCHAIN, 30, input, expired);
        // No local record can rescue the kept artifact. The expired record
        // adds a file that isn't in either mapping, after the second listing.
        fs::remove_file(cache.path.join("outputs/dep/0000000000000000.json")).unwrap();
        cache.record("dep", input, &[kept, late]);
        let dir = cache.path.join("artifacts");
        for i in 0..LOCAL_LIMIT {
            fs::write(dir.join(format!("{i:016x}.unrelated")), []).unwrap();
        }
        let mut text = format!("\"{}\"\n", mapping::SCHEMA);
        writeln!(text, r#"["{input}","{expired}"]"#).unwrap();
        for i in 1..=16 * LOCAL_LIMIT {
            writeln!(text, r#"["{i:016x}","{i:016x}.c"]"#).unwrap();
        }
        fs::write(
            cache.path.join(format!("revisions/dep/{:040}.jsonl", 30)),
            text,
        )
        .unwrap();
        let report = sweep(&cache.path, cutoff()).unwrap().unwrap();
        assert_eq!((report.records, report.artifacts), (1, 2));
        assert!(dir.join(kept).exists());
        assert!(dir.join("0000000000000000.unrelated").exists());
        assert!(!dir.join(expired).exists());
        assert!(!dir.join(late).exists());
    }

    #[test]
    fn repeated_references_do_not_grow_the_listing_budget() {
        let cache = Cache::new();
        let dir = cache.path.join("artifacts");
        fs::create_dir_all(&dir).unwrap();
        for i in 0..=LOCAL_LIMIT {
            fs::write(dir.join(format!("{i:016x}.ir")), []).unwrap();
        }
        let mut filter = ArtifactFilter::new(dir, true);
        let mut protected = ArtifactNames::default();
        let mut track = Track::Keep(&mut protected, &mut filter);
        for _ in 0..16 * LOCAL_LIMIT {
            track.insert("0000000000000000.ir");
        }
        assert_eq!(filter.indexed, 1);
        assert_eq!(filter.tried, LOCAL_LIMIT);
        assert!(filter.local.is_none());
    }

    #[test]
    fn wider_listing_keeps_grouped_and_overflow_candidates_in_order() {
        let cache = Cache::new();
        let dir = cache.path.join("artifacts");
        fs::create_dir_all(&dir).unwrap();
        let mut names = ArtifactNames::default();
        for i in 0..5 * LOCAL_LIMIT {
            names.insert(&format!("{i:016x}.ir"));
        }
        for i in 0..LOCAL_LIMIT {
            fs::write(dir.join(format!("{i:016x}.other")), []).unwrap();
        }
        // The initial listing would overflow, but the candidate budget
        // covers this directory. Exercise both sides of the suffix cap.
        for i in 0..40 {
            names.insert(&format!("0000000000000001.ext{i}"));
        }
        let first = dir.join("0000000000000000.ir");
        let overflow = dir.join("0000000000000001.ext39");
        let bad = dir.join("0000000000000002.ir");
        let last = dir.join("0000000000000003.ir");
        for path in [&first, &overflow, &last] {
            fs::write(path, []).unwrap();
        }
        fs::create_dir(&bad).unwrap();
        let error = names
            .remove_files(ArtifactFilter::new(dir.clone(), true))
            .unwrap_err();
        assert!(
            matches!(error, Error::Io { operation, .. } if operation == format!("delete {}", bad.display()))
        );
        assert!(!first.exists());
        assert!(!overflow.exists());
        assert!(last.is_file());
        assert!(dir.join("0000000000000001.other").is_file());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wider_listing_preserves_long_name_errors_in_both_indexes() {
        for extensions in [0, 32] {
            let cache = Cache::new();
            let mut names = ArtifactNames::default();
            for i in 0..5 * LOCAL_LIMIT {
                names.insert(&format!("{i:016x}.ir"));
            }
            for i in 0..extensions {
                names.insert(&format!("0000000000000000.ext{i}"));
            }
            let long = format!("ffffffffffffffff.{}", "x".repeat(256));
            names.insert(&long);
            let dir = cache.path.join("artifacts");
            fs::create_dir_all(&dir).unwrap();
            let error = names
                .remove_files(ArtifactFilter::new(dir, false))
                .unwrap_err();
            assert!(matches!(error, Error::Io { operation, .. } if operation.ends_with(&long)));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn empty_artifacts_does_not_hide_overlong_name_errors() {
        let cache = Cache::new();
        let input = "0000000000000001";
        let artifact = "0000000000000001.ir";
        cache.snapshot("dep", OLD_TOOLCHAIN, 30, input, artifact);
        fs::remove_file(cache.path.join("artifacts").join(artifact)).unwrap();
        let long = format!("{input}.{}", "x".repeat(256));
        let path = cache.path.join(format!("revisions/dep/{:040}.jsonl", 30));
        fs::write(
            &path,
            format!("\"{}\"\n[\"{input}\",\"{long}\"]\n", mapping::SCHEMA),
        )
        .unwrap();
        let error = sweep(&cache.path, cutoff()).unwrap_err();
        assert!(matches!(error, Error::Io { operation, .. } if operation.ends_with(&long)));
        assert!(path.is_file());
    }

    #[test]
    fn expired_records_stop_in_input_order_and_skip_hashes_kept_by_snapshots() {
        let cache = Cache::new();
        let first = "0000000000000000";
        let kept = "000000000000000f";
        let bad = "8000000000000000";
        let last = "ffffffffffffffff";
        cache.scope(
            OLD,
            OLD_TOOLCHAIN,
            30,
            &[(last, &[]), (bad, &[]), (kept, &[]), (first, &[])],
        );
        cache.scope(NEW, NEW_TOOLCHAIN, 1, &[]);
        cache.snapshot("pkg", NEW_TOOLCHAIN, 1, kept, "0000000000000001.ir");
        let record = |input: &str| cache.path.join(format!("outputs/pkg/{input}.json"));
        fs::write(record(bad), "{}").unwrap();
        let error = sweep(&cache.path, cutoff()).unwrap_err();
        assert!(error.to_string().contains(bad));
        assert!(!record(first).exists());
        for input in [kept, bad, last] {
            assert!(record(input).exists());
        }
    }

    #[test]
    fn invalid_late_link_aborts_eviction_before_removing_records() {
        let cache = Cache::new();
        let shared = "0000000000000001.ir";
        cache.scope(NEW, NEW_TOOLCHAIN, 1, &[("000000000000000a", &[shared])]);
        cache.scope(
            OLD,
            OLD_TOOLCHAIN,
            30,
            &[
                ("000000000000000b", &["0000000000000002.ir"]),
                ("000000000000000c", &[shared, "invalid"]),
            ],
        );
        let error = sweep(&cache.path, cutoff()).unwrap_err();
        assert_eq!(error.to_string(), "malformed revision map entry");
        assert!(cache.has("outputs/pkg/000000000000000b.json"));
        assert!(cache.has("artifacts/0000000000000002.ir"));
        assert!(cache.has(&format!("covalence/scopes/{OLD}")));
    }

    #[test]
    fn artifact_unlinks_stop_at_the_first_error_in_filename_order() {
        let cache = Cache::new();
        let first = "0000000000000001.ir";
        let bad = "0000000000000002.ir";
        let last = "0000000000000003.ir";
        cache.scope(NEW, NEW_TOOLCHAIN, 1, &[]);
        cache.scope(
            OLD,
            OLD_TOOLCHAIN,
            30,
            &[("000000000000000a", &[last, bad, first])],
        );
        let files = cache.path.join("artifacts");
        fs::remove_file(files.join(bad)).unwrap();
        fs::create_dir(files.join(bad)).unwrap();

        let error = sweep(&cache.path, cutoff()).unwrap_err();
        assert!(
            matches!(error, Error::Io { operation, .. } if operation == format!("delete {}", files.join(bad).display()))
        );
        assert!(!files.join(first).exists());
        assert!(files.join(last).is_file());
        assert!(cache.has(&format!("covalence/scopes/{OLD}")));
    }

    #[test]
    fn eviction_orders_aliases_and_protects_live_names_across_the_group_limit() {
        let cache = Cache::new();
        let mut names = vec!["00000000000000ff".to_owned()];
        names.extend((0..64).map(|i| format!("00000000000000ff.ext{i:02}")));
        // This later hash uses a grouped suffix, but must follow every
        // overflow suffix of the earlier hash.
        names.push("0000000000000100.ext00".to_owned());
        let files: Vec<_> = names.iter().map(String::as_str).collect();
        cache.scope(NEW, NEW_TOOLCHAIN, 1, &[]);
        cache.scope(OLD, OLD_TOOLCHAIN, 30, &[("000000000000000a", &files)]);
        for i in [1, 40] {
            cache.record("local", &format!("{i:016x}"), &[files[i]]);
        }
        let dir = cache.path.join("artifacts");
        let bad = dir.join(files[50]);
        fs::remove_file(&bad).unwrap();
        fs::create_dir(&bad).unwrap();
        let error = sweep(&cache.path, cutoff()).unwrap_err();
        assert!(
            matches!(error, Error::Io { operation, .. } if operation == format!("delete {}", bad.display()))
        );
        for (i, name) in files.iter().enumerate() {
            assert_eq!(
                dir.join(name).exists(),
                i >= 50 || i == 1 || i == 40,
                "{name}"
            );
        }
    }

    #[test]
    fn no_eviction_still_checks_map_links_and_snapshot_descriptors() {
        let cache = Cache::new();
        cache.scope(NEW, NEW_TOOLCHAIN, 1, &[]);
        let bad = BTreeMap::from([(
            "000000000000000a".to_owned(),
            Entry {
                output: "null".to_owned(),
                artifacts: BTreeMap::from([
                    ("0000000000000001.ir".to_owned(), Sha256::of(b"good")),
                    ("bad/name".to_owned(), Sha256::of(b"bad")),
                ]),
            },
        )]);
        let root = pool::build(cache.local.nodes(), &bad).unwrap().root();
        cache
            .local
            .set_installed(Installed::Artifacts, NEW, "pkg", root)
            .unwrap();
        let error = sweep(&cache.path, cutoff()).unwrap_err();
        assert_eq!(error.to_string(), "malformed revision map entry");

        cache.scope(NEW, NEW_TOOLCHAIN, 1, &[]);
        cache.snapshot(
            "dep",
            NEW_TOOLCHAIN,
            1,
            "000000000000000b",
            "000000000000000b.ir",
        );
        let mapping = cache.path.join(format!("revisions/dep/{:0>40}.jsonl", 1));
        fs::write(
            mapping,
            format!(
                "\"{}\"\n[\"000000000000000b\",\"../bad\"]\n",
                mapping::SCHEMA
            ),
        )
        .unwrap();
        let error = sweep(&cache.path, cutoff()).unwrap_err();
        assert_eq!(error.to_string(), "invalid artifact filename");
    }

    #[test]
    fn borrowed_records_match_value_order_and_leave_aliases_to_the_full_reader() {
        let module = r#"{"service":null,"schemaVersion":"2026-02-25","data":{
            "rs":"0000000000000007.ir.sig","r":"0000000000000006.ir",
            "o":["0000000000000001.olean","0000000000000002.olean.server",
                 "0000000000000003.olean.private"],"m":true,
            "i":"0000000000000005.ilean","c":"0000000000000004.c"}}"#;
        let check = |text: &str, fast: bool| {
            let bytes = text.as_bytes();
            let record: Value = json(bytes).unwrap();
            let expected = mapping::names(&record["data"]).unwrap();
            let names = record_names(bytes, Path::new("record"))
                .unwrap()
                .collect::<Vec<_>>();
            assert_eq!(names, expected);
            assert!(
                names
                    .iter()
                    .all(|name| matches!(name, Cow::Borrowed(_)) == fast)
            );
        };
        check(module, true);
        check(r#"{"data":"0123456789abcdef.ltar"}"#, true);
        check(r#"{"data":18446744073709551615}"#, false);
        check(r#"{"data":"0123456789abcdef"}"#, false);
        // `rs` precedes `c` on the wire but follows it in a sorted map.
        check(&module.replace("7.ir.sig", "4.ir.sig"), false);
        check(
            &module.replace("\"m\":true", "\"m\":true,\"extra\":8"),
            false,
        );
        check(
            r#"{"data":"../overwritten","data":"0123456789abcdef.c"}"#,
            false,
        );
        check(r#"{"data":"0123456789abcde\u0066.c"}"#, false);
    }

    #[test]
    fn malformed_record_or_metadata_still_blocks_artifact_eviction() {
        let cache = Cache::new();
        let name = "0000000000000001.c";
        cache.snapshot("dep", "old", 40, "000000000000000b", name);
        let file = cache.path.join("outputs/local/record");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let artifact = cache.path.join("artifacts").join(name);
        for bytes in [
            br#"["0000000000000002.c"]"#.as_slice(),
            br#"{"data":"0000000000000002.c"}{}"#,
            br#"{"data":"0000000000000002.c","other":"\ud800"}"#,
            br#"{"data":"0000000000000002.c","data":"../bad"}"#,
            br#"{"data":"0000000000000002.c","service":1e999}"#,
            br#"{"data":18446744073709551616}"#,
            br#"{"data":-1}"#,
            b"{\"data\":\"0000000000000002.c\",\"schemaVersion\":\"\xff\"}",
        ] {
            fs::write(&file, bytes).unwrap();
            assert!(sweep(&cache.path, cutoff()).is_err());
            assert!(artifact.exists());
        }
        fs::write(file, r#"{"data":"0000000000000002.c"}"#).unwrap();
        assert_eq!(sweep(&cache.path, cutoff()).unwrap().unwrap().artifacts, 1);
        assert!(!artifact.exists());
    }

    #[test]
    fn parallel_records_protect_names_and_reject_trailing_data_even_without_candidates() {
        let cache = Cache::new();
        let outputs = cache.path.join("outputs");
        let package = outputs.join("pkg");
        fs::create_dir_all(&package).unwrap();
        for i in 0..1024 {
            fs::write(
                package.join(format!("{i:016x}.json")),
                format!(r#"{{"data":"{i:016x}.ir"}}"#),
            )
            .unwrap();
        }
        let mut candidates = ArtifactNames::default();
        for i in 0..1024 {
            candidates.insert(&format!("{i:016x}.ir"));
        }
        exclude_live(&outputs, &mut candidates).unwrap();
        assert!(candidates.is_empty());

        let mut record = br#"{"data":null}"#.to_vec();
        record.resize(128 * 1024, b' ');
        record.push(b'!');
        fs::write(package.join("0000000000000000.json"), record).unwrap();
        assert!(matches!(
            exclude_live(&outputs, &mut candidates),
            Err(Error::Json { .. })
        ));
    }

    #[test]
    fn surviving_records_use_complete_names_and_report_errors_in_listing_order() {
        let cache = Cache::new();
        let outputs = cache.path.join("outputs");
        let package = outputs.join("pkg");
        fs::create_dir_all(&package).unwrap();
        // Include an odd final record and nonstandard filenames in both runs.
        let mut candidates = ArtifactNames::default();
        for i in 0..1025 {
            let name = format!("{i:016x}.ir");
            let path = package.join(format!("trace {i}\nα.{}", "x".repeat(i % 17)));
            fs::write(path, format!(r#"{{"data":"{name}"}}"#)).unwrap();
            candidates.insert(&name);
        }
        exclude_live(&outputs, &mut candidates).unwrap();
        assert!(candidates.is_empty());

        // Overwrite in place so the directory order stays unchanged.
        let records = children(&package).unwrap();
        let first = &records[511].0;
        let second = &records[512].0;
        for path in [first, second] {
            fs::write(path, b"{}").unwrap();
        }
        for path in [first, second] {
            let error = exclude_live(&outputs, &mut candidates).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("Lake output record {} has no data", path.display())
            );
            fs::write(path, br#"{"data":null}"#).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn invalid_record_filename_precedes_record_errors_and_blocks_artifact_removal() {
        use std::os::unix::ffi::OsStrExt;

        let cache = Cache::new();
        let artifact = "0000000000000001.ir";
        cache.scope(OLD, OLD_TOOLCHAIN, 30, &[("0000000000000001", &[artifact])]);
        cache.scope(NEW, NEW_TOOLCHAIN, 1, &[]);
        let package = cache.path.join("outputs/pkg");
        fs::write(package.join("bad"), b"not JSON").unwrap();
        let invalid = package.join(std::ffi::OsStr::from_bytes(b"bad\xff"));
        fs::write(&invalid, br#"{"data":null}"#).unwrap();
        let error = sweep(&cache.path, cutoff()).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("non-UTF-8 name in {}", package.display())
        );
        assert!(!package.join("0000000000000001.json").exists());
        assert!(cache.path.join("artifacts").join(artifact).is_file());
        fs::remove_file(invalid).unwrap();
        assert!(matches!(
            sweep(&cache.path, cutoff()),
            Err(Error::Json { .. })
        ));
        assert!(cache.path.join("artifacts").join(artifact).is_file());
    }

    #[test]
    fn the_last_scope_used_stays_however_old() {
        let cache = Cache::new();
        cache.scope(
            OLD,
            OLD_TOOLCHAIN,
            60,
            &[("000000000000000a", &["000000000000000a.olean"])],
        );
        cache.scope(
            NEW,
            NEW_TOOLCHAIN,
            30,
            &[("000000000000000c", &["000000000000000c.olean"])],
        );
        let report = sweep(&cache.path, cutoff()).unwrap().unwrap();
        assert_eq!(
            (report.kept, report.deleted),
            (vec![NEW.to_owned()], vec![OLD.to_owned()])
        );
        assert!(cache.has("artifacts/000000000000000c.olean"));
        assert!(!cache.has("artifacts/000000000000000a.olean"));
    }

    #[test]
    fn kept_lean_archives_go_with_their_toolchains() {
        let cache = Cache::new();
        cache.scope(OLD, OLD_TOOLCHAIN, 30, &[]);
        cache.scope(NEW, NEW_TOOLCHAIN, 1, &[]);
        for name in ["leanprover--lean4---v4.1.0", "leanprover--lean4---v4.2.0"] {
            let kept = cache.path.join("covalence/toolchains").join(name);
            fs::create_dir_all(&kept).unwrap();
            fs::write(kept.join("archive.tar.zst"), name).unwrap();
        }
        sweep(&cache.path, cutoff()).unwrap().unwrap();
        assert!(!cache.has("covalence/toolchains/leanprover--lean4---v4.1.0"));
        assert!(cache.has("covalence/toolchains/leanprover--lean4---v4.2.0/archive.tar.zst"));
    }

    #[test]
    fn a_stale_scope_of_a_toolchain_in_use_stays() {
        let cache = Cache::new();
        cache.scope(
            OLD,
            NEW_TOOLCHAIN,
            30,
            &[("000000000000000a", &["000000000000000a.olean"])],
        );
        cache.scope(
            NEW,
            NEW_TOOLCHAIN,
            1,
            &[("000000000000000c", &["000000000000000c.olean"])],
        );
        let report = sweep(&cache.path, cutoff()).unwrap().unwrap();
        assert!(report.deleted.is_empty());
        assert!(cache.has("artifacts/000000000000000a.olean"));
    }

    #[test]
    fn a_scope_without_a_use_record_starts_its_clock() {
        let cache = Cache::new();
        cache.scope(
            OLD,
            OLD_TOOLCHAIN,
            30,
            &[("000000000000000a", &["000000000000000a.olean"])],
        );
        cache.scope(
            NEW,
            NEW_TOOLCHAIN,
            1,
            &[("000000000000000c", &["000000000000000c.olean"])],
        );
        cache.snapshot(
            "mathlib",
            OLD_TOOLCHAIN,
            30,
            "00000000000000e1",
            "00000000000000e1.ltar",
        );
        fs::remove_file(cache.path.join("covalence/scopes").join(OLD)).unwrap();
        let report = sweep(&cache.path, cutoff()).unwrap().unwrap();
        assert!(report.deleted.is_empty());
        assert_eq!(report.snapshots, 0);
        assert!(cache.has("artifacts/000000000000000a.olean"));
        assert!(cache.has("artifacts/00000000000000e1.ltar"));
        assert!(cache.has(&format!("covalence/scopes/{OLD}")));
    }

    #[test]
    fn a_running_command_blocks_collection() {
        let cache = Cache::new();
        cache.scope(
            OLD,
            OLD_TOOLCHAIN,
            30,
            &[("000000000000000a", &["000000000000000a.olean"])],
        );
        cache.scope(
            NEW,
            NEW_TOOLCHAIN,
            1,
            &[("000000000000000c", &["000000000000000c.olean"])],
        );
        let running = in_use(&cache.path).unwrap();
        assert!(sweep(&cache.path, cutoff()).unwrap().is_none());
        assert!(cache.has("artifacts/000000000000000a.olean"));
        drop(running);
        // A process another test forks holds a copy of each descriptor open
        // at that moment, a lock's too, until it executes: a sweep can still
        // find the lock held for that long after the command ends.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while sweep(&cache.path, cutoff()).unwrap().is_none() {
            assert!(std::time::Instant::now() < deadline, "the lock stayed held");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!cache.has("artifacts/000000000000000a.olean"));
    }
}
