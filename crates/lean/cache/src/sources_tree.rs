//! Publish a commit's source tree to the pool, beside its builds.
//!
//! Under `lake/src/` in the bucket, the layout `hiloop prove publish` reads:
//!
//! - `cas/blake3/<digest>/bytes`: blobs and trees, uncompressed, in a
//!   key-value CAS. A blob's CID is the raw BLAKE3 CID of the Git blob's bytes.
//! - `rev/<owner>/<repo>/<commit>`: the CID text of that commit's record, the
//!   DRISL map `{"tree": <link>, "targets": [<Lake target>, ...]}`.
//!
//! A tree is the DRISL map `{"files": {<path>: <link>}}` over every blob the
//! commit tracks. Writes go blobs, then tree, then record, then pointer, so a
//! pointer always names a complete tree.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::{self, BufRead, BufReader, Read, Write},
    path::Path,
    process::{Command, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use covalence_cas_kv::KvCas;
use covalence_cas_trait::{Cas, Get, Put};
use covalence_kv_trait::Kv;
use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn};
use covalence_lib_dasl::{DecodeProfile, Event, Value};
use covalence_lib_data::Bytes;

use crate::{
    error::{Error, IoResult, Result, invalid},
    mapping,
    project::Project,
    storage::{POOL_DIR, WORKERS, parallel, parallel_with},
};

/// Sample size for delta hints and threshold for pipelining uploads.
const BATCH: usize = 256;
/// First path components a tree may not use.
const RESERVED: [&str; 3] = [".git", ".lake", ".beam"];

fn cas_error(operation: &'static str) -> impl FnOnce(covalence_cas_trait::Error) -> Error {
    move |source| Error::Cas {
        operation: operation.into(),
        source,
    }
}

fn dasl_error(operation: &'static str) -> impl FnOnce(covalence_lib_dasl::Error) -> Error {
    move |source| Error::Dasl {
        operation: operation.into(),
        source,
    }
}

fn link(cid: &Cid) -> Result<Cid<Bdasl>> {
    cid.cast().map_err(|source| Error::Cid {
        operation: "link a source blob".into(),
        source,
    })
}

/// The key of a commit's record pointer.
fn pointer(repository: &str, commit: &str) -> Result<String> {
    mapping::segment_path(repository)?;
    if repository.split('/').count() != 2 || !mapping::hex(commit, 40) {
        return Err(invalid(
            "source records are keyed by owner/name and a commit",
        ));
    }
    Ok(format!("lake/src/rev/{repository}/{commit}"))
}

fn safe(path: &str) -> bool {
    !path.contains(['\\', '\0'])
        && !path.split('/').enumerate().any(|(i, part)| {
            matches!(part, "" | "." | "..") || (i == 0 && RESERVED.contains(&part))
        })
}

fn ls_tree(root: &Path, commit: &str) -> Result<Vec<u8>> {
    let listing = Command::new("git")
        .current_dir(root)
        .args(["ls-tree", "-r", "-z", commit])
        .stderr(Stdio::inherit())
        .output()
        .operation("start git ls-tree")?;
    if !listing.status.success() {
        return Err(Error::Process {
            program: "git ls-tree",
            status: listing.status,
        });
    }
    Ok(listing.stdout)
}

/// Borrow paths and Git object IDs from the listing until the tree is encoded.
fn tracked(listing: &[u8]) -> Result<Vec<(&str, &str)>> {
    let mut entries = Vec::new();
    for record in listing.split(|&byte| byte == 0) {
        if record.is_empty() {
            continue;
        }
        let record = str::from_utf8(record).map_err(|_| invalid("a tracked path is not UTF-8"))?;
        let (meta, path) = record
            .split_once('\t')
            .ok_or_else(|| invalid("unexpected git ls-tree output"))?;
        let mut meta = meta.split(' ');
        let (Some(_mode), Some(kind), Some(object)) = (meta.next(), meta.next(), meta.next())
        else {
            return Err(invalid("unexpected git ls-tree output"));
        };
        if kind != "blob" {
            continue;
        }
        if !safe(path) {
            return Err(invalid(format!("unsafe tracked path {path:?}")));
        }
        entries.push((path, object));
    }
    Ok(entries)
}

/// Feed one request per object to Git while draining its replies.
fn cat_file(
    git: &mut Command,
    objects: &[&str],
    mode: &str,
    read: impl FnOnce(&mut dyn BufRead) -> Result<()>,
) -> Result<()> {
    if objects.is_empty() {
        return Ok(());
    }
    let mut child = git
        .args(["cat-file", mode, "--buffer"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .operation("start git cat-file")?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| invalid("no cat-file stdin"))?;
    let mut request = String::with_capacity(objects.iter().map(|id| id.len() + 1).sum());
    for id in objects {
        request.push_str(id);
        request.push('\n');
    }
    // Git blocks on a full stdout pipe while the request is still going in.
    let writer = thread::spawn(move || stdin.write_all(request.as_bytes()));
    let mut stdout = BufReader::new(
        child
            .stdout
            .take()
            .ok_or_else(|| invalid("no cat-file stdout"))?,
    );
    // On a malformed reply or a failed upload, close the reader before
    // joining: Git may still be blocked writing the rest of the batch.
    let result = read(&mut stdout);
    drop(stdout);
    let written = writer.join();
    let status = child.wait().operation("wait for git cat-file")?;
    result?;
    written
        .map_err(|_| Error::Worker)?
        .operation("write git cat-file request")?;
    if !status.success() {
        return Err(Error::Process {
            program: "git cat-file",
            status,
        });
    }
    Ok(())
}

/// Read packed deltas before their bases. Reconstructing a delta loads
/// its bases into Git's cache; object-id order can evict them before use.
/// Base IDs are scheduling hints only, never additional objects to read.
fn read_order<'a>(root: &Path, objects: Vec<&'a str>) -> Result<Vec<&'a str>> {
    if objects.len() <= BATCH {
        return Ok(objects);
    }
    // Avoid querying the entire tree twice on loose-object checkouts.
    // IDs are sorted, so the first batch samples across tracked paths.
    let mut bases = Vec::with_capacity(objects.len());
    let (sample, rest) = objects.split_at(BATCH);
    let query = |group: &[&str], bases: &mut Vec<Option<usize>>| {
        let mut git = Command::new("git");
        git.current_dir(root);
        cat_file(&mut git, group, "--batch-check=%(deltabase)", |reader| {
            let mut line = String::new();
            for _ in group {
                line.clear();
                if reader
                    .read_line(&mut line)
                    .operation("read Git delta base")?
                    == 0
                {
                    return Err(invalid("missing Git delta base reply"));
                }
                let base = line.trim();
                bases.push(objects.binary_search(&base).ok());
            }
            Ok(())
        })
    };
    query(sample, &mut bases)?;
    if bases.iter().all(Option::is_none) {
        return Ok(objects);
    }
    query(rest, &mut bases)?;
    Ok(delta_order(objects, &bases))
}

fn delta_order<'a>(objects: Vec<&'a str>, bases: &[Option<usize>]) -> Vec<&'a str> {
    // Keep all deltas sharing a base together. Following each tip back to
    // its base separately can send siblings to different Git processes or
    // let the base fall out of the delta cache between them.
    let mut children = vec![Vec::new(); objects.len()];
    let mut stack = Vec::new();
    for (i, base) in bases.iter().enumerate() {
        match base {
            Some(parent) => children[*parent].push(i),
            None => stack.push(i),
        }
    }
    let mut pending: Vec<_> = objects.into_iter().map(Some).collect();
    let mut order = Vec::with_capacity(pending.len());
    // Reverse a depth-first walk to read descendants before their bases.
    while let Some(i) = stack.pop() {
        if let Some(object) = pending[i].take() {
            order.push(object);
            stack.extend(&children[i]);
        }
    }
    order.reverse();
    // Cyclic hints have no root. Read those components in input order.
    order.extend(pending.into_iter().flatten());
    order
}

/// Check the requested ID, type and framing before accepting a blob.
/// Even when only hashing, never read into the next reply or accept EOF
/// as the end of a short body.
fn read_blob<T>(
    stdout: &mut dyn BufRead,
    header: &mut String,
    object: &str,
    body: impl FnOnce(&mut dyn Read, usize) -> io::Result<T>,
) -> Result<T> {
    header.clear();
    stdout.read_line(header).operation("read git cat-file")?;
    let mut fields = header.split_whitespace();
    let size = match (fields.next(), fields.next(), fields.next(), fields.next()) {
        (Some(name), Some("blob"), Some(size), None) if name == object => size,
        _ => return Err(invalid(format!("git cat-file did not return {object}"))),
    };
    let size = size
        .parse::<usize>()
        .map_err(|_| invalid("bad git cat-file size"))?;
    let mut blob = stdout.take(size as u64);
    let data = body(&mut blob, size).operation("read git object")?;
    if blob.limit() != 0 {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof)).operation("read git object");
    }
    let mut newline = [0];
    stdout
        .read_exact(&mut newline)
        .operation("read git object")?;
    if newline != *b"\n" {
        return Err(invalid("bad git cat-file delimiter"));
    }
    Ok(data)
}

fn read_objects(
    git: &mut Command,
    objects: &[&str],
    mut each: impl FnMut(usize, Vec<u8>) -> Result<()>,
) -> Result<()> {
    cat_file(git, objects, "--batch", |stdout| {
        let mut header = String::new();
        for (index, object) in objects.iter().enumerate() {
            let data = read_blob(stdout, &mut header, object, |blob, size| {
                let mut data = vec![0; size];
                blob.read_exact(&mut data)?;
                Ok(data)
            })?;
            each(index, data)?;
        }
        Ok(())
    })
}

// Only the upload pass needs the bytes. Stream each snapshot blob into
// its hash so concurrent readers don't each retain a full blob.
fn hash_blob(blob: &mut dyn Read, _: usize) -> io::Result<Cid> {
    let mut hash = blake3::Hasher::new();
    io::copy(blob, &mut hash)?;
    let digest = hash.finalize().into();
    Ok(Cid::<Bdasl>::from_digest(Codec::Raw, HashFn::Blake3, digest).into())
}

fn hash_objects(git: &mut Command, objects: &[&str]) -> Result<Vec<Cid>> {
    let mut cids = Vec::with_capacity(objects.len());
    cat_file(git, objects, "--batch", |stdout| {
        let mut header = String::new();
        for object in objects {
            cids.push(read_blob(stdout, &mut header, object, hash_blob)?);
        }
        Ok(())
    })?;
    Ok(cids)
}

// Git expands a pack's deltas serially. Split only large trees, keeping
// contiguous runs in delta order so each Git process can reuse its bases.
fn read_groups<T: Send>(
    root: &Path,
    objects: &[&str],
    read: impl Fn(&mut Command, &[&str]) -> Result<T> + Sync,
) -> Result<Vec<T>> {
    const MIN_GROUP: usize = 4096;
    const MAX_READERS: usize = 4;
    let width = (objects.len() / MIN_GROUP)
        .min(MAX_READERS)
        .min(thread::available_parallelism().map_or(1, usize::from));
    if width < 2 {
        return Ok(vec![read(Command::new("git").current_dir(root), objects)?]);
    }
    let groups = objects
        .chunks(objects.len().div_ceil(width))
        .collect::<Vec<_>>();
    parallel(&groups, |_, group| {
        // Don't multiply Git's default delta cache by the reader count.
        // Budget at most 64 MiB across these readers.
        let mut git = Command::new("git");
        git.current_dir(root)
            .args(["-c", "core.deltaBaseCacheLimit=16m"]);
        read(&mut git, group)
    })
}

fn snapshot_cids(root: &Path, objects: &[&str]) -> Result<Vec<Cid>> {
    let parts = read_groups(root, objects, hash_objects)?;
    Ok(parts.into_iter().flatten().collect())
}

/// Read just the immediate entries of `files`, validating the entire tree
/// before returning the count. Other fields can contain their own maps.
fn visit_files<'a>(bytes: &'a [u8], mut file: impl FnMut(&'a str, Event<'a>)) -> Result<usize> {
    let mut root_map = false;
    let mut in_files = false;
    let mut count = None;
    Value::visit_with_profile(bytes, DecodeProfile::Lenient, |depth, key, event| {
        match (depth, key, event) {
            (0, _, Event::Map(_)) => root_map = true,
            (1, Some("files"), Event::Map(len)) => {
                count = Some(len);
                in_files = true;
            }
            (1, _, _) => in_files = false,
            (2, Some(path), value) if in_files => file(path, value),
            _ => {}
        }
    })
    .map_err(dasl_error("decode tree"))?;
    if !root_map {
        return Err(invalid("a published tree is not a map"));
    }
    count.ok_or_else(|| invalid("a published tree has no files"))
}

fn tree_count(cas: &KvCas, tree: &Cid) -> Result<usize> {
    let Some(bytes) = cas.get(tree).map_err(cas_error("read published tree"))? else {
        return Err(invalid("a source record names a missing tree"));
    };
    visit_files(&bytes, |_, _| {})
}

/// The CIDs of a published tree's files.
fn tree_cids(cas: &KvCas, tree: &Cid) -> Result<BTreeSet<Cid>> {
    let Some(bytes) = cas.get(tree).map_err(cas_error("read published tree"))? else {
        return Ok(BTreeSet::new());
    };
    let mut links = Vec::<Cid>::new();
    let count = visit_files(&bytes, |_, value| {
        if let Event::Link(cid) = value {
            links.push(cid.into());
        }
    })?;
    if links.len() != count {
        return Err(invalid("a published tree links something else"));
    }
    Ok(links.into_iter().collect())
}

/// The tree of the nearest of `commits` with a published record.
fn nearest_tree(
    kv: &dyn Kv,
    cas: &KvCas,
    repository: &str,
    commits: &[String],
) -> Result<Option<Cid>> {
    let records = parallel(commits, |_, commit| {
        kv.get(pointer(repository, commit)?.as_bytes())
            .map_err(|source| Error::Store {
                operation: "read source record pointer".into(),
                source,
            })
    })?;
    let Some(text) = records.into_iter().flatten().next() else {
        return Ok(None);
    };
    let (tree, _) = record(cas, &text)?;
    tree.cast().map(Some).map_err(|source| Error::Cid {
        operation: "read a source record".into(),
        source,
    })
}

/// The tree and targets of the record a pointer's text names.
fn record(cas: &KvCas, pointer: &[u8]) -> Result<(Cid<Bdasl>, Vec<String>)> {
    let record: Cid = str::from_utf8(pointer)
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .ok_or_else(|| invalid("invalid source record pointer"))?;
    let Some(bytes) = cas.get(&record).map_err(cas_error("read source record"))? else {
        return Err(invalid("a source record pointer names a missing record"));
    };
    let Value::Map(mut fields) = Value::decode(&bytes).map_err(dasl_error("decode record"))? else {
        return Err(invalid("a source record is not a map"));
    };
    let Some(Value::Link(tree)) = fields.remove("tree") else {
        return Err(invalid("a source record has no tree"));
    };
    let targets = match fields.remove("targets") {
        None => Vec::new(),
        Some(Value::List(items)) => items
            .into_iter()
            .map(|item| match item {
                Value::String(target) => Ok(target),
                _ => Err(invalid("a source record names a target that is no string")),
            })
            .collect::<Result<_>>()?,
        Some(_) => return Err(invalid("a source record's targets are no list")),
    };
    Ok((tree, targets))
}

/// A tree's DRISL bytes and CID.
fn encode_tree(
    entries: &[(&str, &str)],
    by_object: &HashMap<&str, Cid>,
) -> Result<(Vec<u8>, Cid<Bdasl>)> {
    // DRISL orders keys by byte length, then lexically. Keep the last
    // value for repeated paths as collecting into a BTreeMap did.
    let mut files = entries
        .iter()
        .rev()
        .map(|&(path, object)| Ok((path, link(&by_object[object])?)))
        .collect::<Result<Vec<_>>>()?;
    // Git normally lists paths in lexical order, so each length group
    // is already a single sorted run (in reverse).
    files.sort_by_key(|(path, _)| path.len());
    for group in files.chunk_by_mut(|a, b| a.0.len() == b.0.len()) {
        group.sort_by_key(|&(path, _)| path);
    }
    files.dedup_by_key(|(path, _)| *path);

    // The shape is fixed at two maps, with each link checked above. Write
    // their events directly instead of building a second tree of Values.
    let mut bytes = Vec::new();
    let mut emit = |event: Event<'_>| event.encode_to(&mut bytes).operation("encode tree");
    emit(Event::Map(1))?;
    emit(Event::String("files"))?;
    emit(Event::Map(files.len()))?;
    for (path, cid) in files {
        emit(Event::String(path))?;
        emit(Event::Link(cid))?;
    }
    let cid = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &bytes);
    Ok((bytes, cid))
}

/// A record's DRISL bytes and CID.
fn encode_record(tree: Cid<Bdasl>, targets: &[String]) -> Result<(Vec<u8>, Cid<Bdasl>)> {
    let record = Value::Map(BTreeMap::from([
        ("tree".to_owned(), Value::Link(tree)),
        (
            "targets".to_owned(),
            Value::List(targets.iter().cloned().map(Value::String).collect()),
        ),
    ]));
    let bytes = record.encode().map_err(dasl_error("encode record"))?;
    let cid = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &bytes);
    Ok((bytes, cid))
}

/// Hash each distinct Git blob once, in delta order.
fn snapshot<'a>(root: &Path, entries: &[(&str, &'a str)]) -> Result<Vec<(&'a str, Cid)>> {
    let mut objects = entries
        .iter()
        .map(|&(_, object)| object)
        .collect::<Vec<_>>();
    objects.sort_unstable();
    objects.dedup();
    let objects = read_order(root, objects)?;
    let cids = snapshot_cids(root, &objects)?;
    Ok(objects.into_iter().zip(cids).collect())
}

// A slow all-miss sample lets the conditional PUT do the existence check
// for small blobs. Never speculate on more than 2 MiB of bodies at once.
const SPECULATIVE_BYTES: usize = 2 * 1024 * 1024 / BUCKET_WORKERS;

enum Probes {
    Complete(usize),
    Cold {
        sampled: BTreeSet<Cid>,
        hits: AtomicUsize,
    },
}

impl Probes {
    fn put(&self, cas: &KvCas, cid: Cid, data: Bytes) -> Result<()> {
        let Self::Cold { sampled, hits } = self else {
            return put_blob(cas, cid, data);
        };
        if sampled.contains(&cid) {
            return put_blob(cas, cid, data);
        }
        // A hit anywhere switches subsequent workers back to probing. Only
        // a hint: concurrent conditional creates still cannot overwrite.
        if data.len() > SPECULATIVE_BYTES || hits.load(Ordering::Relaxed) != 0 {
            if !cas.has(&cid).map_err(cas_error("inspect source blob"))? {
                return put_blob(cas, cid, data);
            }
            check_blob(cid, covalence_lib_cid::Blake3::of(&data).into())?;
        } else {
            let expected = cid.cast().map_err(|source| Error::Cid {
                operation: "check a source blob".into(),
                source,
            })?;
            // Check the reread against the snapshot even on a losing PUT.
            if cas
                .put_new_stream(&expected, &mut &data[..], data.len() as u64)
                .map_err(cas_error("upload source blob"))?
            {
                return Ok(());
            }
        }
        hits.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

/// Return candidates in Git order, deferring probes only on a cold bucket.
fn candidates<'a>(
    cas: &KvCas,
    by_object: &[(&'a str, Cid)],
    held: &BTreeSet<Cid>,
) -> Result<(Vec<&'a str>, Probes)> {
    let fresh = by_object
        .iter()
        .filter(|(_, cid)| !held.contains(cid))
        .collect::<Vec<_>>();
    let probe = |cid: &Cid| cas.has(cid).map_err(cas_error("inspect source blob"));
    // Time actual HEADs, not thread startup or the slowest response. Spread
    // them across Git's delta groups rather than training on one cold run.
    let mut width = WORKERS;
    let local = std::env::var_os(POOL_DIR).is_some_and(|path| !path.is_empty());
    let mut sampled = HashMap::new();
    if fresh.len() > BATCH && !local {
        const N: usize = 4 * WORKERS;
        let sample: [_; N] = std::array::from_fn(|i| fresh[i * fresh.len() / N]);
        let results = parallel(&sample, |_, (_, cid)| {
            let start = Instant::now();
            let found = probe(cid)?;
            Ok((found, start.elapsed() >= Duration::from_millis(4)))
        })?;
        if results.iter().filter(|(_, slow)| *slow).count() >= 3 * WORKERS {
            width = BUCKET_WORKERS;
            if results.iter().all(|(found, _)| !found) {
                let probes = Probes::Cold {
                    sampled: sample.iter().map(|(_, cid)| *cid).collect(),
                    hits: AtomicUsize::new(0),
                };
                return Ok((
                    fresh.into_iter().map(|(object, _)| *object).collect(),
                    probes,
                ));
            }
        }
        for ((_, cid), (found, _)) in sample.into_iter().zip(results) {
            sampled.insert(*cid, found);
        }
    }
    let present = parallel_with(width, &fresh, |_, (_, cid)| {
        sampled.get(cid).copied().map_or_else(|| probe(cid), Ok)
    })?;
    let missing = fresh
        .into_iter()
        .zip(present)
        .filter(|(_, present)| !present)
        .map(|((object, _), _)| *object)
        .collect();
    Ok((missing, Probes::Complete(width)))
}

// Reserve one of the bucket's sixteen 16 MiB shares for all small PUTs
// together. Each larger upload may need two full 8 MiB parts. Take its
// slot before enqueueing so the wider pool cannot retain more large blobs.
const BUCKET_WORKERS: usize = 64;
const SMALL_BYTES: usize = 16 * 1024 * 1024 / BUCKET_WORKERS;

#[derive(Default)]
struct LargeBlobs {
    busy: Mutex<usize>,
    ready: Condvar,
}

struct LargeSlot<'a>(&'a LargeBlobs);

impl LargeBlobs {
    fn acquire(&self) -> LargeSlot<'_> {
        let mut busy = self
            .ready
            .wait_while(self.busy.lock().unwrap(), |n| *n >= WORKERS - 1)
            .unwrap();
        *busy += 1;
        LargeSlot(self)
    }
}

impl Drop for LargeSlot<'_> {
    fn drop(&mut self) {
        *self.0.busy.lock().unwrap() -= 1;
        self.0.ready.notify_one();
    }
}

fn put_blob(cas: &KvCas, cid: Cid, data: Bytes) -> Result<()> {
    let stored = Put::<Cid>::put(cas, data).map_err(cas_error("upload source blob"))?;
    check_blob(cid, stored)
}

fn check_blob(cid: Cid, stored: Cid) -> Result<()> {
    if stored != cid {
        return Err(invalid(format!(
            "a source blob read for {cid} hashes to {stored}"
        )));
    }
    Ok(())
}

/// Re-read candidate blobs and check the stored CIDs against the snapshot.
fn upload(
    root: &Path,
    cas: &KvCas,
    by_object: &HashMap<&str, Cid>,
    objects: &[&str],
    probes: Probes,
) -> Result<usize> {
    if objects.len() <= BATCH {
        let mut batch = Vec::with_capacity(objects.len());
        read_objects(Command::new("git").current_dir(root), objects, |i, data| {
            batch.push((by_object[objects[i]], Bytes::from(data)));
            Ok(())
        })?;
        parallel(&batch, |_, (cid, data)| put_blob(cas, *cid, data.clone()))?;
        return Ok(objects.len());
    }

    // Keep the queue at its original capacity even for a slow bucket.
    let width = match probes {
        Probes::Complete(width) => width,
        Probes::Cold { .. } => BUCKET_WORKERS,
    };
    let large = LargeBlobs::default();
    thread::scope(|scope| -> Result<()> {
        let (send, recv) = mpsc::sync_channel(2 * WORKERS);
        let large = &large;
        let readers = thread::Builder::new()
            .spawn_scoped(scope, move || {
                read_groups(root, objects, |git, group| {
                    let result = read_objects(git, group, |i, data| {
                        let cid = by_object[group[i]];
                        let slot =
                            (width > WORKERS && data.len() > SMALL_BYTES).then(|| large.acquire());
                        send.send(Ok((cid, Bytes::from(data), slot)))
                            .map_err(|_| invalid("source upload stopped"))
                    });
                    // Report a bad Git reply immediately, without waiting for
                    // the other readers to finish their groups.
                    if let Err(error) = result {
                        send.send(Err(error))
                            .map_err(|_| invalid("source upload stopped"))?;
                    }
                    Ok(())
                })
            })
            .operation("start source readers")?;
        // The workers own the receiver. Once they stop, dropping it wakes
        // senders even when the queue is full. Never lock it during a PUT.
        let queue = Mutex::new(recv);
        let stopped = AtomicBool::new(false);
        let probes = &probes;
        let writes = parallel_with(width, &vec![(); width], move |_, _| {
            loop {
                let job = {
                    let receiver = queue.lock().unwrap();
                    if stopped.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    let Ok(job) = receiver.recv() else {
                        return Ok(());
                    };
                    job
                };
                if let Err(error) = job.and_then(|(cid, data, _slot)| probes.put(cas, cid, data)) {
                    stopped.store(true, Ordering::Relaxed);
                    return Err(error);
                }
            }
        });
        let reads = readers.join();
        writes?;
        reads.map_err(|_| Error::Worker)??;
        Ok(())
    })?;
    // As before, count a miss even if another writer won after our HEAD.
    Ok(match probes {
        Probes::Complete(_) => objects.len(),
        Probes::Cold { hits, .. } => objects.len() - hits.into_inner(),
    })
}

/// What a source publication did.
#[derive(Debug, covalence_lib_serde::Serialize)]
#[serde(crate = "covalence_lib_serde::serde")]
pub(crate) struct Published {
    pub commit: String,
    pub record: String,
    pub tree: String,
    pub files: usize,
    pub uploaded: usize,
}

/// Publish `commit`'s tree and the Lake `targets` its CI built.
pub(crate) fn publish(
    project: &Project,
    kv: &Arc<dyn Kv>,
    commit: &str,
    targets: &[String],
) -> Result<Published> {
    let repository = &project.repository;
    pointer(repository, commit)?;
    let cas = KvCas::with_prefix(kv.clone(), "lake/src/cas")
        .map_err(|_| invalid("invalid source CAS prefix"))?;
    // `hiloop prove publish` records a commit's tree from Git before a worker
    // builds it, in a checkout that can hold files the commit lacks: the
    // record keeps that tree, and a build adds only the targets it checked.
    let existing = kv
        .get(pointer(repository, commit)?.as_bytes())
        .map_err(|source| Error::Store {
            operation: "read source record pointer".into(),
            source,
        })?;
    if let Some(existing) = existing {
        let (tree, before) = record(&cas, &existing)?;
        let targets = before
            .into_iter()
            .chain(targets.iter().cloned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let (record_bytes, record_cid) = encode_record(tree, &targets)?;
        // A record that names these targets already is left as it is.
        if str::from_utf8(&existing).map(str::trim) != Ok(record_cid.to_string().as_str()) {
            Put::<Cid>::put(&cas, record_bytes.into()).map_err(cas_error("upload record"))?;
            kv.put(
                pointer(repository, commit)?.as_bytes(),
                Bytes::copy_from_slice(record_cid.to_string().as_bytes()),
            )
            .map_err(|source| Error::Store {
                operation: "publish source record pointer".into(),
                source,
            })?;
        }
        let tree: Cid = tree.cast().map_err(|source| Error::Cid {
            operation: "read a source record".into(),
            source,
        })?;
        return Ok(Published {
            commit: commit.to_owned(),
            record: record_cid.to_string(),
            tree: tree.to_string(),
            files: tree_count(&cas, &tree)?,
            uploaded: 0,
        });
    }
    // Without one, `HEAD` holds the commit's tree, whether or not the
    // checkout has the commit (see `Project::commit`).
    let listing = ls_tree(&project.root, "HEAD")?;
    let entries = tracked(&listing)?;
    let by_object = snapshot(&project.root, &entries)?;
    let ancestors = project.git(&["rev-list", "--first-parent", "--max-count=65", "HEAD"])?;
    let ancestors = ancestors
        .lines()
        .skip(1)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let held = match nearest_tree(&**kv, &cas, repository, &ancestors)? {
        Some(tree) => tree_cids(&cas, &tree)?,
        None => BTreeSet::new(),
    };
    let (objects, probes) = candidates(&cas, &by_object, &held)?;
    drop(held);
    let by_object = by_object.into_iter().collect::<HashMap<_, _>>();
    let uploaded = upload(&project.root, &cas, &by_object, &objects, probes)?;
    let (tree_bytes, tree_cid) = encode_tree(&entries, &by_object)?;
    Put::<Cid>::put(&cas, tree_bytes.into()).map_err(cas_error("upload tree"))?;
    let (record_bytes, record_cid) = encode_record(tree_cid, targets)?;
    Put::<Cid>::put(&cas, record_bytes.into()).map_err(cas_error("upload record"))?;
    kv.put(
        pointer(repository, commit)?.as_bytes(),
        Bytes::copy_from_slice(record_cid.to_string().as_bytes()),
    )
    .map_err(|source| Error::Store {
        operation: "publish source record pointer".into(),
        source,
    })?;
    Ok(Published {
        commit: commit.to_owned(),
        record: record_cid.to_string(),
        tree: tree_cid.to_string(),
        files: entries.len(),
        uploaded,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(root: &Path, args: &[&str]) -> String {
        crate::project::output(
            "git",
            Command::new("git")
                .current_dir(root)
                .args(["-c", "user.name=T", "-c", "user.email=t@example.invalid"])
                .args(args),
        )
        .unwrap()
    }

    #[test]
    fn delta_hints_only_reorder_objects_even_with_shared_bases_and_cycles() {
        let objects = ["base", "left", "right", "tip", "x", "y"];
        let bases = [None, Some(0), Some(0), Some(1), Some(5), Some(4)];
        assert_eq!(
            delta_order(objects.into(), &bases),
            ["tip", "left", "right", "base", "x", "y"]
        );
    }

    #[test]
    fn interleaved_delta_families_stay_together_in_dependency_order() {
        let objects = ["a", "b", "a1", "b1", "a2", "b2", "a11", "b11"];
        let bases = [
            None,
            None,
            Some(0),
            Some(1),
            Some(0),
            Some(1),
            Some(2),
            Some(3),
        ];
        assert_eq!(
            delta_order(objects.into(), &bases),
            ["a11", "a1", "a2", "a", "b11", "b1", "b2", "b"]
        );
    }

    #[test]
    fn streaming_hashes_respect_blob_boundaries_and_reject_bad_replies() {
        let mut header = String::new();
        let mut input = Vec::new();
        let mut expected = Vec::new();
        for size in [0, 1, 8191, 8192, 8193, 1_048_577] {
            let bytes = [b'\n', 0, 255]
                .into_iter()
                .cycle()
                .take(size)
                .collect::<Vec<_>>();
            writeln!(input, "id blob {size}").unwrap();
            input.extend_from_slice(&bytes);
            input.push(b'\n');
            expected.push(Cid::from(covalence_lib_cid::Blake3::of(&bytes)));
        }
        let mut reader = input.as_slice();
        for cid in expected {
            assert_eq!(
                read_blob(&mut reader, &mut header, "id", hash_blob).unwrap(),
                cid
            );
        }
        assert!(reader.is_empty());
        for reply in [
            "other blob 1\nx\n",
            "id tree 1\nx\n",
            "id missing\n",
            "id blob x\nx\n",
            "id blob 1 extra\nx\n",
            "id blob 5\nx\n",
            "id blob 1\nx",
            "id blob 1\nxy",
        ] {
            assert!(
                read_blob(&mut reply.as_bytes(), &mut header, "id", hash_blob).is_err(),
                "{reply:?}"
            );
        }
    }

    #[test]
    fn large_snapshots_keep_request_order_and_fail_on_a_late_non_blob() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        let contents = ["", "first\n", "second"];
        for (i, text) in contents.iter().enumerate() {
            std::fs::write(root.join(i.to_string()), text).unwrap();
        }
        git(root, &["add", "."]);
        let ids = [":0", ":1", ":2"].map(|path| git(root, &["rev-parse", path]));
        let cids = contents.map(|text| Cid::from(covalence_lib_cid::Blake3::of(text.as_bytes())));
        // Exercise uneven groups without creating thousands of loose objects.
        let mut objects = ids
            .iter()
            .map(String::as_str)
            .cycle()
            .take(16_385)
            .collect::<Vec<_>>();
        let actual = snapshot_cids(root, &objects).unwrap();
        assert!(
            actual
                .into_iter()
                .eq(cids.into_iter().cycle().take(objects.len()))
        );
        let tree = git(root, &["write-tree"]);
        objects.push(&tree);
        let error = snapshot_cids(root, &objects).unwrap_err();
        assert!(error.to_string().contains(objects.last().unwrap()));
    }

    #[test]
    fn a_packed_tree_keeps_every_path_and_uploads_only_missing_objects() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        let content = |i| format!("{}\n-- {i}\n", "-- module\n".repeat(100));
        // One held object, enough missing blobs to pipeline, and one duplicate.
        for i in 0..BATCH + 2 {
            std::fs::write(root.join(format!("{i}.lean")), content(i)).unwrap();
        }
        std::fs::write(root.join("copy.lean"), content(1)).unwrap();
        git(root, &["add", "."]);
        git(
            root,
            &["-c", "commit.gpgsign=false", "commit", "-qm", "pack"],
        );
        let commit = git(root, &["rev-parse", "HEAD"]);
        let project = Project {
            root: root.to_owned(),
            workspace: String::new(),
            repository: "o/r".into(),
            record: root.join("record"),
            lean: Default::default(),
        };
        let loose = covalence_kv_memory::MemoryKv::default().into_dyn();
        let before = publish(&project, &loose, &commit, &[]).unwrap();
        git(root, &["repack", "-adq"]);
        let kv = covalence_kv_memory::MemoryKv::default().into_dyn();
        let cas = KvCas::with_prefix(kv.clone(), "lake/src/cas").unwrap();
        Put::<Cid>::put(&cas, content(0).into_bytes().into()).unwrap();
        let after = publish(&project, &kv, &commit, &[]).unwrap();
        assert_eq!((after.files, after.uploaded), (BATCH + 3, BATCH + 1));
        assert_eq!((after.tree, after.record), (before.tree, before.record));
        // Replay with a cold sample that raced this publication. Count
        // its miss, but not the incumbents found by the upload workers.
        let listing = ls_tree(root, &commit).unwrap();
        let snapshot = snapshot(root, &tracked(&listing).unwrap()).unwrap();
        let ids = snapshot.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        let probes = Probes::Cold {
            sampled: BTreeSet::from([snapshot[0].1]),
            hits: AtomicUsize::new(0),
        };
        let by_object = snapshot.into_iter().collect::<HashMap<_, _>>();
        assert_eq!(upload(root, &cas, &by_object, &ids, probes).unwrap(), 1);
        for i in 0..BATCH + 2 {
            let bytes = content(i);
            let cid: Cid = covalence_lib_cid::Blake3::of(bytes.as_bytes()).into();
            assert_eq!(&cas.get(&cid).unwrap().unwrap()[..], bytes.as_bytes());
        }
    }

    #[test]
    fn probes_keep_git_order_across_the_sample_and_skip_ancestor_cids() {
        let cas = KvCas::new(covalence_kv_memory::MemoryKv::default().into_dyn());
        let names = (0..2 * BATCH).map(|i| i.to_string()).collect::<Vec<_>>();
        let mut objects = Vec::new();
        let mut held = BTreeSet::new();
        let mut expected = Vec::new();
        for (i, name) in names.iter().enumerate() {
            let cid = Cid::from(covalence_lib_cid::Blake3::of(name.as_bytes()));
            objects.push((name.as_str(), cid));
            match i % 3 {
                // Absent from this CAS: probing one would incorrectly add it.
                0 => {
                    held.insert(cid);
                }
                1 => {
                    Put::<Cid>::put(&cas, Bytes::copy_from_slice(name.as_bytes())).unwrap();
                }
                _ => expected.push(name.as_str()),
            }
        }
        assert_eq!(candidates(&cas, &objects, &held).unwrap().0, expected);
    }

    #[test]
    fn cold_creates_verify_rereads_before_and_after_a_collision() {
        let cas = KvCas::new(covalence_kv_memory::MemoryKv::default().into_dyn());
        for len in [0, SPECULATIVE_BYTES, SPECULATIVE_BYTES + 1] {
            let data = Bytes::from(vec![7; len]);
            let cid = Cid::from(covalence_lib_cid::Blake3::of(&data));
            let probes = Probes::Cold {
                sampled: BTreeSet::new(),
                hits: AtomicUsize::new(0),
            };
            let wrong = || Bytes::from(vec![8; len.max(1)]);
            if len <= SPECULATIVE_BYTES {
                assert!(probes.put(&cas, cid, wrong()).is_err());
                assert!(!cas.has(&cid).unwrap());
            }
            probes.put(&cas, cid, data.clone()).unwrap();
            assert!(probes.put(&cas, cid, wrong()).is_err());
            probes.put(&cas, cid, data.clone()).unwrap();
            assert!(probes.put(&cas, cid, wrong()).is_err());
            assert_eq!(cas.get(&cid).unwrap().unwrap(), data);
            let Probes::Cold { hits, .. } = probes else {
                unreachable!()
            };
            assert_eq!(hits.into_inner(), 1);
        }
    }

    #[test]
    fn wide_upload_releases_large_slots_on_failure_and_rechecks_every_blob() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        let large = vec![42; SMALL_BYTES + 1];
        std::fs::write(root.join("large"), &large).unwrap();
        std::fs::write(root.join("small"), b"small").unwrap();
        git(root, &["add", "."]);
        let a = git(root, &["rev-parse", ":large"]);
        let b = git(root, &["rev-parse", ":small"]);
        let big = Cid::from(covalence_lib_cid::Blake3::of(&large));
        let small = Cid::from(covalence_lib_cid::Blake3::of(b"small"));
        let cas = KvCas::new(covalence_kv_memory::MemoryKv::default().into_dyn());
        let mut ids = vec![a.as_str(); 2 * WORKERS];
        ids.extend(std::iter::repeat_n(b.as_str(), BATCH));
        let mut snapshot = HashMap::from([(a.as_str(), small), (b.as_str(), small)]);
        let wide = || Probes::Complete(BUCKET_WORKERS);
        let err = upload(root, &cas, &snapshot, &ids, wide()).unwrap_err();
        assert!(err.to_string().contains("hashes to"));
        snapshot.insert(a.as_str(), big);
        upload(root, &cas, &snapshot, &ids, wide()).unwrap();
        assert_eq!(&cas.get(&big).unwrap().unwrap()[..], &large);
        assert_eq!(&cas.get(&small).unwrap().unwrap()[..], b"small");
    }

    #[test]
    fn an_upload_rechecks_the_snapshot_and_rejects_non_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        std::fs::write(root.join("A.lean"), "actual").unwrap();
        git(root, &["add", "."]);
        let id = git(root, &["rev-parse", ":A.lean"]);
        let kv = covalence_kv_memory::MemoryKv::default().into_dyn();
        let cas = KvCas::new(kv);
        let expected = Cid::from(covalence_lib_cid::Blake3::of(b"other"));
        let snapshot = HashMap::from([(id.as_str(), expected)]);
        for count in [1, BATCH + 1, 16_385] {
            let ids = vec![id.as_str(); count];
            let err = upload(root, &cas, &snapshot, &ids, Probes::Complete(WORKERS)).unwrap_err();
            assert!(err.to_string().contains("hashes to"));
            assert!(!cas.has(&expected).unwrap());
        }
    }

    #[test]
    fn pipelined_upload_rejects_a_late_non_blob_and_can_retry() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        std::fs::write(root.join("A.lean"), "actual").unwrap();
        git(root, &["add", "."]);
        let id = git(root, &["rev-parse", ":A.lean"]);
        let tree = git(root, &["write-tree"]);
        let expected = Cid::from(covalence_lib_cid::Blake3::of(b"actual"));
        let snapshot = HashMap::from([(id.as_str(), expected)]);
        let cas = KvCas::new(covalence_kv_memory::MemoryKv::default().into_dyn());
        let mut ids = vec![id.as_str(); 16_385];
        ids.push(&tree);
        let err = upload(root, &cas, &snapshot, &ids, Probes::Complete(WORKERS)).unwrap_err();
        assert!(err.to_string().contains(&tree));
        ids.pop();
        upload(root, &cas, &snapshot, &ids, Probes::Complete(WORKERS)).unwrap();
        assert_eq!(&cas.get(&expected).unwrap().unwrap()[..], b"actual");
    }

    #[test]
    fn publication_writes_blobs_tree_record_then_pointer_and_skips_held_blobs() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().to_owned();
        git(&root, &["init", "-q"]);
        std::fs::create_dir(root.join("Dir")).unwrap();
        std::fs::write(root.join("A.lean"), "theorem a : True := trivial\n").unwrap();
        std::fs::write(root.join("Dir/B.lean"), "-- b\n").unwrap();
        git(&root, &["add", "."]);
        git(
            &root,
            &["-c", "commit.gpgsign=false", "commit", "-qm", "one"],
        );
        let first = git(&root, &["rev-parse", "HEAD"]);
        let project = Project {
            root: root.clone(),
            workspace: String::new(),
            repository: "o/r".into(),
            record: root.join("record"),
            lean: Default::default(),
        };
        let kv = covalence_kv_memory::MemoryKv::default().into_dyn();
        let targets = ["Demo".to_owned()];
        let published = publish(&project, &kv, &first, &targets).unwrap();
        assert_eq!((published.files, published.uploaded), (2, 2));
        let cas = KvCas::with_prefix(kv.clone(), "lake/src/cas").unwrap();
        let pointer = kv
            .get(format!("lake/src/rev/o/r/{first}").as_bytes())
            .unwrap()
            .unwrap();
        assert_eq!(str::from_utf8(&pointer).unwrap(), published.record);
        let record: Cid = published.record.parse().unwrap();
        let Value::Map(fields) = Value::decode(&cas.get(&record).unwrap().unwrap()).unwrap() else {
            panic!("record is not a map");
        };
        assert_eq!(
            fields["targets"],
            Value::List(vec![Value::String("Demo".into())])
        );
        let tree: Cid = published.tree.parse().unwrap();
        let held = tree_cids(&cas, &tree).unwrap();
        assert_eq!(held.len(), 2);
        assert!(held.iter().all(|cid| cas.has(cid).unwrap()));
        // A child commit uploads only the blob its parent's tree lacks.
        std::fs::write(root.join("Dir/B.lean"), "-- b, edited\n").unwrap();
        git(
            &root,
            &["-c", "commit.gpgsign=false", "commit", "-qam", "two"],
        );
        let second = git(&root, &["rev-parse", "HEAD"]);
        let child = publish(&project, &kv, &second, &targets).unwrap();
        assert_eq!((child.files, child.uploaded), (2, 1));
    }

    #[test]
    fn a_build_keeps_the_published_tree_and_adds_its_targets() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().to_owned();
        let commit = |message: &str| {
            git(&root, &["add", "-A"]);
            git(
                &root,
                &["-c", "commit.gpgsign=false", "commit", "-qm", message],
            );
            git(&root, &["rev-parse", "HEAD"])
        };
        git(&root, &["init", "-q"]);
        std::fs::write(root.join("A.lean"), "theorem a : True := trivial\n").unwrap();
        let published = commit("the commit");
        let project = Project {
            root: root.clone(),
            workspace: String::new(),
            repository: "o/r".into(),
            record: root.join("record"),
            lean: Default::default(),
        };
        let kv = covalence_kv_memory::MemoryKv::default().into_dyn();
        // The client publishes the commit's tree before any build.
        let client = publish(&project, &kv, &published, &[]).unwrap();
        // A worker's checkout of it holds a file an earlier job left, which
        // its synthetic `HEAD` commits.
        std::fs::write(root.join("stray.html"), "an earlier job's output\n").unwrap();
        commit("the worker's synthetic commit");
        let built = publish(&project, &kv, &published, &["Demo".to_owned()]).unwrap();
        assert_eq!(built.tree, client.tree);
        assert_eq!((built.files, built.uploaded), (1, 0));
        let cas = KvCas::with_prefix(kv.clone(), "lake/src/cas").unwrap();
        let pointer = kv
            .get(format!("lake/src/rev/o/r/{published}").as_bytes())
            .unwrap()
            .unwrap();
        let (tree, targets) = record(&cas, &pointer).unwrap();
        assert_eq!(targets, ["Demo"]);
        let tree: Cid = tree.cast().unwrap();
        let bytes = cas.get(&tree).unwrap().unwrap();
        let mut paths = Vec::new();
        visit_files(&bytes, |path, _| paths.push(path)).unwrap();
        assert_eq!(paths, ["A.lean"]);
    }

    #[test]
    fn borrowed_listing_checks_paths_before_hashing() {
        let listing = b"100644 blob a\tx\ty\x00120000 blob a\tdir/link\x00160000 commit s\tsub\0";
        assert_eq!(
            tracked(listing).unwrap(),
            [("x\ty", "a"), ("dir/link", "a")]
        );
        for bad in [
            "", "/x", "x/", "x//y", ".", "y/..", ".beam/x", ".lake", ".git/x", "a\\b",
        ] {
            let listing = format!("100644 blob a\tvalid\x00100644 blob b\t{bad}\0");
            assert!(tracked(listing.as_bytes()).is_err(), "{bad:?}");
        }
        assert!(tracked(b"100644 blob a\tbad\xff\0").is_err());
        assert!(tracked(b"100644 blob a\0").is_err());
    }

    #[test]
    fn tree_events_match_canonical_bytes_and_check_even_replaced_links() {
        let a = Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, b"one");
        let b = Cid::<Bdasl>::of(Codec::Raw, HashFn::Sha256, b"two");
        let mut ids = HashMap::from([("a", a.into()), ("b", b.into())]);
        let long = "a".repeat(256);
        let entries = [
            (long.as_str(), "b"),
            ("é", "a"),
            ("z", "a"),
            ("aa", "b"),
            ("z", "b"),
        ];
        for len in 0..=entries.len() {
            let entries = &entries[..len];
            let files = entries
                .iter()
                .map(|&(path, id)| (path.to_owned(), Value::Link(link(&ids[id]).unwrap())))
                .collect();
            let tree = Value::Map(BTreeMap::from([("files".into(), Value::Map(files))]));
            let (bytes, cid) = encode_tree(entries, &ids).unwrap();
            assert_eq!(bytes, tree.encode().unwrap());
            assert_eq!(cid, tree.cid().unwrap());
            assert_eq!(
                Value::decode_with_profile(&bytes, DecodeProfile::Bdasl).unwrap(),
                tree
            );
        }
        let short = Cid::new(covalence_lib_cid::Format::BLAKE3, &[0; 16]).unwrap();
        ids.insert("short", short);
        assert!(matches!(
            encode_tree(&[("x", "short"), ("x", "a")], &ids),
            Err(Error::Cid { .. })
        ));
    }

    #[test]
    fn tree_projections_validate_all_fields_but_use_only_direct_file_entries() {
        let kv = covalence_kv_memory::MemoryKv::default().into_dyn();
        let cas = KvCas::new(kv.clone());
        let store = |value: Value| Put::<Cid>::put(&cas, value.encode().unwrap().into()).unwrap();
        let cid = Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, b"source");
        let other = Cid::<Bdasl>::of(Codec::Raw, HashFn::Sha256, b"other");
        let map = |value| Value::Map(BTreeMap::from([("a".into(), value)]));
        let tree = |files| {
            Value::Map(BTreeMap::from([
                ("metadata".into(), map(Value::Link(other))),
                ("x".into(), map(Value::Link(other))),
                ("files".into(), files),
            ]))
        };
        let id = store(tree(Value::Map(BTreeMap::from([
            ("A.lean".into(), Value::Link(cid)),
            ("B.lean".into(), Value::Link(cid)),
        ]))));
        assert_eq!(tree_count(&cas, &id).unwrap(), 2);
        assert_eq!(tree_cids(&cas, &id).unwrap(), BTreeSet::from([cid.into()]));

        // As before, counting paths doesn't require links, but reusing a
        // parent's CIDs does. A nested link isn't a file link.
        let nested = store(tree(map(map(Value::Link(other)))));
        assert_eq!(tree_count(&cas, &nested).unwrap(), 1);
        assert!(tree_cids(&cas, &nested).is_err());
        for malformed in [Value::Null, map(Value::Null), tree(Value::List(vec![]))] {
            let id = store(malformed);
            assert!(tree_count(&cas, &id).is_err());
            assert!(tree_cids(&cas, &id).is_err());
        }
        // An ignored sibling with a truncated link must still invalidate the tree.
        let mut bytes = tree(map(Value::Link(cid))).encode().unwrap();
        bytes.pop();
        let broken = Put::<Cid>::put(&cas, bytes.into()).unwrap();
        assert!(tree_count(&cas, &broken).is_err());
        assert!(tree_cids(&cas, &broken).is_err());

        // Valid DRISL under the wrong CAS key is not a hit either.
        let replacement = tree(Value::Map(BTreeMap::new())).encode().unwrap();
        kv.put(
            cas.key(&id.raw_blake3().unwrap()).as_bytes(),
            replacement.into(),
        )
        .unwrap();
        assert!(tree_count(&cas, &id).is_err());
        assert!(tree_cids(&cas, &id).is_err());
        let absent = Cid::from(covalence_lib_cid::Blake3::of(b"absent"));
        assert!(tree_count(&cas, &absent).is_err());
        assert!(tree_cids(&cas, &absent).unwrap().is_empty());
    }

    #[test]
    fn paths_and_pointers_follow_the_prove_layout() {
        for path in ["a.lean", "Dir/B.lean", ".github/ci.yml"] {
            assert!(safe(path), "{path}");
        }
        for path in ["", "/a", "a//b", "a/../b", ".lake/x", ".git/config", "a\\b"] {
            assert!(!safe(path), "{path}");
        }
        assert_eq!(
            pointer("o/r", &"a".repeat(40)).unwrap(),
            format!("lake/src/rev/o/r/{}", "a".repeat(40))
        );
        assert!(pointer("o", &"a".repeat(40)).is_err());
    }
}
