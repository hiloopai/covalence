use std::{
    borrow::Borrow,
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    env, fs,
    hash::Hash,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use covalence_cas_prolly::LexiconTree;
use covalence_cas_trait::Cas;
use covalence_kv_s3::{AwsOptions, S3Kv, S3Location};
use covalence_kv_trait::{Kv, KvFuture, ready};
use covalence_lib_cid::{Bdasl, Cid, Sha256};
use covalence_lib_data::Bytes;
use covalence_lib_serde::Serialize;

use crate::{
    blobs::{self, Blobs},
    error::{Error, IoResult, Result, encode, invalid},
    local::Local,
    mapping, modules,
    pool::{self, PinEntry},
    project::{Package, Project, Source},
    seed, sources, sources_tree,
};

pub(crate) const WORKERS: usize = 16;
pub(crate) const PARTS: usize = 2;
const PART_BYTES: u64 = 8 * 1024 * 1024;
const UPLOAD_BUDGET: u64 = 256 * 1024 * 1024;
/// Archive downloads are single small GETs that a restore decodes as they
/// arrive, so more of them run at once than transfers do.
pub(crate) const ARCHIVE_WORKERS: usize = 64;

/// Names the directory of a local pool, instead of `LAKE_CI_BUCKET`.
pub(crate) const POOL_DIR: &str = "LAKE_CI_POOL_DIR";

/// The pool: the directory `LAKE_CI_POOL_DIR` names, else the bucket
/// `LAKE_CI_BUCKET` names.
pub(crate) fn store() -> Result<Arc<dyn Kv>> {
    // Sixteen files, each with up to two 8 MiB parts, bound payload buffers
    // to 256 MiB. The transport supplies retries and connection reuse.
    store_with(PARTS)
}

/// The pool, reading `parts` 8 MiB ranges of one value at once from a
/// bucket.
pub(crate) fn store_with(parts: usize) -> Result<Arc<dyn Kv>> {
    if let Some(directory) = local_pool()? {
        return Ok(directory_pool(directory));
    }
    Ok(bucket(parts)?)
}

pub(crate) fn bucket(parts: usize) -> Result<Arc<S3Kv>> {
    Ok(Arc::new(
        s3()?
            .concurrency(parts)
            .max_idle_connections(ARCHIVE_WORKERS)
            .part_size(PART_BYTES)
            .upload_buffer_bytes(UPLOAD_BUDGET),
    ))
}

/// The pool in the local directory `directory`.
pub(crate) fn directory_pool(directory: PathBuf) -> Arc<dyn Kv> {
    Arc::new(Directory {
        tmpfs: on_tmpfs(&directory),
        root: directory,
    })
}

/// Whether the path is known to be on Linux tmpfs.
///
/// Larger batches help on tmpfs but can slow writes to disk-backed
/// overlays. Keep the original sizing unless we recognize tmpfs.
#[cfg(target_os = "linux")]
pub(crate) fn on_tmpfs(path: &Path) -> bool {
    const TMPFS_MAGIC: rustix::fs::FsWord = 0x0102_1994;
    rustix::fs::statfs(path).is_ok_and(|fs| fs.f_type == TMPFS_MAGIC)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn on_tmpfs(_: &Path) -> bool {
    false
}

/// The directory of a local pool, which must exist, or `None` when the pool
/// is a bucket. A local pool is offline: the commands reach it with no
/// credentials, socket or network.
pub(crate) fn local_pool() -> Result<Option<PathBuf>> {
    let Some(directory) = env::var_os(POOL_DIR).filter(|directory| !directory.is_empty()) else {
        return Ok(None);
    };
    if env::var_os("LAKE_CI_BUCKET").is_some() {
        return Err(invalid(format!(
            "LAKE_CI_BUCKET and {POOL_DIR} both name a pool; set one"
        )));
    }
    let directory = Path::new(&directory)
        .canonicalize()
        .operation(format!("locate {POOL_DIR}"))?;
    if !directory.is_dir() {
        return Err(invalid(format!("{POOL_DIR} is not a directory")));
    }
    Ok(Some(directory))
}

/// The pool bucket, signing with the AWS credential chain's credentials.
pub(crate) fn s3() -> Result<S3Kv> {
    let bucket = env::var("LAKE_CI_BUCKET")
        .map_err(|_| invalid(format!("LAKE_CI_BUCKET or {POOL_DIR} is required")))?;
    let location = S3Location::new(&bucket, "").map_err(|source| Error::S3 { source })?;
    S3Kv::from_aws(location, &AwsOptions::default()).map_err(|source| Error::S3 { source })
}

/// A pool in a local directory: each key's value is the file at the key's
/// path below it, so the directory holds the layout a bucket does.
///
/// - A value appears whole or not at all: it is staged beside its file, as
///   one whose name starts with `.tmp`, and renamed into place. A writer
///   that is killed can leave its staged file behind.
/// - A key is UTF-8 without an empty, `.` or `..` segment.
struct Directory {
    root: PathBuf,
    tmpfs: bool,
}

type KvResult<T> = std::result::Result<T, covalence_kv_trait::Error>;

fn backend(source: io::Error) -> covalence_kv_trait::Error {
    covalence_kv_trait::Error::Backend {
        source: Box::new(source),
    }
}

impl Directory {
    fn path(&self, key: &[u8]) -> KvResult<PathBuf> {
        str::from_utf8(key)
            .ok()
            .filter(|key| !key.split('/').any(|s| matches!(s, "" | "." | "..")))
            .map(|key| self.root.join(key))
            .ok_or_else(|| {
                backend(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid pool key {}", key.escape_ascii()),
                ))
            })
    }

    fn open(&self, key: &[u8]) -> KvResult<Option<(fs::File, u64)>> {
        match fs::File::open(self.path(key)?) {
            // A folder of other keys holds no value itself.
            Ok(file) => {
                let metadata = file.metadata().map_err(backend)?;
                Ok(metadata.is_file().then_some((file, metadata.len())))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(backend(error)),
        }
    }

    // Batch large transfers such as seed chunks, without allocating a buffer
    // for small records. The size only selects the buffer: GET must still read
    // to EOF, and PUT must limit the source before any read-ahead.
    fn copy_value(
        &self,
        mut reader: impl Read,
        writer: &mut dyn Write,
        size: u64,
    ) -> KvResult<u64> {
        const BUFFER: usize = 128 * 1024;
        if self.tmpfs && size >= BUFFER as u64 {
            io::copy(&mut io::BufReader::with_capacity(BUFFER, reader), writer)
        } else {
            io::copy(&mut reader, writer)
        }
        .map_err(|source| covalence_kv_trait::Error::Io { source })
    }

    /// Store the next `len` bytes of `reader` at `path`, and return
    /// whether it stored. Without `replace`, a key that holds a value keeps
    /// it.
    fn write(&self, path: &Path, reader: &mut dyn Read, len: u64, replace: bool) -> KvResult<bool> {
        let folder = path.parent().unwrap_or(&self.root);
        fs::create_dir_all(folder).map_err(backend)?;
        let mut pending = tempfile::NamedTempFile::new_in(folder).map_err(backend)?;
        let read = self.copy_value(reader.take(len), &mut pending, len)?;
        if read != len {
            return Err(covalence_kv_trait::Error::Io {
                source: io::ErrorKind::UnexpectedEof.into(),
            });
        }
        // As `fs::write` leaves it, not the staged file's owner-only mode:
        // another user's commands read a pool this one filled.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            pending
                .as_file()
                .set_permissions(fs::Permissions::from_mode(0o644))
                .map_err(backend)?;
        }
        let placed = if replace {
            pending.persist(path)
        } else {
            pending.persist_noclobber(path)
        };
        match placed {
            Ok(_) => Ok(true),
            Err(error) if !replace && error.error.kind() == io::ErrorKind::AlreadyExists => {
                Ok(false)
            }
            Err(error) => Err(backend(error.error)),
        }
    }
}

impl Kv for Directory {
    fn get(&self, key: &[u8]) -> KvResult<Option<Bytes>> {
        let mut value = Vec::new();
        Ok(self.get_to(key, &mut value)?.map(|_| value.into()))
    }

    fn size(&self, key: &[u8]) -> KvResult<Option<u64>> {
        Ok(self.open(key)?.map(|(_, size)| size))
    }

    fn put(&self, key: &[u8], value: Bytes) -> KvResult<()> {
        self.put_from(key, &mut &value[..], value.len() as u64)
    }

    fn put_from(&self, key: &[u8], reader: &mut dyn Read, len: u64) -> KvResult<()> {
        self.write(&self.path(key)?, reader, len, true).map(drop)
    }

    fn put_new(&self, key: &[u8], value: Bytes) -> KvResult<bool> {
        // Output retries expect to lose. Skip staging a throwaway file for
        // each held key; the caller still reads and checks the incumbent.
        // Keep this probe off put_new_from: artifact uploads already check
        // for presence. Only persist_noclobber can win a race on a miss.
        let path = self.path(key)?;
        if path.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
            return Ok(false);
        }
        self.write(&path, &mut &value[..], value.len() as u64, false)
    }

    fn put_new_from(&self, key: &[u8], reader: &mut dyn Read, len: u64) -> KvResult<bool> {
        self.write(&self.path(key)?, reader, len, false)
    }

    fn get_to(&self, key: &[u8], writer: &mut dyn Write) -> KvResult<Option<u64>> {
        let Some((file, size)) = self.open(key)? else {
            return Ok(None);
        };
        self.copy_value(file, writer, size).map(Some)
    }

    fn exists(&self, key: &[u8]) -> KvResult<bool> {
        Ok(self.open(key)?.is_some())
    }

    fn aget<'a>(&'a self, key: &'a [u8]) -> KvFuture<'a, Option<Bytes>> {
        ready(self.get(key))
    }

    fn aput<'a>(&'a self, key: &'a [u8], value: Bytes) -> KvFuture<'a, ()> {
        ready(self.put(key, value))
    }
}

/// `work` on every item, sixteen at a time; results keep the items' order.
/// The first failure stops further work.
pub(crate) fn parallel<T: Sync, R: Send>(
    items: &[T],
    work: impl Fn(usize, &T) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    parallel_with(WORKERS, items, work)
}

/// [`parallel`] with `width` at a time.
pub(crate) fn parallel_with<T: Sync, R: Send>(
    width: usize,
    items: &[T],
    work: impl Fn(usize, &T) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    run_workers(width.min(items.len()), indexed(items), work)
}

fn indexed<'a, T>(items: &'a [T]) -> impl Fn(usize) -> Option<(usize, &'a T)> {
    let next = AtomicUsize::new(0);
    move |_| {
        let index = next.fetch_add(1, Ordering::Relaxed);
        items.get(index).map(|item| (index, item))
    }
}

/// Accumulate results per worker when the item order does not matter.
pub(crate) fn parallel_fold<'a, T: Sync, A: Default + Send>(
    width: usize,
    items: &'a [T],
    work: impl Fn(&mut A, &'a T) -> Result<()> + Sync,
) -> Result<Vec<A>> {
    if width == 0 {
        return Err(invalid("cache transfer needs at least one worker"));
    }
    fold_workers(width.min(items.len()), indexed(items), |out, _, item| {
        work(out, item)
    })
}

/// Like [`parallel_with`], but give each worker ownership of its item.
pub(crate) fn parallel_owned<T: Send, R: Send>(
    width: usize,
    items: Vec<T>,
    work: impl Fn(usize, T) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    if width == 0 {
        return Err(invalid("output publication needs at least one worker"));
    }
    let width = width.min(items.len());
    // Lock only to move one item out, never while doing the transfer.
    let items = Mutex::new(items.into_iter().enumerate());
    run_workers(width, |_| items.lock().unwrap().next(), work)
}

fn run_workers<T, R: Send>(
    width: usize,
    next: impl Fn(usize) -> Option<(usize, T)> + Sync,
    work: impl Fn(usize, T) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    let workers = fold_workers(width, next, |results: &mut Vec<_>, index, item| {
        results.push((index, work(index, item)?));
        Ok(())
    })?;
    let mut results = Vec::with_capacity(workers.iter().map(Vec::len).sum());
    for done in workers {
        results.extend(done);
    }
    results.sort_unstable_by_key(|(index, _)| *index);
    Ok(results.into_iter().map(|(_, result)| result).collect())
}

// Keep just one accumulator per worker when callers don't need ordered results.
fn fold_workers<T, A: Default + Send>(
    width: usize,
    next: impl Fn(usize) -> Option<(usize, T)> + Sync,
    work: impl Fn(&mut A, usize, T) -> Result<()> + Sync,
) -> Result<Vec<A>> {
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        let mut workers = Vec::new();
        for worker in 0..width {
            let (next, work, stop) = (&next, &work, &stop);
            workers.push(
                thread::Builder::new()
                    .name("lake-cache-transfer".into())
                    .spawn_scoped(scope, move || {
                        let mut results = A::default();
                        while !stop.load(Ordering::Relaxed) {
                            let Some((index, item)) = next(worker) else {
                                break;
                            };
                            if let Err(error) = work(&mut results, index, item) {
                                stop.store(true, Ordering::Relaxed);
                                return Err(error);
                            }
                        }
                        Ok(results)
                    })
                    .operation("start cache transfer worker")?,
            );
        }
        let mut results = Vec::new();
        let mut failure = None;
        for worker in workers {
            match worker.join().unwrap_or(Err(Error::Worker)) {
                Ok(done) => results.push(done),
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(results)
    })
}

fn store_error(operation: impl Into<String>) -> impl FnOnce(covalence_kv_trait::Error) -> Error {
    move |source| Error::Store {
        operation: operation.into(),
        source,
    }
}

/// The root a revision pointer names, or `None` if it is unpublished.
pub(crate) fn pointer(kv: &dyn Kv, key: &str) -> Result<Option<Cid<Bdasl>>> {
    let Some(bytes) = kv
        .get(key.as_bytes())
        .map_err(store_error("read revision pointer"))?
    else {
        return Ok(None);
    };
    str::from_utf8(&bytes)
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .map(Some)
        .ok_or_else(|| invalid(format!("invalid revision pointer {key}")))
}

/// The nearest of `commits` with a published build of `package`, and its
/// root: one parallel round of pointer reads.
pub(crate) fn nearest(
    kv: &dyn Kv,
    project: &Project,
    scope: &str,
    package: &Package,
    commits: &[String],
) -> Result<Option<(String, Cid<Bdasl>)>> {
    let roots = parallel(commits, |_, commit| {
        pointer(kv, &project.revision_key(scope, package, commit)?)
    })?;
    Ok(commits
        .iter()
        .cloned()
        .zip(roots)
        .find_map(|(commit, root)| root.map(|root| (commit, root))))
}

// Group common extensions without retaining one owned name per link.
// Both sources validate 16 lowercase hex digits, so the number and the full
// suffix (including dots, or empty) identify the original name exactly.
#[derive(Debug, Default)]
struct ArtifactLinks {
    groups: BTreeMap<String, HashMap<u64, Sha256>>,
    other: HashMap<String, Sha256>,
}

impl ArtifactLinks {
    fn insert(&mut self, name: &str, cid: Sha256) {
        // Bound the number of tables even for one-off custom extensions.
        // Groups are never evicted: one suffix always takes the same path.
        let (hash, suffix) = name.split_at(16);
        let full = self.groups.len() >= 32;
        let links = match self.groups.get_mut(suffix) {
            Some(links) => links,
            None if full => {
                self.other.insert(name.to_owned(), cid);
                return;
            }
            None => self.groups.entry(suffix.to_owned()).or_default(),
        };
        links.insert(
            u64::from_str_radix(hash, 16).expect("validated Lake hash"),
            cid,
        );
    }

    fn get(&self, name: &str) -> Option<Sha256> {
        let (hash, suffix) = name.split_at(16);
        match self.groups.get(suffix) {
            Some(links) => links.get(&u64::from_str_radix(hash, 16).expect("validated Lake hash")),
            None => self.other.get(name),
        }
        .copied()
    }

    // Queue each new file once in full name order. Drain the worker
    // results a window at a time (about 1 MiB of digests) rather than
    // holding all CIDs twice. Discard the index if any window fails.
    fn hash_files(&mut self, directory: &Path, mut names: Vec<&str>) -> Result<()> {
        names.sort_unstable();
        names.dedup();
        for batch in names.chunks(32 * 1024) {
            let hashes = parallel(batch, |_, name| {
                blobs::hash_artifact(name, &directory.join(name)).map(|(cid, _)| cid)
            })?;
            for (name, cid) in batch.iter().zip(hashes) {
                self.insert(name, cid);
            }
        }
        Ok(())
    }
}

// A targeted restore can install an upstream mapping without most of its
// artifacts. For large snapshots, try a bounded listing before spending
// a lookup per link. Directory size is only a hint to avoid dense scans.
fn snapshot_budget(rows: usize) -> usize {
    if rows < 1024 {
        0
    } else {
        (rows / 2).min(64 * 1024)
    }
}

fn snapshot_prefixes(directory: &Path, rows: usize) -> Option<HashSet<[u8; 16]>> {
    use std::os::unix::fs::MetadataExt;

    let limit = snapshot_budget(rows);
    if limit == 0 {
        return None;
    }
    let before = directory.metadata().ok()?;
    if before.len() > 64 * limit as u64 {
        return None;
    }
    let mut prefixes = HashSet::new();
    for (i, entry) in fs::read_dir(directory).ok()?.enumerate() {
        if i == limit {
            return None;
        }
        let name = entry.ok()?.file_name();
        // Allow case-insensitive filesystems. Don't guess at Unicode aliases.
        if !name.is_ascii() {
            return None;
        }
        if let Some(mut prefix) = name.as_encoded_bytes().first_chunk::<16>().copied() {
            prefix.make_ascii_lowercase();
            prefixes.insert(prefix);
        }
    }
    // Unlike GC, publication doesn't exclude other cache writers. Discard
    // the listing on a visible change. As with individual probes, an artifact
    // arriving after its absence was observed can wait for the next put.
    let after = directory.metadata().ok()?;
    let stamp = |m: &fs::Metadata| {
        (
            m.dev(),
            m.ino(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        )
    };
    (stamp(&before) == stamp(&after)).then_some(prefixes)
}

/// A mapping and the directory that supplies its artifacts. A recording
/// requires every file; a partial upstream snapshot contributes only the
/// rows whose artifacts are present.
struct Mapping<'a> {
    directory: &'a Path,
    rows: BTreeMap<String, mapping::Row>,
    scan: Scan,
}

enum Scan {
    // Keep the handle until the parent scan has also finished.
    Recorded(crate::local::Directory),
    Snapshot {
        folder: crate::local::Directory,
        prefixes: Option<HashSet<[u8; 16]>>,
    },
}

impl<'a> Mapping<'a> {
    fn upstream(path: &Path, directory: &'a Path) -> Result<Self> {
        // Budget the listing before parsing so we needn't retain wholly
        // absent rows. Estimate one short module per 128 bytes. If that
        // underestimates the budget, the exact count can still help later.
        let estimate = path.metadata().map_or(0, |m| (m.len() / 128) as usize);
        let folder = crate::local::Directory::new(directory.to_owned(), estimate);
        let mut prefixes = snapshot_prefixes(directory, estimate);
        let rows = if let Some(set) = &prefixes {
            mapping::snapshot_rows(path, set)?
        } else {
            let rows = mapping::rows(path)?;
            if snapshot_budget(rows.len()) > snapshot_budget(estimate) {
                prefixes = snapshot_prefixes(directory, rows.len());
            }
            rows
        };
        Ok(Self {
            directory,
            rows,
            scan: Scan::Snapshot { folder, prefixes },
        })
    }

    /// Check every recorded file, even those with a published CID.
    fn recorded(path: &Path, directory: &'a Path) -> Result<Self> {
        let rows = mapping::rows(path)?;
        let folder = crate::local::Directory::new(directory.to_owned(), rows.len());
        let workers = mapping::check_workers(directory, rows.len());
        mapping::check_rows(rows.values(), workers, |row| {
            for name in row.files() {
                if !folder.is_file(name) {
                    let path = directory.join(name);
                    return Err(invalid(format!("artifact {} is missing", path.display())));
                }
            }
            Ok(())
        })?;
        Ok(Self {
            directory,
            rows,
            scan: Scan::Recorded(folder),
        })
    }

    fn check_directory(&self) -> Result<()> {
        if let Scan::Recorded(folder) = &self.scan
            && !folder.current()
        {
            return Err(invalid(
                "Lake artifact directory changed during publication",
            ));
        }
        Ok(())
    }

    // Fill the parent table with all missing CIDs before writing any nodes.
    fn repository(self, mut links: ArtifactLinks) -> Result<RepositoryEntries> {
        self.check_directory()?;
        let files = self
            .rows
            .values()
            .flat_map(mapping::Row::files)
            .filter(|name| links.get(name).is_none())
            .collect();
        links.hash_files(self.directory, files)?;
        Ok(RepositoryEntries {
            rows: self.rows,
            links,
        })
    }

    #[cfg(test)]
    fn entries(self, known: &HashMap<String, Sha256>) -> Result<BTreeMap<String, pool::Entry>> {
        Ok(self
            .resolved(known)?
            .map(|(input, row)| (input, row.into_entry()))
            .collect())
    }

    // A snapshot can be partial. Check every occurrence in row/file order,
    // including files in incomplete rows. Keep only a flag per link, not
    // a path or worker result per file. A recording was already checked.
    fn snapshot_presence(&self) -> Result<Vec<bool>> {
        let Scan::Snapshot { folder, prefixes } = &self.scan else {
            return Ok(Vec::new());
        };
        let workers = mapping::check_workers(self.directory, self.rows.len());
        // Only a miss can bypass the probe. A prefix says nothing about the
        // suffix, file type or symlink target, even for a known parent CID.
        let probe = |name: &str| {
            prefixes.as_ref().is_none_or(|set| {
                set.contains(
                    name.as_bytes()
                        .first_chunk::<16>()
                        .expect("validated Lake hash"),
                )
            }) && folder.is_file(name)
        };
        let hits = if workers == 1 {
            self.rows
                .values()
                .flat_map(mapping::Row::files)
                .map(probe)
                .collect()
        } else {
            let rows: Vec<_> = self.rows.values().collect();
            let batches: Vec<_> = rows.chunks(64).collect();
            parallel_with(workers, &batches, |_, batch| {
                Ok(batch
                    .iter()
                    .flat_map(|row| row.files())
                    .map(probe)
                    .collect::<Vec<_>>())
            })?
            .into_iter()
            .flatten()
            .collect()
        };
        if !folder.current() {
            return Err(invalid(
                "Lake artifact directory changed during publication",
            ));
        }
        Ok(hits)
    }

    // Git pins can borrow both names and CIDs from the retained parent.
    fn resolved<K, V>(
        self,
        known: &HashMap<K, V>,
    ) -> Result<impl Iterator<Item = (String, PinEntry)>>
    where
        K: Borrow<str> + Eq + Hash,
        V: Borrow<Sha256>,
    {
        self.check_directory()?;
        let hits = self.snapshot_presence()?;
        drop(self.scan);
        // A fully present snapshot needs no second set of known names.
        let complete = !hits.contains(&false);
        let mut hits = hits.into_iter();
        let Self {
            directory, rows, ..
        } = self;
        // A hit anywhere makes a shared name available. Hash unknown hits
        // even if every row naming them is missing another file.
        let mut present = HashSet::new();
        let mut files = Vec::new();
        for row in rows.values() {
            for name in row.files() {
                if !complete && !hits.next().expect("one probe per snapshot link") {
                    continue;
                }
                if let Some((key, _)) = known.get_key_value(name) {
                    if !complete {
                        present.insert(key);
                    }
                } else {
                    files.push(name);
                }
            }
        }
        drop(hits);
        // Keep freshly checked files local to this mapping. They do not
        // supply known CIDs to another snapshot or to the recording.
        let mut hashes = ArtifactLinks::default();
        hashes.hash_files(directory, files)?;
        Ok(rows.into_iter().filter_map(move |(input, row)| {
            let entry = PinEntry::resolve(row, |name| {
                known
                    .get_key_value(name)
                    .filter(|(key, _)| complete || present.contains(*key))
                    .map(|(_, cid)| *cid.borrow())
                    .or_else(|| hashes.get(name))
            })?;
            Some((input, entry))
        }))
    }
}

// The last parent input naming an artifact supplies its CID to *every*
// mapping. Earlier pins must not make new files look published to later ones.
// Report whether the final overlay differs, not whether any snapshot
// supplied a temporary change that a later mapping undid.
fn pinned_entries(
    mut parent: BTreeMap<String, PinEntry>,
    snapshots: impl Iterator<Item = PathBuf>,
    recording: &Path,
    directory: &Path,
) -> Result<(BTreeMap<String, PinEntry>, bool)> {
    // Most names occur once. Reserve the link count so rehashing doesn't
    // keep two large tables live alongside the checked parent.
    let mut known = HashMap::with_capacity(parent.values().map(PinEntry::link_count).sum());
    known.extend(parent.values().flat_map(PinEntry::links));
    let mut changes = BTreeMap::new();
    let mut apply = |mapping: Mapping<'_>| -> Result<()> {
        for (input, entry) in mapping.resolved(&known)? {
            if parent.get(&input) == Some(&entry) {
                // A later snapshot or the recording can undo a prior change.
                changes.remove(&input);
            } else {
                changes.insert(input, entry);
            }
        }
        Ok(())
    };
    for path in snapshots {
        apply(Mapping::upstream(&path, directory)?)?;
    }
    apply(Mapping::recorded(recording, directory)?)?;
    drop(known);
    let changed = !changes.is_empty();
    if parent.is_empty() {
        return Ok((changes, changed));
    }
    parent.extend(changes);
    Ok((parent, changed))
}

// A small recording with no upstream overlays needs only the parent keys
// for module publication, the rows it might replace and the last CID of
// each name it requests. Still check every parent row, in input order.
fn sparse_pin(
    parent: &LexiconTree,
    recording: Result<Mapping<'_>>,
) -> Result<(BTreeMap<String, ()>, Option<LexiconTree>)> {
    let recording = match recording {
        Ok(recording) => recording,
        Err(error) => {
            // Parent errors take precedence over recording errors.
            pool::scan_rows(parent.scan(), |_| {}, |_, _| {})?;
            return Err(error);
        }
    };
    let wanted: HashSet<_> = recording
        .rows
        .values()
        .flat_map(mapping::Row::files)
        .collect();
    let mut known = HashMap::new();
    let mut inputs = BTreeMap::new();
    let mut previous = BTreeMap::new();
    for row in pool::read_entries(parent.scan())? {
        let (input, entry) = row?;
        for (name, cid) in &entry.artifacts {
            if wanted.contains(name.as_str()) {
                known.insert(name.clone(), *cid);
            }
        }
        if recording.rows.contains_key(&input) {
            previous.insert(input.clone(), entry);
        }
        inputs.insert(input, ());
    }
    drop(wanted);
    let mut changes = BTreeMap::new();
    for (input, row) in recording.resolved(&known)? {
        let entry = row.into_entry();
        if previous.get(&input) != Some(&entry) {
            inputs.insert(input.clone(), ());
            changes.insert(input, entry);
        }
    }
    let map = (!changes.is_empty())
        .then(|| pool::update_pin(parent, changes))
        .transpose()?;
    Ok((inputs, map))
}

// A repository replaces all rows. Keep their original name lists and look
// up the checked CIDs as Prolly pulls each row, not in a second full map.
#[derive(Debug)]
struct RepositoryEntries {
    rows: BTreeMap<String, mapping::Row>,
    links: ArtifactLinks,
}

impl RepositoryEntries {
    fn build(&self, cas: Arc<dyn Cas>) -> Result<LexiconTree> {
        pool::build_recording(cas, &self.rows, |name| {
            self.links.get(name).expect("published or hashed artifact")
        })
    }
}

// Walk the parent in input order while checking the recording. The last
// input naming each artifact wins, as when flattening the full entry map.
fn repository_entries(
    path: &Path,
    directory: &Path,
    parent: Option<&LexiconTree>,
) -> Result<RepositoryEntries> {
    let mut known = ArtifactLinks::default();
    let Some(parent) = parent else {
        return Mapping::recorded(path, directory)?.repository(known);
    };
    let rows = thread::scope(|threads| {
        let checking = thread::Builder::new()
            .spawn_scoped(threads, || Mapping::recorded(path, directory))
            .operation("start recorded artifact checks")?;
        // The CID table is the only part of the parent we need to keep.
        // Do not also pin decoded leaves through map construction. A later
        // diff can still load changed leaves from the local node store.
        let scan = pool::scan_rows(
            parent.scan(),
            |_| {},
            |name, cid| {
                known.insert(name, cid);
            },
        );
        // Join both before hashing and preserve parent error priority.
        let rows = checking.join().unwrap_or(Err(Error::Worker));
        scan?;
        rows
    })?;
    rows.repository(known)
}

// Keep only parent rows that could be unchanged, plus a bounded filter
// for CIDs in the rows known to be replaced. A hit is never evidence that
// we can skip an upload: it requires an exact check against the parent.
#[derive(Debug)]
struct NarrowParent<'a> {
    parent: &'a LexiconTree,
    candidates: BTreeMap<String, pool::Entry>,
    supplied: HashSet<Sha256>,
    ranges: Vec<AliasRange>,
}

// Keep one Bloom filter per consecutive group of parent inputs. A possible
// alias then needs an exact check only in the ranges that could contain it.
#[derive(Debug)]
struct AliasRange {
    first: String,
    bits: Box<[u64; 1024]>,
}

impl AliasRange {
    // Each pair of digest bytes selects one of 65,536 bits.
    fn positions(cid: &Sha256) -> impl Iterator<Item = (usize, u64)> + '_ {
        cid.digest().as_chunks::<2>().0.iter().map(|&pair| {
            let bit = usize::from(u16::from_be_bytes(pair));
            (bit / 64, 1 << (bit % 64))
        })
    }

    fn insert(&mut self, cid: &Sha256) {
        for (word, mask) in Self::positions(cid) {
            self.bits[word] |= mask;
        }
    }

    fn may_contain(&self, cid: &Sha256) -> bool {
        Self::positions(cid).all(|(word, mask)| self.bits[word] & mask != 0)
    }
}

impl<'a> NarrowParent<'a> {
    fn scan(
        parent: &'a LexiconTree,
        rows: &BTreeMap<String, mapping::Row>,
    ) -> Result<(ArtifactLinks, Self)> {
        let mut wanted: HashMap<_, _> = rows
            .values()
            .flat_map(mapping::Row::files)
            .map(|name| (name, None))
            .collect();
        let mut candidates = BTreeMap::new();
        // A typical range covers at least 256 modules. Bound filter storage
        // at 512 × 8 KiB even for much larger maps.
        const MAX_RANGES: usize = 512;
        let width = pool::output_count(parent)?
            .div_ceil(MAX_RANGES as u64)
            .max(256);
        let mut ranges = Vec::new();
        for (i, row) in pool::read_entries(parent.scan())?.enumerate() {
            let (input, old) = row?;
            if (i as u64).is_multiple_of(width) && ranges.len() < MAX_RANGES {
                ranges.push(AliasRange {
                    first: input.clone(),
                    bits: Box::new([0; 1024]),
                });
            }
            let range = ranges.last_mut().expect("range starts at the first input");
            // Even a matching descriptor and file list can have different
            // CIDs once the last binding for each name has been resolved.
            let candidate = rows.get(&input).is_some_and(|row| {
                row.output() == old.output
                    && row.files().eq(old.artifacts.keys().map(String::as_str))
            });
            for (name, cid) in &old.artifacts {
                if let Some(binding) = wanted.get_mut(name.as_str()) {
                    *binding = Some((*cid, candidate));
                }
                if !candidate {
                    range.insert(cid);
                }
            }
            if candidate {
                candidates.insert(input, old);
            }
        }
        let mut known = ArtifactLinks::default();
        let mut supplied = HashSet::new();
        for (name, binding) in wanted {
            if let Some((cid, candidate)) = binding {
                known.insert(name, cid);
                if !candidate {
                    supplied.insert(cid);
                }
            }
        }
        Ok((
            known,
            Self {
                parent,
                candidates,
                supplied,
                ranges,
            },
        ))
    }

    fn upload(mut self, target: &LexiconTree) -> Result<pool::UploadPlan> {
        let mut changed = pool::entries(target)?;
        for (key, old) in &self.candidates {
            if changed.get(key) == Some(old) {
                changed.remove(key);
            } else {
                self.supplied.extend(old.artifacts.values().copied());
            }
        }
        let needed: HashSet<_> = changed
            .values()
            .flat_map(|entry| entry.artifacts.values().copied())
            .filter(|cid| !self.supplied.contains(cid))
            .collect();
        // Keep every possible range for each CID: an early hit may be
        // false even when a later range really supplies the bytes.
        let mut uncertain = HashSet::new();
        let mut hits = Vec::new();
        for (i, range) in self.ranges.iter().enumerate() {
            let mut hit = false;
            for cid in &needed {
                if range.may_contain(cid) {
                    hit = true;
                    uncertain.insert(*cid);
                }
            }
            if hit {
                hits.push(i);
            }
        }
        let mut check = |rows| -> Result<bool> {
            for row in pool::read_entries(rows)? {
                let (key, old) = row?;
                if !self.candidates.contains_key(&key) {
                    for cid in old.artifacts.into_values() {
                        if uncertain.remove(&cid) {
                            self.supplied.insert(cid);
                        }
                    }
                }
                if uncertain.is_empty() {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        // Range reads cache decoded leaves. For many hits, use the original
        // streaming walk instead of caching much of the parent.
        if hits.len() > 8 {
            check(self.parent.scan())?;
        } else {
            use std::ops::Bound;
            for i in hits {
                let start = Bound::Included(self.ranges[i].first.as_bytes());
                let end = self.ranges.get(i + 1).map_or(Bound::Unbounded, |next| {
                    Bound::Excluded(next.first.as_bytes())
                });
                if check(self.parent.range((start, end)))? {
                    break;
                }
            }
        }
        // As in transfer, the last eligible input for each full name wins.
        let count = changed.len();
        let mut artifacts = BTreeMap::new();
        for entry in changed.into_values() {
            for (name, cid) in entry.artifacts {
                if !self.supplied.contains(&cid) {
                    artifacts.insert(name, cid);
                }
            }
        }
        Ok(pool::UploadPlan {
            changed: count,
            artifacts: artifacts.into_iter().collect(),
        })
    }
}

// Check a short recording first so we only index names it can reuse.
fn narrow_entries<'a>(
    path: &Path,
    directory: &Path,
    parent: &'a LexiconTree,
) -> Result<(RepositoryEntries, NarrowParent<'a>)> {
    let rows = Mapping::recorded(path, directory);
    // Still check every parent row on a local error, preserving error priority.
    let (known, summary) =
        NarrowParent::scan(parent, rows.as_ref().map_or(&BTreeMap::new(), |m| &m.rows))?;
    Ok((rows?.repository(known)?, summary))
}

// A typical seven-file recording uses about 240 bytes per input. Scale
// the serial check with the parent, up to a 1 MiB recording. File size
// is only a hint, not a validation limit.
fn repository_plan<'a>(
    path: &Path,
    directory: &Path,
    parent: Option<&'a LexiconTree>,
) -> Result<(RepositoryEntries, Option<NarrowParent<'a>>)> {
    const MAX_ROWS: u64 = 4096;
    const BYTES_PER_ROW: u64 = 256;
    if let Some(parent) = parent
        && let Ok(meta) = path.metadata()
        && meta.len() <= MAX_ROWS * BYTES_PER_ROW
    {
        let parent_rows = pool::output_count(parent)?;
        let budget = (parent_rows / 8).min(MAX_ROWS);
        if parent_rows >= 4096 && meta.len() <= budget * BYTES_PER_ROW {
            let (entries, scanned) = narrow_entries(path, directory, parent)?;
            // Compact descriptors can fit more inputs or links than the
            // size suggests. Use the ordinary diff above one eighth of the
            // parent or beyond 32K links × at most 512 range filters.
            let sparse = entries.rows.len() as u64 <= budget
                && entries
                    .rows
                    .values()
                    .flat_map(mapping::Row::files)
                    .nth(32 * 1024)
                    .is_none();
            return Ok((entries, sparse.then_some(scanned)));
        }
    }
    Ok((repository_entries(path, directory, parent)?, None))
}

#[derive(Serialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct Publication {
    package: String,
    commit: String,
    root: String,
    parent: Option<String>,
    entries: usize,
    changed: usize,
    artifacts: usize,
    uploaded: usize,
    artifact_bytes: u64,
    nodes: usize,
    seconds: f64,
}

struct Publisher<'a> {
    project: &'a Project,
    kv: &'a dyn Kv,
    remote: &'a dyn Cas,
    blobs: &'a Blobs,
    probe_workers: usize,
    bucket: bool,
    local: &'a Local,
    scope: &'a str,
    /// Every commit the manifest pins.
    pins: BTreeSet<String>,
    artifacts: &'a Path,
}

// Fifteen workers may each use two 8 MiB parts. The remaining 33
// share the last 16 MiB: 256 KiB each plus room for Zstandard framing.
const LARGE_UPLOADS: usize = WORKERS - 1;
const BUCKET_UPLOADS: usize = 48;
const SMALL_BYTES: u64 = 256 * 1024;

// Compact the original name/CID list in place. Only the much smaller
// scheduling records move when we order uploads by length.
struct Uploads {
    artifacts: Vec<(String, Sha256)>,
    order: Vec<Upload>,
}

struct Upload {
    index: usize,
    bytes: u64,
    probed: bool,
}

enum Probe {
    Hit,
    Miss(io::Result<u64>),
    Direct(u64),
}

// Different Lake names can refer to the same block. Probe every such
// name before writing so our own creates cannot change the miss count.
fn shared_blocks(wanted: &[(String, Sha256)]) -> HashSet<&Sha256> {
    let mut seen = HashSet::with_capacity(wanted.len());
    wanted
        .iter()
        .filter_map(|(_, cid)| (!seen.insert(cid)).then_some(cid))
        .collect()
}

fn plan_uploads(
    has: impl Fn(&Sha256) -> Result<bool> + Sync,
    directory: &Path,
    mut wanted: Vec<(String, Sha256)>,
    workers: usize,
    bucket: bool,
) -> Result<(Uploads, bool)> {
    if workers == 0 {
        return Err(invalid("artifact publication needs at least one worker"));
    }
    let fast = AtomicUsize::new(0);
    let probe = |name: &str, cid: &Sha256| {
        let start = bucket.then(Instant::now);
        let found = has(cid)?;
        if start.is_some_and(|t| t.elapsed() < Duration::from_millis(4)) {
            fast.fetch_add(1, Ordering::Relaxed);
        }
        // Keep lookup failures in name order. A failed store probe must
        // still abort the plan before any local length error is reported.
        Ok(if found {
            Probe::Hit
        } else {
            Probe::Miss(directory.join(name).metadata().map(|m| m.len()))
        })
    };
    // Reuse a prefix in Lake hash order. Only speculate on a slow, all-miss
    // sample, and only if a fallback HEAD per upload worker fits the limit.
    const SAMPLE: usize = 64;
    let mut checks = Vec::new();
    if bucket && workers >= BUCKET_UPLOADS && wanted.len() > 4 * SAMPLE {
        checks = parallel_with(workers, &wanted[..SAMPLE], |_, (name, cid)| {
            probe(name, cid)
        })?;
    }
    let cold = !checks.is_empty()
        && checks.iter().all(|p| matches!(p, Probe::Miss(_)))
        && fast.load(Ordering::Relaxed) <= SAMPLE / 10;
    let shared = cold.then(|| shared_blocks(&wanted));
    // Write each outcome to its own slot. Keep the dynamic, one-at-a-time
    // scheduling of HEADs without collecting and sorting worker-sized lists.
    let next = AtomicUsize::new(checks.len());
    let mut slots = Vec::with_capacity(wanted.len());
    slots.extend(checks.into_iter().map(OnceLock::from));
    let width = workers.min(wanted.len() - slots.len());
    slots.resize_with(wanted.len(), OnceLock::new);
    let take = |_| {
        let i = next.fetch_add(1, Ordering::Relaxed);
        wanted.get(i).map(|item| (i, item))
    };
    fold_workers(width, take, |_: &mut (), i, (name, cid)| {
        let outcome = if let Some(shared) = &shared
            && !shared.contains(cid)
            && let Ok(file) = directory.join(name).metadata()
            && file.is_file()
            && file.len() <= SMALL_BYTES
        {
            Probe::Direct(file.len())
        } else {
            probe(name, cid)?
        };
        slots[i]
            .set(outcome)
            .map_err(|_| invalid("duplicate artifact probe"))
    })?;
    drop(shared);
    let mut probes = wanted.len();
    // Skip hits and move each missing pair into the next free slot. The
    // destination never passes the source, so unread pairs stay intact.
    let mut order = slots
        .into_iter()
        .enumerate()
        .filter_map(|(i, slot)| match slot.into_inner() {
            Some(Probe::Hit) => None,
            Some(Probe::Direct(len)) => {
                probes -= 1;
                Some(Ok((i, len, false)))
            }
            Some(Probe::Miss(len)) => Some(
                len.operation("read artifact length")
                    .map(|len| (i, len, true)),
            ),
            None => Some(Err(invalid("missing artifact probe"))),
        })
        .enumerate()
        .map(|(index, result)| {
            let (i, bytes, probed) = result?;
            wanted.swap(index, i);
            Ok(Upload {
                index,
                bytes,
                probed,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    wanted.truncate(order.len());
    wanted.shrink_to_fit();
    order.shrink_to_fit();
    // Count only actual probes when choosing the upload width.
    Ok((
        Uploads {
            artifacts: wanted,
            order,
        },
        bucket && fast.into_inner() <= probes / 10,
    ))
}

fn upload_artifacts(
    blobs: &Blobs,
    directory: &Path,
    uploads: &mut Uploads,
    slow_bucket: bool,
    saw_hit: bool,
) -> Result<(usize, u64)> {
    let missing = &mut uploads.order;
    // Start large bodies before small files can leave them at the tail.
    missing.sort_unstable_by_key(|file| Reverse(file.bytes));
    let probe = AtomicBool::new(saw_hit);
    let put = |totals: &mut (usize, u64), _: usize, file: &Upload| {
        let (name, cid) = &uploads.artifacts[file.index];
        // A losing create switches later workers back to HEAD. This is
        // only a hint: all writes are conditional, including after HEAD.
        let mut probed = file.probed;
        if !probed && probe.load(Ordering::Relaxed) {
            if blobs.has(cid)? {
                return Ok(());
            }
            probed = true;
        }
        let created = blobs.put_file_of_len(cid, &directory.join(name), file.bytes)?;
        if !created {
            probe.store(true, Ordering::Relaxed);
            // Count a previously observed miss as before, even on a race.
            if !probed {
                return Ok(());
            }
        }
        totals.0 += 1;
        totals.1 += file.bytes;
        Ok(())
    };
    let split = missing.partition_point(|file| file.bytes > SMALL_BYTES);
    let small_count = missing.len() - split;
    // Keep the full set of multipart slots for large-file dominated batches.
    let wide = slow_bucket && small_count > WORKERS && small_count >= split;
    // Overlap small PUTs without waiting for the last multipart upload.
    // Large workers join the small queue once their own queue runs dry.
    let large = AtomicUsize::new(0);
    let small = AtomicUsize::new(0);
    let next = |worker| {
        if !wide {
            let i = large.fetch_add(1, Ordering::Relaxed);
            return missing.get(i).map(|file| (i, file));
        }
        if worker < LARGE_UPLOADS {
            let i = large.fetch_add(1, Ordering::Relaxed);
            if i < split {
                return Some((i, &missing[i]));
            }
        }
        // Start at the light end while the largest uploads are in flight.
        let n = small.fetch_add(1, Ordering::Relaxed);
        (n < small_count).then(|| {
            let i = missing.len() - 1 - n;
            (i, &missing[i])
        })
    };
    let width = if wide {
        BUCKET_UPLOADS.min(split.min(LARGE_UPLOADS) + small_count)
    } else {
        WORKERS.min(missing.len())
    };
    Ok(fold_workers(width, next, put)?
        .into_iter()
        .fold((0, 0), |(n, sum), (count, bytes)| (n + count, sum + bytes)))
}

/// Publish one recorded package; `None` if there is nothing to publish.
fn publish_package(publisher: &Publisher, package: &Package) -> Result<Option<Publication>> {
    let Publisher {
        project,
        kv,
        remote,
        blobs,
        probe_workers,
        bucket,
        local,
        scope,
        ref pins,
        artifacts,
    } = *publisher;
    let started = Instant::now();
    let commit = match &package.source {
        Source::Repository => project.commit()?,
        Source::Git { commit, .. } => commit.clone(),
    };
    let key = project.revision_key(scope, package, &commit)?;
    let parent = match &package.source {
        Source::Repository => nearest(kv, project, scope, package, &project.ancestors()?)?,
        Source::Git { .. } => pointer(kv, &key)?.map(|root| (commit.clone(), root)),
    };
    let parent_map = match &parent {
        Some((_, root)) => {
            pool::download_nodes(remote, &*local.nodes(), *root)?;
            Some(LexiconTree::open(local.nodes(), *root))
        }
        None => None,
    };
    let path = project.mapping(&package.name);
    // Only the published parent supplies known CIDs. A repository replaces
    // its rows, while publishers of a Git pin contribute to the same map.
    // Publish the module index before the revision pointer. A reader that
    // finds the new index first can only prefetch less. Release the source
    // rows before planning uploads from the stored map.
    let mut summary = None;
    let (map, entry_count) = match &package.source {
        Source::Repository => {
            let (entries, scanned) = repository_plan(&path, artifacts, parent_map.as_ref())?;
            summary = scanned;
            if entries.rows.is_empty() {
                return Ok(None);
            }
            let map = entries.build(local.nodes())?;
            drop(entries.links);
            modules::publish(project, kv, scope, package, &commit, &entries.rows)?;
            (map, entries.rows.len())
        }
        Source::Git { .. } => {
            // Upstream services name snapshots by a pinned commit, not
            // always the package's own. The recording takes precedence.
            let revisions = local.directory().join("revisions").join(&package.name);
            let mut snapshots = pins
                .iter()
                .map(|pin| revisions.join(format!("{pin}.jsonl")))
                .filter(|path| path.is_file())
                .peekable();
            // Prolly collects edits before applying them. Use recording size
            // only as a hint: keep bulk imports on the streaming builder.
            // Both paths check every row and publish even a module-only change.
            let (map, count) = if let Some(parent) = &parent_map
                && snapshots.peek().is_none()
                && path.metadata().is_ok_and(|meta| meta.len() <= 64 * 1024)
            {
                let (inputs, map) = sparse_pin(parent, Mapping::recorded(&path, artifacts))?;
                if inputs.is_empty() {
                    return Ok(None);
                }
                modules::publish(project, kv, scope, package, &commit, &inputs)?;
                (map, inputs.len())
            } else {
                let parent = match &parent_map {
                    Some(map) => pool::pin_entries(map)?,
                    None => BTreeMap::new(),
                };
                let (entries, changed) = pinned_entries(parent, snapshots, &path, artifacts)?;
                if entries.is_empty() {
                    return Ok(None);
                }
                let map = changed
                    .then(|| pool::build_pin(local.nodes(), &entries))
                    .transpose()?;
                modules::publish(project, kv, scope, package, &commit, &entries)?;
                (map, entries.len())
            };
            let Some(map) = map else {
                return Ok(None);
            };
            if parent_map
                .as_ref()
                .is_some_and(|parent| parent.root() == map.root())
            {
                return Ok(None);
            }
            (map, count)
        }
    };
    let pool::UploadPlan {
        changed,
        artifacts: wanted,
    } = match summary {
        Some(scanned) => scanned.upload(&map)?,
        None => pool::upload_plan(parent_map.as_ref(), &map)?,
    };
    let artifact_count = wanted.len();
    let (mut missing, slow_bucket) = plan_uploads(
        |cid| blobs.has(cid),
        artifacts,
        wanted,
        probe_workers,
        bucket,
    )?;
    let saw_hit = missing.order.len() != artifact_count;
    let (uploaded, artifact_bytes) =
        upload_artifacts(blobs, artifacts, &mut missing, slow_bucket, saw_hit)?;
    drop(missing);
    // Artifacts, then nodes children first, then the pointer: a pointer
    // never names an incomplete map.
    let nodes = pool::copy_nodes(&*local.nodes(), remote, map.root())?;
    kv.put(
        key.as_bytes(),
        Bytes::copy_from_slice(format!("{}\n", map.root()).as_bytes()),
    )
    .map_err(store_error("publish revision pointer"))?;
    Ok(Some(Publication {
        package: package.name.clone(),
        commit,
        root: map.root().to_string(),
        parent: parent.map(|(commit, _)| commit),
        entries: entry_count,
        changed,
        artifacts: artifact_count,
        uploaded,
        artifact_bytes,
        nodes,
        seconds: started.elapsed().as_secs_f64(),
    }))
}

pub(crate) struct PublishOptions {
    /// Zstandard level for the seed chunks, or `None` to omit the seed.
    pub seed_level: Option<i32>,
    /// S3 existence checks wait for a HEAD response without buffering a body.
    pub head_workers: usize,
}

/// Publish the recorded build of this clean commit: its revision maps,
/// module indexes, Git packs, build manifest and source tree, and with
/// `seed_level`, a seed for hosts that never restored this repository.
pub(crate) fn publish(project: &Project, kv: &Arc<dyn Kv>, options: PublishOptions) -> Result<()> {
    let started = Instant::now();
    if let Ok(published) = fs::read_to_string(project.published())
        && published == project.commit()?
    {
        println!("Lake cache: {published} is published already");
        return Ok(());
    }
    let receipt = project.receipt()?;
    let scope = &receipt.identity.scope;
    let remote = pool::store(kv.clone(), scope)?;
    let local = Local::open(project)?;
    let packages = project.packages()?;
    let pins = packages
        .iter()
        .filter_map(|package| match &package.source {
            Source::Git { commit, .. } => Some(commit.clone()),
            Source::Repository => None,
        })
        .collect();
    let bucket = local_pool()?.is_none();
    let publisher = Publisher {
        project,
        kv: &**kv,
        remote: &remote,
        blobs: &pool::blobs(kv.clone(), scope)?,
        probe_workers: if bucket {
            options.head_workers
        } else {
            WORKERS
        },
        bucket,
        local: &local,
        scope,
        pins,
        artifacts: &receipt.artifacts,
    };
    let mut published = Vec::new();
    for package in packages {
        if receipt.packages.contains_key(&package.name)
            && !receipt.pooled.contains(&package.name)
            && let Some(publication) = publish_package(&publisher, &package)?
        {
            published.push(publication);
        }
    }
    let git_packs = sources::publish_packs(project, &**kv)?;
    // A seed only shortcuts the maps just published.
    let seed = options
        .seed_level
        .map(|level| seed::publish(project, &**kv, &receipt, local.directory(), level))
        .transpose()?;
    let build = crate::builds::publish(project, &**kv, scope)?;
    // The source tree goes last: a record says its targets built and were
    // published at that tree.
    // The source tree is the repository's; its root workspace's record names
    // the targets that `hiloop prove` reads.
    let sources = project
        .workspace
        .is_empty()
        .then(|| sources_tree::publish(project, kv, &receipt.identity.revision, &receipt.targets))
        .transpose()?;
    let report = encode(&serde_json::json!({
        "scope": scope,
        "packages": published,
        "sources": sources,
        "seed": seed,
        "build_files": build,
        "git_packs": git_packs,
        "seconds": started.elapsed().as_secs_f64(),
    }))?;
    println!(
        "Lake cache publication: {}",
        String::from_utf8_lossy(&report)
    );
    crate::atomic::write(
        &project.record.join("publication.json"),
        report,
        "write publication report",
    )
}

/// Every file below `directory`, by its path from it: the keys and values
/// of a pool there.
#[cfg(test)]
pub(crate) fn files(directory: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut folders = vec![directory.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(&folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else {
                let key = path.strip_prefix(directory).unwrap();
                found.insert(key.to_str().unwrap().to_owned(), fs::read(&path).unwrap());
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool::Entry;

    #[test]
    fn small_uploads_fit_alongside_the_multipart_slots() {
        let large = PARTS as u64 * PART_BYTES;
        let small = zstd::zstd_safe::compress_bound(SMALL_BYTES as usize) as u64;
        for active in 0..=LARGE_UPLOADS {
            let reserved = active as u64 * large + (BUCKET_UPLOADS - active) as u64 * small;
            assert!(reserved <= UPLOAD_BUDGET);
        }
    }

    #[test]
    fn mixed_uploads_preserve_every_artifact_and_byte_count() {
        use covalence_kv_memory::MemoryKv;

        let dir = tempfile::tempdir().unwrap();
        let mut wanted = Vec::new();
        let mut total = 0;
        for i in 0..2 * BUCKET_UPLOADS {
            let len = match i % 4 {
                0 => SMALL_BYTES + 1,
                1 => SMALL_BYTES,
                _ => i as u64,
            };
            let bytes = vec![i as u8; len as usize];
            let path = dir.path().join(i.to_string());
            fs::write(&path, &bytes).unwrap();
            wanted.push((i.to_string(), Sha256::of(&bytes)));
            total += len;
        }
        let (mut plan, _) =
            plan_uploads(|_| Ok(false), dir.path(), wanted, WORKERS, false).unwrap();
        assert_eq!(plan.order.len(), 2 * BUCKET_UPLOADS);
        let narrow = MemoryKv::default().into_dyn();
        let wide = MemoryKv::default().into_dyn();
        for (kv, slow) in [(&narrow, false), (&wide, true)] {
            let blobs = pool::blobs(kv.clone(), "test").unwrap();
            assert_eq!(
                upload_artifacts(&blobs, dir.path(), &mut plan, slow, false).unwrap(),
                (plan.order.len(), total)
            );
            for file in &plan.order {
                let (name, cid) = &plan.artifacts[file.index];
                let mut restored = Vec::new();
                assert_eq!(blobs.get_to(cid, &mut restored).unwrap(), Some(file.bytes));
                assert_eq!(restored, fs::read(dir.path().join(name)).unwrap());
            }
        }
    }

    #[test]
    fn compacted_misses_keep_their_cids_after_size_sorting_and_retry() {
        use covalence_kv_memory::MemoryKv;

        let dir = tempfile::tempdir().unwrap();
        let blobs = pool::blobs(MemoryKv::default().into_dyn(), "test").unwrap();
        let mut wanted = Vec::new();
        // The first, middle and last hits have no local files. A zero-byte
        // miss still counts, and a longer miss must move ahead of it.
        for (i, bytes) in [b"a".as_slice(), b"", b"b", b"ccc", b"dd", b"e"]
            .into_iter()
            .enumerate()
        {
            let name = i.to_string();
            let path = dir.path().join(&name);
            let cid = Sha256::of(bytes);
            fs::write(&path, bytes).unwrap();
            if bytes.len() == 1 {
                blobs.put_file_of_len(&cid, &path, 1).unwrap();
                fs::remove_file(path).unwrap();
            }
            wanted.push((name, cid));
        }
        let plan = |width| {
            plan_uploads(
                |cid| blobs.has(cid),
                dir.path(),
                wanted.clone(),
                width,
                false,
            )
        };
        assert!(plan(0).is_err());
        let (mut files, slow) = plan(3).unwrap();
        assert_eq!(
            files.artifacts,
            [wanted[1].clone(), wanted[3].clone(), wanted[4].clone()]
        );
        assert_eq!(
            upload_artifacts(&blobs, dir.path(), &mut files, slow, true).unwrap(),
            (3, 5)
        );
        let (retry, _) = plan(1).unwrap();
        assert!(retry.artifacts.is_empty() && retry.order.is_empty());
    }

    #[test]
    fn parallel_length_checks_keep_miss_order_and_store_error_priority() {
        let dir = tempfile::tempdir().unwrap();
        let wanted = (0..259u32)
            .map(|i| (format!("{i:016x}.ir"), Sha256::of(&i.to_le_bytes())))
            .collect::<Vec<_>>();
        // Mix long runs of hits with consecutive misses.
        // Hits have no local file and must not require one.
        let misses = [0, 63, 64, 129, 258];
        let has = |cid: &Sha256| Ok(!misses.iter().any(|&i| wanted[i].1 == *cid));
        for i in misses {
            fs::write(dir.path().join(&wanted[i].0), vec![0; i]).unwrap();
        }
        let (files, slow) = plan_uploads(has, dir.path(), wanted.clone(), 4, false).unwrap();
        assert!(!slow);
        assert_eq!(files.artifacts.len(), misses.len());
        assert_eq!(files.order.len(), misses.len());
        for (file, i) in files.order.iter().zip(misses) {
            assert_eq!(files.artifacts[file.index], wanted[i]);
            assert_eq!(file.bytes, i as u64);
            assert!(file.probed);
        }
        fs::remove_file(dir.path().join(&wanted[0].0)).unwrap();
        let fail_last = |cid: &Sha256| {
            if *cid == wanted[258].1 {
                return Err(invalid("last probe failed"));
            }
            has(cid)
        };
        assert!(matches!(
            plan_uploads(fail_last, dir.path(), wanted.clone(), 4, false),
            Err(Error::Invalid { message }) if message == "last probe failed"
        ));
        assert!(matches!(
            plan_uploads(has, dir.path(), wanted.clone(), 4, false),
            Err(Error::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound
        ));
    }

    #[test]
    fn cold_probes_skip_only_unsampled_small_unique_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut wanted = (0..260u32)
            .map(|i| {
                let name = i.to_string();
                fs::write(dir.path().join(&name), i.to_le_bytes()).unwrap();
                (name, Sha256::of(&i.to_le_bytes()))
            })
            .collect::<Vec<_>>();
        // An alias of a sampled CID must still see the same pre-upload state.
        wanted[64].1 = wanted[0].1;
        for (i, len) in [(65, SMALL_BYTES), (66, SMALL_BYTES + 1)] {
            fs::write(dir.path().join(i.to_string()), vec![0; len as usize]).unwrap();
        }
        let calls = AtomicUsize::new(0);
        let check = |_: &Sha256| {
            calls.fetch_add(1, Ordering::Relaxed);
            thread::sleep(Duration::from_millis(5));
            Ok(false)
        };
        let (files, slow) =
            plan_uploads(check, dir.path(), wanted.clone(), BUCKET_UPLOADS, true).unwrap();
        assert!(slow);
        assert_eq!(calls.swap(0, Ordering::Relaxed), 66);
        assert_eq!(files.order.len(), wanted.len());
        for (i, file) in files.order.iter().enumerate() {
            assert_eq!(file.probed, i <= 64 || i == 66);
        }
        // A fallback probe per uploader would exceed this limit.
        let (files, _) = plan_uploads(check, dir.path(), wanted, BUCKET_UPLOADS - 1, true).unwrap();
        assert_eq!(calls.into_inner(), 260);
        assert!(files.order.iter().all(|f| f.probed));
    }

    #[test]
    fn conditional_uploads_count_creates_and_observed_misses_not_hits() {
        use covalence_kv_memory::MemoryKv;

        let dir = tempfile::tempdir().unwrap();
        let blobs = pool::blobs(MemoryKv::default().into_dyn(), "test").unwrap();
        for bytes in [b"".as_slice(), b"content"] {
            let path = dir.path().join("artifact");
            fs::write(&path, bytes).unwrap();
            let len = bytes.len() as u64;
            let mut files = Uploads {
                artifacts: vec![("artifact".into(), Sha256::of(bytes))],
                order: vec![Upload {
                    index: 0,
                    bytes: len,
                    probed: false,
                }],
            };
            assert_eq!(
                upload_artifacts(&blobs, dir.path(), &mut files, true, false).unwrap(),
                (1, len)
            );
            assert_eq!(
                upload_artifacts(&blobs, dir.path(), &mut files, true, false).unwrap(),
                (0, 0)
            );
            // A prior HEAD miss racing a writer still counts as an upload.
            files.order[0].probed = true;
            assert_eq!(
                upload_artifacts(&blobs, dir.path(), &mut files, true, false).unwrap(),
                (1, len)
            );
            // Once a hit is known, check first and don't open a held file.
            files.order[0].probed = false;
            fs::remove_file(path).unwrap();
            assert_eq!(
                upload_artifacts(&blobs, dir.path(), &mut files, true, true).unwrap(),
                (0, 0)
            );
            assert!(upload_artifacts(&blobs, dir.path(), &mut files, true, false).is_err());
        }
    }

    #[test]
    fn a_known_artifact_keeps_its_cid_unread_and_a_missing_one_still_fails() {
        let dir = tempfile::tempdir().unwrap();
        let artifacts = dir.path().join("artifacts");
        fs::create_dir_all(&artifacts).unwrap();
        fs::write(artifacts.join("00000000000000a1.olean"), "a").unwrap();
        fs::write(artifacts.join("8ef1a9e2e9f4162f.olean"), "b").unwrap();
        let mapping = dir.path().join("demo.jsonl");
        fs::write(
            &mapping,
            "\"2026-03-17\"\n[\"000000000000000a\",\"00000000000000a1.olean\"]\n[\"000000000000000b\",\"8ef1a9e2e9f4162f.olean\"]\n",
        )
        .unwrap();
        // A CID the file's bytes do not have: kept, so the file is not read.
        let (other, _) = blobs::hash_file(&mapping).unwrap();
        let known = HashMap::from([("00000000000000a1.olean".to_owned(), other)]);
        let entries = Mapping::recorded(&mapping, &artifacts)
            .unwrap()
            .entries(&known)
            .unwrap();
        assert_eq!(
            entries["000000000000000a"].artifacts["00000000000000a1.olean"],
            other
        );
        let (b, _) = blobs::hash_file(&artifacts.join("8ef1a9e2e9f4162f.olean")).unwrap();
        assert_eq!(
            entries["000000000000000b"].artifacts["8ef1a9e2e9f4162f.olean"],
            b
        );
        fs::remove_file(artifacts.join("00000000000000a1.olean")).unwrap();
        assert!(Mapping::recorded(&mapping, &artifacts).is_err());
        let partial = Mapping::upstream(&mapping, &artifacts)
            .unwrap()
            .entries(&known)
            .unwrap();
        assert_eq!(partial.len(), 1);
        assert_eq!(partial["000000000000000b"], entries["000000000000000b"]);
    }

    #[test]
    fn pinned_rows_can_replace_or_undo_changes_without_losing_parent_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let name = "0000000000000001.art";
        fs::write(root.join(name), "present").unwrap();
        let first = Sha256::of(b"first");
        let last = Sha256::of(b"last");
        let linked = |cid| Entry {
            output: "1".into(),
            artifacts: BTreeMap::from([(name.to_owned(), cid)]),
        };
        let scalar = |output: &str| Entry {
            output: output.into(),
            artifacts: BTreeMap::new(),
        };
        let input = |i: usize| format!("{i:016x}");
        let parent = BTreeMap::from([
            (input(1), linked(first)),
            (input(2), linked(last)),
            (input(3), scalar("null")),
            (input(4), scalar("null")),
        ]);
        let write = |file: &str, rows: &[(usize, &str)]| {
            let mut text = format!("\"{}\"\n", mapping::SCHEMA);
            for &(i, data) in rows {
                text.push_str(&format!("[\"{}\",{data}]\n", input(i)));
            }
            fs::write(root.join(file), text).unwrap();
            root.join(file)
        };
        let a = write("a", &[(2, "null"), (3, "1"), (4, "1"), (5, "1"), (6, "1")]);
        let b = write("b", &[(3, "null"), (5, "[1,2]"), (6, "false")]);
        let record = write("record", &[(1, "1"), (4, "null"), (6, "true")]);
        let cas = covalence_cas_memory::MemoryCas::default().into_dyn();
        let base = pool::build(cas.clone(), &parent).unwrap();
        let temporary = write("temporary", &[(3, "1")]);
        let undo = write("undo", &[(3, "null")]);
        let parent = pool::pin_entries(&base).unwrap();
        let (parent, changed) =
            pinned_entries(parent, [temporary].into_iter(), &undo, root).unwrap();
        assert!(!changed);
        let (rows, changed) = pinned_entries(parent, [a, b].into_iter(), &record, root).unwrap();
        assert!(changed);
        let rows = pool::entries(&pool::build_pin(cas, &rows).unwrap()).unwrap();
        assert_eq!(
            rows,
            BTreeMap::from([
                // Same descriptor as the parent, but its last link wins even
                // though the first snapshot replaced that link's original row.
                (input(1), linked(last)),
                (input(2), scalar("null")),
                (input(3), scalar("null")), // undone by the second snapshot
                (input(4), scalar("null")), // undone by the recording
                (input(5), linked(last)),   // incomplete second row contributes nothing
                (input(6), scalar("true")),
            ])
        );
    }

    #[test]
    fn sparse_edits_match_a_full_rebuild_including_the_last_parent_cid() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("record");
        let name = "0000000000000001.art";
        fs::write(dir.path().join(name), "already held").unwrap();
        let key = |i: usize| format!("{i:016x}");
        let link = |cid| Entry {
            output: format!("\"{name}\""),
            artifacts: BTreeMap::from([(name.to_owned(), cid)]),
        };
        let last = Sha256::of(b"last");
        let mut rows: BTreeMap<_, _> = (0..4096)
            .map(|i| {
                (
                    key(i),
                    Entry {
                        output: "null".into(),
                        artifacts: BTreeMap::new(),
                    },
                )
            })
            .collect();
        rows.insert(key(0), link(Sha256::of(b"first")));
        rows.insert(key(4095), link(last));
        let cas = covalence_cas_memory::MemoryCas::default().into_dyn();
        let parent = pool::build(cas.clone(), &rows).unwrap();
        let mut data = format!("\"{}\"\n", mapping::SCHEMA);
        for i in [4096, 0, 2050] {
            data.push_str(&format!("[\"{}\",\"{name}\"]\n", key(i)));
            rows.insert(key(i), link(last));
        }
        fs::write(&file, data).unwrap();
        let edit = |tree: &LexiconTree| sparse_pin(tree, Mapping::recorded(&file, dir.path()));
        let (inputs, updated) = edit(&parent).unwrap();
        let tree = updated.unwrap();
        assert!(inputs.keys().eq(rows.keys()));
        assert_eq!(tree.root(), pool::build(cas.clone(), &rows).unwrap().root());
        assert!(edit(&tree).unwrap().1.is_none());

        // A malformed unrequested link must fail even if the recording is bad too.
        rows.get_mut(&key(4000))
            .unwrap()
            .artifacts
            .insert("bad".into(), last);
        let bad = pool::build(cas, &rows).unwrap();
        let rejected = || {
            assert!(
                edit(&bad)
                    .unwrap_err()
                    .to_string()
                    .contains("malformed revision map entry")
            )
        };
        rejected();
        fs::write(&file, "not JSON").unwrap();
        rejected();
    }

    #[test]
    fn an_unchanged_pin_still_publishes_modules_and_checks_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let project = Project {
            root: root.into(),
            record: root.join("record"),
            repository: "example/demo".into(),
            workspace: String::new(),
            lean: Default::default(),
        };
        let package = Package {
            name: "dep".into(),
            dir: PathBuf::new(),
            source: Source::Git {
                repository: "example/dep".into(),
                commit: "a".repeat(40),
            },
        };
        let kv = covalence_kv_memory::MemoryKv::default().into_dyn();
        let local = Local::at(root.into()).unwrap();
        let publisher = Publisher {
            project: &project,
            kv: &*kv,
            remote: &pool::store(kv.clone(), "t").unwrap(),
            blobs: &pool::blobs(kv.clone(), "t").unwrap(),
            probe_workers: 1,
            bucket: false,
            local: &local,
            scope: "t",
            pins: BTreeSet::new(),
            artifacts: root,
        };
        let name = format!("{:016x}.art", crate::lake_hash::of(b"body"));
        fs::write(root.join(&name), b"body").unwrap();
        let file = project.mapping("dep");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            file,
            format!(
                "\"{}\"\n[\"0000000000000001\",\"{name}\"]\n",
                mapping::SCHEMA
            ),
        )
        .unwrap();
        let publish = || publish_package(&publisher, &package);
        let first = publish().unwrap().unwrap();
        let modules = project.modules("dep");
        fs::create_dir_all(modules.parent().unwrap()).unwrap();
        let index = br#"{"modules":{"Dep":"0000000000000001"}}"#;
        fs::write(modules, index).unwrap();
        assert!(publish().unwrap().is_none());
        let key = project.modules_key("t", &package, &first.commit).unwrap();
        let bytes = kv.get(key.as_bytes()).unwrap().unwrap();
        assert_eq!(zstd::decode_all(&bytes[..]).unwrap(), index);
        fs::remove_file(root.join(name)).unwrap();
        assert!(publish().err().unwrap().to_string().contains("is missing"));
    }

    #[test]
    fn fresh_pin_links_require_each_full_name_even_past_the_suffix_limit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("record");
        let bytes = b"shared contents";
        let hash = format!("{:016x}", crate::lake_hash::of(bytes));
        let mut names = vec![hash.clone(), format!("{hash}.olean.private")];
        names.extend((0..40).map(|i| format!("{hash}.part{i:02}")));
        let mut text = format!("\"{}\"\n", mapping::SCHEMA);
        for (i, name) in names.iter().enumerate() {
            fs::write(root.join(name), bytes).unwrap();
            text.push_str(&format!("[\"{i:016x}\",\"{name}\"]\n"));
        }
        fs::write(&path, text).unwrap();
        let read = || {
            Mapping::upstream(&path, root)
                .unwrap()
                .entries(&HashMap::new())
        };
        let rows = read().unwrap();
        assert_eq!(rows.len(), names.len());
        for (row, name) in rows.values().zip(&names) {
            assert_eq!(
                row.artifacts,
                BTreeMap::from([(name.clone(), Sha256::of(bytes))])
            );
        }
        // A sibling with the same hash must not fill an absent link or
        // prevent a present one from being checked against its bytes.
        let last = root.join(names.last().unwrap());
        fs::remove_file(&last).unwrap();
        let rows = read().unwrap();
        assert_eq!(rows.len(), names.len() - 1);
        assert!(!rows.contains_key(&format!("{:016x}", names.len() - 1)));
        fs::write(&last, b"corrupt").unwrap();
        assert!(
            read()
                .unwrap_err()
                .to_string()
                .contains("holds other bytes")
        );
    }

    #[test]
    fn an_earlier_snapshot_cannot_supply_a_known_cid_to_the_recording() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let name = format!("{:016x}.ir", crate::lake_hash::of(b"good"));
        let artifact = root.join(&name);
        fs::write(&artifact, "good").unwrap();
        let record = root.join("record");
        fs::write(
            &record,
            format!(
                "\"{}\"\n[\"0000000000000001\",\"{name}\"]\n",
                mapping::SCHEMA
            ),
        )
        .unwrap();
        // Replace the bytes after the first snapshot has been checked.
        let snapshots = [record.clone(), root.join("absent")]
            .into_iter()
            .inspect(|path| {
                if path != &record {
                    fs::write(&artifact, "evil").unwrap();
                }
            });
        let snapshots = snapshots.filter(|path| path.is_file());
        let error = pinned_entries(BTreeMap::new(), snapshots, &record, root).unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("{name} holds other bytes"))
        );
    }

    #[test]
    fn recorded_files_are_checked_in_input_order_after_the_last_row_parses() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record.jsonl");
        let mut text = format!("\"{}\"\n", mapping::SCHEMA);
        // Descending inputs; missing names on both sides of a batch boundary.
        for i in (0..513).rev() {
            let file = match i {
                95 | 96 | 512 => i,
                _ => 0,
            };
            text.push_str(&format!("[\"{i:016x}\",{file}]\n"));
        }
        let check = || Mapping::recorded(&path, dir.path()).map(|_| ());
        fs::write(&path, format!("{text}[\"ffffffffffffffff\",\"../bad\"]\n")).unwrap();
        assert_eq!(
            check().unwrap_err().to_string(),
            "invalid artifact filename"
        );
        fs::write(&path, text).unwrap();
        for missing in [0, 95, 96, 512] {
            let file = dir.path().join(format!("{missing:016x}.art"));
            assert_eq!(
                check().unwrap_err().to_string(),
                format!("artifact {} is missing", file.display())
            );
            fs::write(file, b"present").unwrap();
        }
        check().unwrap();
    }

    fn narrow_summary<'a>(
        parent: &'a LexiconTree,
        target: &LexiconTree,
    ) -> Result<NarrowParent<'a>> {
        let rows = pool::entries(target)?
            .into_iter()
            .map(|(input, entry)| {
                (
                    input,
                    mapping::Row::with_files(entry.output, entry.artifacts.into_keys().collect()),
                )
            })
            .collect();
        let (_, summary) = NarrowParent::scan(parent, &rows)?;
        Ok(summary)
    }

    #[test]
    fn narrow_upload_matches_the_diff_even_when_the_last_removal_supplies_a_cid() {
        use covalence_cas_memory::MemoryCas;

        let cas = MemoryCas::default().into_dyn();
        let row = |i: u64, suffix: &str, bytes: &[u8]| {
            let name = format!("0000000000000000.{suffix}");
            (
                format!("{i:016x}"),
                Entry {
                    output: format!("\"{name}\""),
                    artifacts: BTreeMap::from([(name, Sha256::of(bytes))]),
                },
            )
        };
        let mut old = BTreeMap::from([
            row(1, "a", b"changed"),
            row(2, "b", b"unchanged"),
            row(9, "z", b"removed"),
        ]);
        let target = pool::build(
            cas.clone(),
            &BTreeMap::from([
                row(1, "a", b"first"),
                row(2, "b", b"unchanged"),
                row(3, "c", b"unchanged"),
                row(4, "a", b"last eligible"),
                row(5, "a", b"removed"),
                row(6, "d", b"changed"),
            ]),
        )
        .unwrap();
        let parent = pool::build(cas.clone(), &old).unwrap();
        let expected = pool::upload_plan(Some(&parent), &target).unwrap();
        assert_eq!(expected.artifacts.len(), 2);
        for saturated in [false, true] {
            let mut summary = narrow_summary(&parent, &target).unwrap();
            if saturated {
                // A filter hit must not hide a new CID or count a link
                // supplied only by the unchanged input as replaced.
                for range in &mut summary.ranges {
                    range.bits.fill(u64::MAX);
                }
            }
            let plan = summary.upload(&target).unwrap();
            assert_eq!(plan.changed, expected.changed);
            assert_eq!(plan.artifacts, expected.artifacts);
        }

        old.insert("ffffffffffffffff".into(), row(0, "../bad", b"late").1);
        let bad = pool::build(cas, &old).unwrap();
        assert!(narrow_summary(&bad, &target).is_err());
        assert!(narrow_summary(&parent, &bad).is_err());
    }

    #[test]
    fn narrow_upload_confirms_aliases_across_range_boundaries() {
        use covalence_cas_memory::MemoryCas;

        let cas = MemoryCas::default().into_dyn();
        let row = |i: u64, suffix: &str| {
            let name = format!("{i:016x}.{suffix}");
            (
                format!("{i:016x}"),
                Entry {
                    output: format!("\"{name}\""),
                    artifacts: BTreeMap::from([(name, Sha256::of(&i.to_le_bytes()))]),
                },
            )
        };
        let old = (0..4097).map(|i| row(i, "art")).collect();
        let parent = pool::build(cas.clone(), &old).unwrap();
        // Hit the end of one range, the start of the next, and the last
        // partial range. Only the extra row has genuinely new content.
        let new = [255, 256, 4096, 4097].map(|i| row(i, "ir"));
        let target = pool::build(cas, &BTreeMap::from(new)).unwrap();
        let expected = pool::upload_plan(Some(&parent), &target).unwrap();
        assert_eq!(expected.artifacts.len(), 1);
        for false_hits in [0, 1, 17] {
            let mut summary = narrow_summary(&parent, &target).unwrap();
            assert_eq!(summary.ranges.len(), 17);
            // Force an unrelated hit before the last real alias, then
            // force enough hits to fall back to the streaming walk.
            for range in summary.ranges.iter_mut().take(false_hits) {
                range.bits.fill(u64::MAX);
            }
            let plan = summary.upload(&target).unwrap();
            assert_eq!(plan.changed, expected.changed);
            assert_eq!(plan.artifacts, expected.artifacts);
        }
    }

    #[test]
    fn repository_plans_check_the_actual_target_before_reusing_a_large_parent_scan() {
        use covalence_cas_memory::MemoryCas;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("demo.jsonl");
        let name = "0000000000000001.art";
        fs::write(dir.path().join(name), "known").unwrap();
        let cas = MemoryCas::default().into_dyn();
        let old = (0_u64..8192)
            .map(|i| {
                (
                    format!("{i:016x}"),
                    Entry {
                        output: "1".into(),
                        artifacts: BTreeMap::from([(
                            name.to_owned(),
                            Sha256::of(&i.to_le_bytes()),
                        )]),
                    },
                )
            })
            .collect();
        let parent = pool::build(cas.clone(), &old).unwrap();
        // Numeric descriptors use the last binding, in the final input.
        // A recording above 64 KiB can still replace most of this parent.
        for count in [1024, 1025] {
            let mut text = format!("\"{}\"\n", mapping::SCHEMA);
            for i in 8192 - count..8192 {
                text.push_str(&format!("[\"{i:016x}\",{:>48}]\n", 1));
            }
            assert!(text.len() > 64 * 1024);
            fs::write(&path, text).unwrap();
            let (entries, summary) = repository_plan(&path, dir.path(), Some(&parent)).unwrap();
            assert_eq!(summary.is_some(), count == 1024);
            let target = entries.build(cas.clone()).unwrap();
            let expected = pool::upload_plan(Some(&parent), &target).unwrap();
            assert_eq!(expected.changed, count - 1);
            assert_eq!(
                expected.artifacts,
                vec![(name.to_owned(), Sha256::of(&8191_u64.to_le_bytes()))]
            );
            if let Some(summary) = summary {
                let plan = summary.upload(&target).unwrap();
                assert_eq!(plan.changed, expected.changed);
                assert_eq!(plan.artifacts, expected.artifacts);
            }
        }
    }

    #[test]
    fn a_repository_checks_the_whole_parent_and_uses_the_last_link_per_name() {
        use covalence_cas_memory::MemoryCas;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("demo.jsonl");
        let name = "0000000000000001.art";
        let mut recording = format!("\"{}\"\n", mapping::SCHEMA);
        let mut entries = BTreeMap::new();
        for i in 0_u64..1024 {
            let input = format!("{i:016x}");
            recording.push_str(&format!("[\"{input}\",1]\n"));
            entries.insert(
                input,
                Entry {
                    output: "1".into(),
                    artifacts: BTreeMap::from([(name.to_owned(), Sha256::of(&i.to_le_bytes()))]),
                },
            );
        }
        fs::write(&path, recording).unwrap();
        fs::write(dir.path().join(name), "known").unwrap();
        let cas = MemoryCas::default().into_dyn();
        let parent = pool::build(cas.clone(), &entries).unwrap();
        let rows = repository_entries(&path, dir.path(), Some(&parent)).unwrap();
        let (narrow, summary) = narrow_entries(&path, dir.path(), &parent).unwrap();
        let built = rows.build(cas.clone()).unwrap();
        assert_eq!(narrow.build(cas.clone()).unwrap().root(), built.root());
        // Only the last binding is unchanged. Its CID is not supplied by
        // any of the 1023 rows which the new recording replaces.
        let plan = summary.upload(&built).unwrap();
        assert_eq!(plan.changed, 1023);
        assert_eq!(
            plan.artifacts,
            vec![(name.to_owned(), Sha256::of(&1023_u64.to_le_bytes()))]
        );
        let rows = pool::entries(&built).unwrap();
        assert_eq!(rows.len(), 1024);
        let last = Sha256::of(&1023_u64.to_le_bytes());
        assert!(rows.values().all(|row| row.artifacts[name] == last));

        fs::remove_file(dir.path().join(name)).unwrap();
        let publish = |parent| {
            repository_entries(&path, dir.path(), Some(parent))
                .unwrap_err()
                .to_string()
        };
        assert!(publish(&parent).contains("is missing"));
        // Even with a local failure, a malformed late link takes precedence.
        entries
            .last_entry()
            .unwrap()
            .get_mut()
            .artifacts
            .insert("../bad".into(), last);
        let bad = pool::build(cas, &entries).unwrap();
        assert!(publish(&bad).contains("malformed revision map entry"));
        assert_eq!(
            narrow_entries(&path, dir.path(), &bad)
                .unwrap_err()
                .to_string(),
            publish(&bad)
        );
    }

    #[test]
    fn repository_recordings_match_materialized_entries_across_suffixes_and_new_links() {
        use covalence_cas_memory::MemoryCas;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recording");
        let mut text = format!("\"{}\"\n", mapping::SCHEMA);
        let mut known = HashMap::new();
        let mut parent = BTreeMap::new();
        // One hash, including its bare spelling, aliases in a single row,
        // multipart suffixes and more extensions than the grouped fast path.
        let mut names = vec![
            "ffffffffffffffff".to_owned(),
            "ffffffffffffffff.olean.private".to_owned(),
        ];
        names.extend((0..80).map(|i| format!("ffffffffffffffff.part{i}")));
        for (i, name) in names.iter().enumerate().rev() {
            let cid = Sha256::of(name.as_bytes());
            fs::write(dir.path().join(name), "already published").unwrap();
            known.insert(name.clone(), cid);
            parent.insert(
                format!("{i:016x}"),
                Entry {
                    output: format!("\"{name}\""),
                    artifacts: BTreeMap::from([(name.clone(), cid)]),
                },
            );
            text.push_str(&format!(
                "[\"{i:016x}\",[\"{name}\",\"ffffffffffffffff.alias\"]]\n"
            ));
        }
        let new = format!("{:016x}.part79", crate::lake_hash::of(b"new"));
        fs::write(dir.path().join(&new), b"new").unwrap();
        text.push_str(&format!("[\"a000000000000001\",\"{new}\"]\n[\"a000000000000002\",[\"{new}\",\"ffffffffffffffff\"]]\n[\"a000000000000003\",null]\n"));
        fs::write(&path, text).unwrap();
        let cas = MemoryCas::default().into_dyn();
        let base = pool::build(cas.clone(), &parent).unwrap();
        let reference = Mapping::recorded(&path, dir.path())
            .unwrap()
            .entries(&known)
            .unwrap();
        let expected = pool::build(cas.clone(), &reference).unwrap();
        let actual = repository_entries(&path, dir.path(), Some(&base))
            .unwrap()
            .build(cas)
            .unwrap();
        assert_eq!(actual.root(), expected.root());
        assert_eq!(pool::entries(&actual).unwrap(), reference);
        fs::write(dir.path().join(&new), b"bad").unwrap();
        assert!(
            repository_entries(&path, dir.path(), Some(&base))
                .unwrap_err()
                .to_string()
                .contains("holds other bytes")
        );
    }

    #[test]
    fn a_replaced_artifact_directory_cannot_supply_known_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("demo.jsonl");
        let artifacts = dir.path().join("artifacts");
        fs::create_dir(&artifacts).unwrap();
        let name = "0000000000000001.art";
        fs::write(artifacts.join(name), "known").unwrap();
        let mut recording = format!("\"{}\"\n", mapping::SCHEMA);
        for i in 0..64 {
            recording.push_str(&format!("[\"{i:016x}\",1]\n"));
        }
        fs::write(&path, recording).unwrap();
        let rows = Mapping::recorded(&path, &artifacts).unwrap();
        let recording = Mapping::recorded(&path, &artifacts).unwrap();
        fs::rename(&artifacts, dir.path().join("old")).unwrap();
        fs::create_dir(&artifacts).unwrap();
        let known = HashMap::from([(name.to_owned(), Sha256::of(b"known"))]);
        assert!(rows.entries(&known).is_err());
        assert!(
            recording
                .repository(ArtifactLinks::default())
                .unwrap_err()
                .to_string()
                .contains("directory changed")
        );
    }

    #[test]
    fn sparse_snapshots_still_check_possible_hits_and_require_recorded_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.jsonl");
        let root = dir.path().join("artifacts");
        fs::create_dir(&root).unwrap();
        let mut text = format!("\"{}\"\n", mapping::SCHEMA);
        for i in 0..1024 {
            text.push_str(&format!("[\"{i:016x}\",{i}]\n"));
        }
        text.push_str(
            r#"["0000000000000400",null]
["0000000000000401",[4,1024]]
"#,
        );
        fs::write(&path, text).unwrap();
        let cid = Sha256::of(b"parent");
        let known = [0, 1, 2, 3, 4, 1023]
            .map(|n| (format!("{n:016x}.art"), cid))
            .into();
        fs::write(root.join("0000000000000001.olean"), b"alias").unwrap();
        fs::create_dir(root.join("0000000000000002.art")).unwrap();
        std::os::unix::fs::symlink("target", root.join("0000000000000003.art")).unwrap();
        fs::write(root.join("0000000000000004.art"), b"known").unwrap();
        let read = || Mapping::upstream(&path, &root).unwrap().entries(&known);
        let rows = read().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.contains_key("0000000000000400"));
        assert_eq!(rows["0000000000000004"].artifacts.len(), 1);
        assert!(Mapping::recorded(&path, &root).is_err());

        fs::write(root.join("target"), b"present").unwrap();
        fs::write(root.join("00000000000003ff.art"), b"known").unwrap();
        let rows = read().unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(
            rows["0000000000000003"].artifacts["0000000000000003.art"],
            cid
        );
        assert!(rows.contains_key("00000000000003ff"));
        // A hit must be hashed even in an incomplete row.
        fs::remove_file(root.join("0000000000000004.art")).unwrap();
        fs::write(root.join("0000000000000400.art"), b"corrupt").unwrap();
        assert!(
            read()
                .unwrap_err()
                .to_string()
                .contains("holds other bytes")
        );
    }

    #[test]
    fn sparse_snapshot_discards_only_wholly_absent_rows_after_validation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.jsonl");
        let root = dir.path().join("artifacts");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("0000000000000001.art"), b"known").unwrap();
        let mut text = format!("\"{}\"\n", mapping::SCHEMA);
        for i in 0..4096 {
            text.push_str(&format!("[\"{i:016x}\",\"{i:016x}.art\"]\n"));
        }
        text.push_str(
            r#"["0000000000001000",null]
["0000000000001001",[2,3,4,5,6,7,8,9,1]]
["0000000000001002",[2,3,4,5,6,7,8,9,10]]
"#,
        );
        fs::write(&path, &text).unwrap();
        let read = || Mapping::upstream(&path, &root);
        let snapshot = read().unwrap();
        assert_eq!(snapshot.rows.len(), 3);
        assert!(snapshot.rows.contains_key("0000000000001001"));
        let known = HashMap::from([("0000000000000001.art".to_owned(), Sha256::of(b"known"))]);
        let entries = snapshot.entries(&known).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries.contains_key("0000000000001000"));
        assert!(entries.contains_key("0000000000000001"));

        // A skipped row must still participate in duplicate detection, in
        // either order. Even a late invalid alias must fail the whole read.
        for tail in [
            r#"["0000000000000000",0]"#,
            r#"["0000000000000000",1]"#,
            r#"["0000000000000001",0]"#,
            r#"["0000000000001003",[2,"0000000000000002.bad/"]]"#,
        ] {
            fs::write(&path, format!("{text}{tail}\n")).unwrap();
            assert!(read().is_err(), "{tail}");
        }

        fs::write(&path, text).unwrap();
        let detached = read().unwrap();
        fs::rename(&root, dir.path().join("old")).unwrap();
        fs::create_dir(&root).unwrap();
        assert!(
            detached
                .entries(&known)
                .unwrap_err()
                .to_string()
                .contains("directory changed")
        );
    }

    #[test]
    fn snapshot_listings_require_an_unambiguous_complete_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("ABCDEF0123456789.ext"), []).unwrap();
        assert!(
            snapshot_prefixes(root, 1024)
                .unwrap()
                .contains(b"abcdef0123456789")
        );
        let other = root.join("é");
        fs::write(&other, []).unwrap();
        assert!(snapshot_prefixes(root, 1024).is_none());
        fs::remove_file(other).unwrap();
        for i in 0..512 {
            fs::write(root.join(i.to_string()), []).unwrap();
        }
        assert!(snapshot_prefixes(root, 1024).is_none());
    }

    #[test]
    fn snapshot_probes_follow_full_names_across_uneven_batches() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("snapshot.jsonl");
        let mut text = format!("\"{}\"\n", mapping::SCHEMA);
        for i in 0..513 {
            let output = match i {
                63 => "[1,2]",
                64 => r#"[1,"0000000000000002.olean"]"#,
                127 => "3",
                128 => "2",
                512 => "[2,4]",
                _ => "null",
            };
            text.push_str(&format!("[\"{i:016x}\",{output}]\n"));
        }
        fs::write(&path, text).unwrap();
        let cid = Sha256::of(b"parent");
        let known = HashMap::from([
            ("0000000000000001.art".to_owned(), cid),
            ("0000000000000002.art".to_owned(), cid),
            ("0000000000000002.olean".to_owned(), cid),
            ("0000000000000003.art".to_owned(), cid),
        ]);
        fs::write(root.join("0000000000000001.art"), b"known").unwrap();
        let target = root.join("target");
        std::os::unix::fs::symlink("target", root.join("0000000000000002.art")).unwrap();
        fs::create_dir(root.join("0000000000000003.art")).unwrap();
        fs::write(root.join("0000000000000002.olean"), b"alias").unwrap();
        let read = || Mapping::upstream(&path, root).unwrap().entries(&known);
        let partial = read().unwrap();
        assert_eq!(partial.len(), 509);
        assert_eq!(partial["0000000000000040"].artifacts.len(), 2);
        fs::write(root.join("0000000000000004.art"), b"corrupt").unwrap();
        assert!(
            read()
                .unwrap_err()
                .to_string()
                .contains("0000000000000004.art holds other bytes")
        );
        fs::remove_file(root.join("0000000000000004.art")).unwrap();
        fs::write(target, b"present").unwrap();
        let refreshed = read().unwrap();
        assert_eq!(refreshed.len(), 511);
        for input in ["000000000000003f", "0000000000000080"] {
            assert_eq!(refreshed[input].artifacts["0000000000000002.art"], cid);
        }
    }

    #[test]
    fn a_partial_mapping_checks_shared_files_even_in_incomplete_rows() {
        let dir = tempfile::tempdir().unwrap();
        let artifacts = dir.path();
        let mapping = artifacts.join("demo.jsonl");
        let known = HashMap::from([("0000000000000001.art".to_owned(), Sha256::of(b"known"))]);
        let name = format!("{:016x}.olean", crate::lake_hash::of(b"shared"));
        fs::write(artifacts.join(&name), b"shared").unwrap();
        fs::write(artifacts.join("0000000000000001.art"), b"known").unwrap();
        fs::write(
            &mapping,
            format!(
                r#""2026-03-17"
["000000000000000a",[1,"{name}"]]
["000000000000000b",[2,"{name}",3]]
["000000000000000c","{name}"]
"#
            ),
        )
        .unwrap();
        let entries = Mapping::upstream(&mapping, artifacts)
            .unwrap()
            .entries(&known)
            .unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries["000000000000000a"].artifacts["0000000000000001.art"],
            Sha256::of(b"known")
        );
        for input in ["000000000000000a", "000000000000000c"] {
            assert_eq!(entries[input].artifacts[&name], Sha256::of(b"shared"));
        }
        // Even an artifact named only by an incomplete row must check out.
        fs::write(artifacts.join("0000000000000003.art"), b"wrong").unwrap();
        let error = Mapping::upstream(&mapping, artifacts)
            .unwrap()
            .entries(&known)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("0000000000000003.art holds other bytes")
        );
    }

    #[test]
    fn a_directory_pool_holds_each_key_as_a_file_and_never_replaces_a_created_one() {
        let directory = tempfile::tempdir().unwrap();
        let pool = directory_pool(directory.path().to_owned());
        let key = b"lake/linux-x86_64/s/out/demo/0123456789abcdef.json";
        assert_eq!(pool.get(key).unwrap(), None);
        assert!(!pool.exists(key).unwrap());
        assert!(pool.put_new(key, Bytes::from_static(b"first")).unwrap());
        // The loser of a create leaves the winner's value, whole.
        assert!(!pool.put_new(key, Bytes::from_static(b"second")).unwrap());
        assert!(!pool.put_new_from(key, &mut &b"third"[..], 5).unwrap());
        assert_eq!(pool.get(key).unwrap().unwrap().as_ref(), b"first");
        assert_eq!(pool.size(key).unwrap(), Some(5));
        let mut read = Vec::new();
        assert_eq!(pool.get_to(key, &mut read).unwrap(), Some(5));
        assert_eq!(read, b"first");
        // A pointer is replaced, as in a bucket.
        let pointer = b"lake/linux-x86_64/s/rev/o/r/pointer";
        pool.put(pointer, Bytes::from_static(b"one")).unwrap();
        pool.put_from(pointer, &mut &b"two, and more"[..], 3)
            .unwrap();
        assert_eq!(pool.get(pointer).unwrap().unwrap().as_ref(), b"two");
        // The folder of other keys holds no value.
        assert_eq!(pool.get(b"lake/linux-x86_64/s/out/demo").unwrap(), None);
        assert!(!pool.exists(b"lake/linux-x86_64").unwrap());
        // A reader that ends early stores nothing, not even a staged file.
        let short = b"lake/short";
        assert!(pool.put_new_from(short, &mut &b"abc"[..], 4).is_err());
        assert!(pool.put_from(short, &mut &b"abc"[..], 4).is_err());
        assert_eq!(
            files(directory.path()),
            BTreeMap::from([
                (str::from_utf8(key).unwrap().to_owned(), b"first".to_vec()),
                (str::from_utf8(pointer).unwrap().to_owned(), b"two".to_vec()),
            ])
        );
    }

    #[test]
    fn large_pool_transfers_respect_source_and_destination_boundaries() {
        let directory = tempfile::tempdir().unwrap();
        // Exercise read-ahead even on hosts without a tmpfs mount.
        let pool = Directory {
            root: directory.path().to_owned(),
            tmpfs: true,
        };
        let key = b"chunk";
        let mut value = vec![7; 256 * 1024];
        value.push(9);
        let len = value.len() as u64;
        let stream = [value.as_slice(), b"next"].concat();
        let mut input = stream.as_slice();
        pool.put_from(key, &mut input, len).unwrap();
        assert_eq!(input, b"next");

        // A short replacement must not displace the previous value.
        assert!(matches!(
            pool.put_from(key, &mut io::repeat(0).take(len - 1), len),
            Err(covalence_kv_trait::Error::Io { source })
                if source.kind() == io::ErrorKind::UnexpectedEof
        ));
        let mut short = vec![0; value.len() - 1];
        assert!(matches!(
            pool.get_to(key, &mut short.as_mut_slice()),
            Err(covalence_kv_trait::Error::Io { .. })
        ));
        assert_eq!(short, value[..short.len()]);
        assert_eq!(pool.size(key).unwrap(), Some(len));
        assert_eq!(pool.get(key).unwrap().unwrap().as_ref(), value);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn retrying_an_output_does_not_stage_a_file() {
        let directory = tempfile::tempdir().unwrap();
        let pool = directory_pool(directory.path().to_owned());
        let key = b"output.json";
        assert!(pool.put_new(key, Bytes::from_static(b"first")).unwrap());

        // Even creating and removing a temporary file changes the folder.
        let folder = fs::File::open(directory.path()).unwrap();
        folder.set_modified(std::time::UNIX_EPOCH).unwrap();
        let before = folder.metadata().unwrap().modified().unwrap();
        assert!(!pool.put_new(key, Bytes::from_static(b"other")).unwrap());
        assert_eq!(folder.metadata().unwrap().modified().unwrap(), before);
        assert_eq!(pool.get(key).unwrap().unwrap().as_ref(), b"first");
    }

    #[test]
    fn a_directory_pool_rejects_keys_that_leave_it() {
        let directory = tempfile::tempdir().unwrap();
        let pool = directory_pool(directory.path().join("pool"));
        for key in [
            &b"../outside"[..],
            b"lake/../../outside",
            b"/absolute",
            b"lake//out",
            b"lake/./out",
            b"lake/out/",
            b"",
            b"lake/\xff",
        ] {
            assert!(pool.get(key).is_err(), "{}", key.escape_ascii());
            assert!(pool.put(key, Bytes::from_static(b"x")).is_err());
            assert!(pool.put_new(key, Bytes::from_static(b"x")).is_err());
        }
        assert!(files(directory.path()).is_empty());
    }

    #[test]
    fn concurrent_creates_in_a_directory_pool_have_one_winner() {
        let directory = tempfile::tempdir().unwrap();
        let pool = directory_pool(directory.path().to_owned());
        let values = (0..32u8).collect::<Vec<_>>();
        let created = parallel(&values, |_, value| {
            pool.put_new(b"lake/s/out/p/i.json", Bytes::from(vec![*value; 4096]))
                .map_err(store_error("create"))
        })
        .unwrap();
        let winners = values
            .iter()
            .zip(created)
            .filter_map(|(value, created)| created.then_some(*value))
            .collect::<Vec<_>>();
        assert_eq!(winners.len(), 1, "{winners:?}");
        assert_eq!(
            files(directory.path()),
            BTreeMap::from([("lake/s/out/p/i.json".to_owned(), vec![winners[0]; 4096])])
        );
    }

    #[test]
    fn owned_jobs_respect_the_worker_limit() {
        // A zero limit must not silently discard a batch.
        assert!(parallel_owned(0, vec![1], |_, item| Ok(item)).is_err());
        let workers = parallel_owned(2, vec![(); 32], |_, ()| {
            // Leave work for other threads without requiring any specific interleaving.
            thread::sleep(std::time::Duration::from_millis(1));
            Ok(thread::current().id())
        })
        .unwrap();
        assert_eq!(workers.len(), 32);
        assert!(workers.into_iter().collect::<HashSet<_>>().len() <= 2);
    }

    #[test]
    fn owned_jobs_drop_pending_inputs_on_failure() {
        let held = Arc::new(());
        let items = vec![held.clone(); WORKERS * 4];
        let error = parallel_owned(WORKERS, items, |index, item| {
            if index == 0 {
                return Err(invalid("failed transfer"));
            }
            Ok(item)
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "failed transfer");
        assert_eq!(Arc::strong_count(&held), 1);
    }

    #[test]
    fn parallel_fold_keeps_only_selected_results_and_propagates_errors() {
        let items: Vec<_> = (0..1024).collect();
        let select = |out: &mut Vec<_>, item: &usize| {
            if item.is_multiple_of(11) {
                out.push(*item);
            }
            Ok(())
        };
        assert!(parallel_fold(0, &items, select).is_err());
        let mut selected = parallel_fold(4, &items, select).unwrap().concat();
        selected.sort_unstable();
        assert!(selected.into_iter().eq((0..1024).step_by(11)));
        let error = parallel_fold(4, &items, |out, item| {
            if *item == 1023 {
                return Err(invalid("late failure"));
            }
            select(out, item)
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "late failure");
    }

    #[test]
    fn parallel_results_keep_input_order() {
        let items = (0..1000u64).collect::<Vec<_>>();
        let results = parallel(&items, |index, item| {
            // Uneven work so workers finish out of order.
            thread::sleep(std::time::Duration::from_micros((item * 7919) % 50));
            Ok((index, *item))
        })
        .unwrap();
        assert_eq!(
            parallel_owned(3, items, |index, item| Ok((index, item))).unwrap(),
            results
        );
        assert!(
            results
                .iter()
                .enumerate()
                .all(|(i, (index, item))| *index == i && *item == i as u64)
        );
    }
}
