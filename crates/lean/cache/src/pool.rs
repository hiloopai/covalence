//! The shared Lake build pool: one store per platform and toolchain, shared
//! by every repository, worktree and host.
//!
//! Keys under the bucket, for a scope `<os>-<arch>/<toolchain>`:
//!
//! - `lake/<scope>/cas/sha2-256/<digest>/bytes.zst`: artifact bytes under
//!   the SHA-256 CID of the raw bytes, as a Zstandard frame.
//! - `lake/<scope>/cas/blake3/<digest>/bytes.zst`: map nodes, in a [`KvCas`]
//!   with Zstandard; Prolly names its nodes by BLAKE3.
//! - `lake/<scope>/rev/<owner>/<repo>/<commit>/<package>`: the root CID of
//!   that package's [`LexiconTree`] at that commit, as text.
//!
//! A revision map is a Prolly map from a Lake input hash, as 16 lowercase hex
//! digits, to an [`Entry`]. An entry's `artifacts` are the only place Lake
//! artifact IDs meet CIDs: once Lake hashes artifacts with a CID-compatible
//! hash, that map becomes the identity and this tool can retire.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use covalence_cas_kv::{Compression, KvCas};
use covalence_cas_prolly::{LexiconLayout, LexiconTree};
use covalence_cas_trait::{Cas, GetExt};
use covalence_kv_trait::Kv;
use covalence_lib_cid::{Bdasl, Cid, Claim, Fact, Format, Packed32, Sha256, storage};
use covalence_lib_dasl::Value;
use covalence_lib_data::{Bytes, BytesMut};

use crate::{
    blobs::Blobs,
    error::{Error, IoResult, Result, invalid},
    mapping,
    storage::{ARCHIVE_WORKERS, POOL_DIR, WORKERS, parallel, parallel_fold, parallel_with},
};

/// The version of this layout, mixed into every toolchain scope.
pub const FORMAT: &str = "cov-lake/v1";

/// The content-addressed store of a scope's map nodes.
pub fn store(kv: Arc<dyn Kv>, scope: &str) -> Result<KvCas> {
    mapping::segment_path(scope)?;
    KvCas::with_prefix(kv, &format!("lake/{scope}/cas"))
        .map(|cas| cas.with_compression(Compression::zstd(1)))
        .map_err(|_| invalid("invalid pool scope"))
}

/// The store of a scope's artifacts.
pub(crate) fn blobs(kv: Arc<dyn Kv>, scope: &str) -> Result<Blobs> {
    mapping::segment_path(scope)?;
    Ok(Blobs::new(kv, &format!("lake/{scope}/cas")))
}

/// The key of a package's revision pointer.
pub fn revision_key(scope: &str, repository: &str, commit: &str, package: &str) -> Result<String> {
    for name in [scope, repository, package] {
        mapping::segment_path(name)?;
    }
    if !mapping::hex(commit, 40) {
        return Err(invalid("expected a 40-digit Git revision"));
    }
    Ok(format!("lake/{scope}/rev/{repository}/{commit}/{package}"))
}

/// The key of a package revision's module index (see `modules`).
pub fn modules_key(scope: &str, repository: &str, commit: &str, package: &str) -> Result<String> {
    revision_key(scope, repository, commit, package)?;
    Ok(format!(
        "lake/{scope}/modules/{repository}/{commit}/{package}"
    ))
}

/// What one Lake input produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Lake's output descriptor, exactly as its mapping files write it.
    pub output: String,
    /// Each artifact the descriptor names, by Lake file name, with its CID.
    pub artifacts: BTreeMap<String, Sha256>,
}

fn cid_error(operation: &'static str) -> impl FnOnce(covalence_lib_cid::Error) -> Error {
    move |source| Error::Cid {
        operation: operation.into(),
        source,
    }
}

fn map_error(operation: &'static str) -> impl FnOnce(covalence_cas_prolly::Error) -> Error {
    move |source| Error::Map {
        operation: operation.into(),
        source,
    }
}

fn cas_error(operation: &'static str) -> impl FnOnce(covalence_cas_trait::Error) -> Error {
    move |source| Error::Cas {
        operation: operation.into(),
        source,
    }
}

type Artifact = (String, Sha256);

impl Entry {
    fn to_value(&self) -> Value {
        Self::value(
            &self.output,
            self.artifacts
                .iter()
                .map(|(name, &cid)| (name.as_str(), cid)),
        )
    }

    fn value<'a>(output: &str, links: impl Iterator<Item = (&'a str, Sha256)>) -> Value {
        let artifacts = links
            .map(|(name, cid)| (name.to_owned(), Value::Link(cid.into())))
            .collect();
        Value::Map(BTreeMap::from([
            ("output".into(), Value::String(output.to_owned())),
            ("artifacts".into(), Value::Map(artifacts)),
        ]))
    }

    fn from_value(value: Value) -> Result<Self> {
        let (output, links) = Self::decode(value)?;
        Ok(Self {
            output,
            artifacts: links.collect::<Result<_>>()?,
        })
    }

    // All consumers must exhaust the iterator to check every artifact.
    fn decode(value: Value) -> Result<(String, impl ExactSizeIterator<Item = Result<Artifact>>)> {
        let malformed = || invalid("malformed revision map entry");
        let Value::Map(mut fields) = value else {
            return Err(malformed());
        };
        let (Some(Value::String(output)), Some(Value::Map(links)), true) = (
            fields.remove("output"),
            fields.remove("artifacts"),
            fields.is_empty(),
        ) else {
            return Err(malformed());
        };
        let artifacts = links.into_iter().map(move |(name, link)| match link {
            Value::Link(cid) if mapping::artifact_name(&name) => cid
                .cast::<storage::Sha256>()
                .map(|cid| (name, cid))
                .map_err(|_| malformed()),
            _ => Err(malformed()),
        });
        Ok((output, artifacts))
    }
}

fn input(key: &[u8]) -> Result<String> {
    String::from_utf8(key.to_vec())
        .ok()
        .filter(|input| mapping::hex(input, 16))
        .ok_or_else(|| invalid("invalid revision map key"))
}

/// Store a revision map of `entries`, keyed by Lake input hash.
pub fn build(cas: Arc<dyn Cas>, entries: &BTreeMap<String, Entry>) -> Result<LexiconTree> {
    build_with(cas, entries, Entry::to_value)
}

/// A retained Git pin row. Links are sorted and unique by full name; the
/// merge replaces whole rows and never needs a per-row search tree.
#[derive(Debug)]
pub(crate) struct PinEntry {
    row: mapping::Row,
    cids: Box<[Sha256]>,
}

impl PinEntry {
    /// Resolve a checked mapping in file order, skipping incomplete rows.
    pub(crate) fn resolve(
        row: mapping::Row,
        cid: impl FnMut(&str) -> Option<Sha256>,
    ) -> Option<Self> {
        let cids = row.files().map(cid).collect::<Option<_>>()?;
        Some(Self { row, cids })
    }

    /// Number of checked links, including distinct suffixes of one hash.
    pub(crate) fn link_count(&self) -> usize {
        self.cids.len()
    }

    /// The checked names and corresponding CIDs in full name order.
    pub(crate) fn links(&self) -> impl Iterator<Item = (&str, &Sha256)> {
        self.row.files().zip(&self.cids)
    }

    pub(crate) fn into_entry(self) -> Entry {
        let artifacts = self
            .links()
            .map(|(name, cid)| (name.to_owned(), *cid))
            .collect();
        Entry {
            output: self.row.output().to_owned(),
            artifacts,
        }
    }
}

impl PartialEq for PinEntry {
    fn eq(&self, other: &Self) -> bool {
        // Compare names, not their inline/owned representation.
        self.row.output() == other.row.output()
            && self.cids == other.cids
            && self.row.files().eq(other.row.files())
    }
}

/// Read the entire checked parent without retaining decoded leaves.
pub(crate) fn pin_entries(map: &LexiconTree) -> Result<BTreeMap<String, PinEntry>> {
    read_rows(map.scan())?
        .map(|row| {
            let (input, value) = row?;
            let (output, links) = Entry::decode(value)?;
            let (names, cids): (Vec<_>, Vec<_>) = links.collect::<Result<_>>()?;
            Ok((
                input,
                PinEntry {
                    row: mapping::Row::with_files(output, names),
                    cids: cids.into_boxed_slice(),
                },
            ))
        })
        .collect()
}

/// Store the merged Git pin using the same encoding as ordinary entries.
pub(crate) fn build_pin(
    cas: Arc<dyn Cas>,
    rows: &BTreeMap<String, PinEntry>,
) -> Result<LexiconTree> {
    build_with(cas, rows, |entry| {
        Entry::value(
            entry.row.output(),
            entry.links().map(|(name, cid)| (name, *cid)),
        )
    })
}

/// Rewrite only paths affected by this checked, sorted pin contribution.
pub(crate) fn update_pin(
    parent: &LexiconTree,
    changes: BTreeMap<String, Entry>,
) -> Result<LexiconTree> {
    let edits = changes.into_iter().map(|(input, entry)| {
        covalence_cas_prolly::Edit::Insert(
            Bytes::copy_from_slice(input.as_bytes()),
            entry.to_value(),
        )
    });
    parent.apply(edits).map_err(map_error("build revision map"))
}

/// Build directly from checked recording rows and their resolved links.
pub(crate) fn build_recording(
    cas: Arc<dyn Cas>,
    rows: &BTreeMap<String, mapping::Row>,
    cid: impl Fn(&str) -> Sha256,
) -> Result<LexiconTree> {
    build_with(cas, rows, |row| {
        Entry::value(row.output(), row.files().map(|name| (name, cid(name))))
    })
}

fn build_with<T>(
    cas: Arc<dyn Cas>,
    entries: &BTreeMap<String, T>,
    value: impl Fn(&T) -> Value,
) -> Result<LexiconTree> {
    // Check all keys before the first store write, then let Prolly pull
    // values as it fills each leaf instead of holding a second full map.
    if entries.keys().any(|input| !mapping::hex(input, 16)) {
        return Err(invalid("invalid Lake input hash"));
    }
    let entries = entries
        .iter()
        .map(|(input, entry)| (Bytes::copy_from_slice(input.as_bytes()), value(entry)));
    LexiconTree::build(cas, entries).map_err(map_error("build revision map"))
}

type Rows = std::result::Result<covalence_cas_prolly::Range, covalence_cas_prolly::Error>;

fn read_rows(rows: Rows) -> Result<impl Iterator<Item = Result<(String, Value)>>> {
    Ok(rows.map_err(map_error("read revision map"))?.map(|item| {
        let (key, value) = item.map_err(map_error("read revision map"))?;
        Ok((input(&key)?, value))
    }))
}

/// Check the full map without collecting descriptors or artifact maps.
/// Discard any partial results if the walk fails.
pub(crate) fn scan(
    map: &LexiconTree,
    on_input: impl FnMut(String),
    on_link: impl FnMut(&str, Sha256),
) -> Result<()> {
    // A base walk can feed a subsequent diff. Keep its leaves cacheable.
    scan_rows(map.range(..), on_input, on_link)
}

/// Check every input and link in the supplied walk. Discard partial results on error.
pub(crate) fn scan_rows(
    rows: Rows,
    mut on_input: impl FnMut(String),
    on_link: impl FnMut(&str, Sha256),
) -> Result<()> {
    for row in checked_outputs(rows, on_link)? {
        on_input(row?.0);
    }
    Ok(())
}

/// Read the pin size as a planning hint. The scan can reuse the cached left spine.
pub(crate) fn output_count(map: &LexiconTree) -> Result<u64> {
    map.len().map_err(map_error("read revision map"))
}

/// Keep the requested descriptors for replay, checking every input and link.
pub(crate) fn outputs(
    map: &LexiconTree,
    wanted: Option<&HashSet<&str>>,
) -> Result<BTreeMap<String, String>> {
    let rows = checked_outputs(map.scan(), |_, _| {})?;
    let Some(wanted) = wanted else {
        return rows.collect();
    };
    let mut selected = BTreeMap::new();
    for row in rows {
        let (input, output) = row?;
        if wanted.contains(input.as_str()) {
            selected.insert(input, output);
        }
    }
    Ok(selected)
}

fn checked_outputs(
    rows: Rows,
    mut on_link: impl FnMut(&str, Sha256),
) -> Result<impl Iterator<Item = Result<(String, String)>>> {
    Ok(read_rows(rows)?.map(move |row| {
        let (input, value) = row?;
        let (output, links) = Entry::decode(value)?;
        for link in links {
            let (name, cid) = link?;
            on_link(&name, cid);
        }
        Ok((input, output))
    }))
}

/// Decode each input, descriptor and artifact link from a revision walk.
pub(crate) fn read_entries(rows: Rows) -> Result<impl Iterator<Item = Result<(String, Entry)>>> {
    Ok(read_rows(rows)?.map(|row| {
        let (input, value) = row?;
        Ok((input, Entry::from_value(value)?))
    }))
}

/// Every entry of a revision map.
pub fn entries(map: &LexiconTree) -> Result<BTreeMap<String, Entry>> {
    read_entries(map.range(..))?.collect()
}

/// What turns a host holding one revision map into one holding another.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Transfer {
    /// Entries the target adds or changes, by Lake input hash.
    pub entries: BTreeMap<String, Entry>,
    /// Artifacts those entries name that the entries they replace did not,
    /// by Lake file name.
    pub artifacts: BTreeMap<String, Sha256>,
}

// Visit changed rows in input order. Finish the walk before selecting
// artifacts: a later removal may supply an earlier addition's CID, or a
// later node may fail checks.
fn visit_diff(
    diff: std::result::Result<covalence_cas_prolly::Diff, covalence_cas_prolly::Error>,
    mut visit: impl FnMut(String, Value) -> Result<()>,
) -> Result<HashSet<Sha256>> {
    let mut replaced = HashSet::new();
    let diff = diff.map_err(map_error("diff revision maps"))?;
    for change in diff {
        let change = change.map_err(map_error("diff revision maps"))?;
        if let Some(old) = change.old {
            let (_, links) = Entry::decode(old)?;
            for link in links {
                let (_, cid) = link?;
                replaced.insert(cid);
            }
        }
        if let Some(new) = change.new {
            visit(input(&change.key)?, new)?;
        }
    }
    Ok(replaced)
}

struct Changes<T> {
    entries: BTreeMap<String, T>,
    replaced: HashSet<Sha256>,
}

impl<T> Changes<T> {
    fn between(
        from: Option<&LexiconTree>,
        to: &LexiconTree,
        decode: fn(Value) -> Result<T>,
    ) -> Result<Self> {
        let mut changed = BTreeMap::new();
        let replaced = if let Some(from) = from {
            visit_diff(from.diff_iter(to), |key, value| {
                changed.insert(key, decode(value)?);
                Ok(())
            })?
        } else {
            // With no base, the transfer itself keeps the entire target.
            changed = read_rows(to.scan())?
                .map(|row| {
                    let (key, value) = row?;
                    Ok((key, decode(value)?))
                })
                .collect::<Result<_>>()?;
            HashSet::new()
        };
        Ok(Self {
            entries: changed,
            replaced,
        })
    }
}

/// The minimal transfer from the map at `from`, if any, to `to`: Prolly's
/// root-to-root diff, which skips the subtrees both maps share unread.
pub fn transfer(from: Option<&LexiconTree>, to: &LexiconTree) -> Result<Transfer> {
    let changes = Changes::between(from, to, Entry::from_value)?;
    let mut artifacts = BTreeMap::new();
    for (name, cid) in changes.entries.values().flat_map(|entry| &entry.artifacts) {
        if !changes.replaced.contains(cid) {
            artifacts.insert(name.clone(), *cid);
        }
    }
    Ok(Transfer {
        entries: changes.entries,
        artifacts,
    })
}

/// A checked row held until Lake installs its mappings. Keep links in the
/// full name order supplied by the map, without a search tree per input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InstallEntry {
    pub(crate) output: String,
    pub(crate) artifacts: Box<[Artifact]>,
}

impl InstallEntry {
    fn from_value(value: Value) -> Result<Self> {
        let (output, links) = Entry::decode(value)?;
        let mut artifacts = Vec::with_capacity(links.len());
        for link in links {
            artifacts.push(link?);
        }
        Ok(Self {
            output,
            artifacts: artifacts.into_boxed_slice(),
        })
    }
}

/// Return changed entries and the number of distinct new artifact names.
/// Installation needs only the count for reporting, not a second owned map.
pub(crate) fn install_plan(
    from: Option<&LexiconTree>,
    to: &LexiconTree,
) -> Result<(BTreeMap<String, InstallEntry>, usize)> {
    let changes = Changes::between(from, to, InstallEntry::from_value)?;
    let links = changes
        .entries
        .values()
        .flat_map(|entry| &entry.artifacts)
        .filter(|(_, cid)| !changes.replaced.contains(cid));
    // A small set of borrowed names is cheaper than grouping and sorting.
    // For large installs keep only the decoded hashes per suffix, as in
    // seeded_plan. The changed entries already own every suffix we need.
    let count = if changes.entries.len() < 1024 {
        links.map(|(name, _)| name).collect::<HashSet<_>>().len()
    } else {
        let mut names = BTreeMap::<&str, NameHashes>::new();
        for (name, _) in links {
            let (hash, suffix) = name.split_at(16);
            names.entry(suffix).or_default().insert(hash);
        }
        names.values_mut().map(NameHashes::compact).sum()
    };
    Ok((changes.entries, count))
}

// A map can contain a million links. Keep just the eight bytes of each
// validated hash per suffix, rather than a hash table of hex strings.
// Only equality matters here, not the order of the decoded numbers.
#[derive(Default)]
struct NameHashes(Vec<u64>);

impl NameHashes {
    fn insert(&mut self, hash: &str) {
        // Bound scratch for repeated links. After compaction leave room
        // for at least as many new hashes as survived, so a nearly full
        // buffer won't need sorting again on the next insertion.
        if self.0.len() == self.0.capacity() && self.0.len() >= 1024 {
            let distinct = self.compact();
            self.0.reserve(distinct);
        }
        let mut bytes = [0; 8];
        data_encoding::HEXLOWER
            .decode_mut(hash.as_bytes(), &mut bytes)
            .expect("validated Lake hash");
        self.0.push(u64::from_ne_bytes(bytes));
    }

    fn compact(&mut self) -> usize {
        self.0.sort_unstable();
        self.0.dedup();
        self.0.len()
    }
}

/// Plan a full install when the seed already placed some outputs. Visit
/// every link in input and name order, including those in covered rows.
/// Discard the caller's partial index if the walk fails.
pub(crate) fn seeded_plan(
    to: &LexiconTree,
    seeded: &BTreeSet<String>,
    mut on_link: impl FnMut(&str, Sha256),
) -> Result<(BTreeMap<String, InstallEntry>, usize, usize)> {
    let mut entries = BTreeMap::new();
    let mut changed = 0;
    // Count distinct full names, not just the hashes used for downloads.
    // Group by suffix so we don't keep one String allocation per artifact.
    let mut names = BTreeMap::<String, NameHashes>::new();
    let mut seeds = seeded.range::<String, _>(..).peekable();
    for row in read_rows(to.scan())? {
        let (input, value) = row?;
        let (output, links) = Entry::decode(value)?;
        // Both scans are in key order. Walk matching runs together, but
        // seek past extra seed keys rather than scanning a large gap.
        if seeds.peek().is_some_and(|&key| key < &input) {
            seeds = seeded.range::<String, _>(&input..).peekable();
        }
        let covered = seeds.next_if(|&key| key == &input).is_some();
        let mut artifacts = Vec::with_capacity(if covered { 0 } else { links.len() });
        for link in links {
            let (name, cid) = link?;
            on_link(&name, cid);
            let (hash, suffix) = name.split_at(16);
            let hashes = match names.get_mut(suffix) {
                Some(hashes) => hashes,
                None => names.entry(suffix.to_owned()).or_default(),
            };
            hashes.insert(hash);
            if !covered {
                artifacts.push((name, cid));
            }
        }
        if !covered {
            entries.insert(
                input,
                InstallEntry {
                    output,
                    artifacts: artifacts.into_boxed_slice(),
                },
            );
        }
        changed += 1;
    }
    Ok((
        entries,
        changed,
        names.values_mut().map(NameHashes::compact).sum(),
    ))
}

/// The part of a transfer needed to publish a revision.
#[derive(Default)]
pub(crate) struct UploadPlan {
    /// Number of added or changed inputs, including those with no new artifacts.
    pub(crate) changed: usize,
    /// New artifacts in file name order.
    pub(crate) artifacts: Vec<(String, Sha256)>,
}

/// Count changed rows and move their links straight into the probe queue.
pub(crate) fn upload_plan(from: Option<&LexiconTree>, to: &LexiconTree) -> Result<UploadPlan> {
    let mut plan = UploadPlan::default();
    let mut queue = |_, value| -> Result<()> {
        let (_, links) = Entry::decode(value)?;
        plan.changed += 1;
        for link in links {
            plan.artifacts.push(link?);
        }
        Ok(())
    };
    if let Some(from) = from {
        // Publication consumes the diff once. Unlike a lazy install it
        // won't revisit the target leaves to build a session index.
        let replaced = visit_diff(from.scan_diff(to), queue)?;
        plan.artifacts.retain(|(_, cid)| !replaced.contains(cid));
    } else {
        for row in read_rows(to.scan())? {
            let (key, value) = row?;
            queue(key, value)?;
        }
    }
    let artifacts = &mut plan.artifacts;
    // Match transfer's last eligible input per name. Both sorts are stable,
    // so equal names stay in reverse input order. Sort compact prefixes
    // rather than chasing scattered strings and moving CIDs at every level.
    artifacts.reverse();
    let prefix = |(name, _): &Artifact| {
        u64::from_be_bytes(*name.as_bytes().first_chunk().expect("validated Lake hash"))
    };
    artifacts.sort_by_cached_key(prefix);
    for run in artifacts.chunk_by_mut(|a, b| prefix(a) == prefix(b)) {
        if run.len() > 1 {
            run.sort_by(|a, b| a.0.cmp(&b.0));
        }
    }
    artifacts.dedup_by(|a, b| a.0 == b.0);
    Ok(plan)
}

/// Copy the nodes of the map at `root` that `to` lacks from `from`, children
/// before parents, and return how many were copied.
///
/// A store that receives nodes only through this function or a map build
/// holds whole subtrees, so a node `to` already has ends that branch of the
/// walk. Each tree level is one parallel round of requests. Artifacts, which
/// are raw links, are not copied.
pub fn copy_nodes(from: &dyn Cas, to: &dyn Cas, root: Cid<Bdasl>) -> Result<usize> {
    let directory = std::env::var_os(POOL_DIR).is_some_and(|dir| !dir.is_empty());
    let mut slow = false;
    let levels = node_levels(root, |frontier| {
        // Sample only HEADs, not SQLite reads or node validation. As with
        // artifact uploads, require 90% slow probes before widening.
        let fast = AtomicUsize::new(0);
        let present = |cid: &Cid| {
            let start = Instant::now();
            let found = to.has(cid).map_err(cas_error("inspect map node"))?;
            if start.elapsed() < Duration::from_millis(4) {
                fast.fetch_add(1, Ordering::Relaxed);
            }
            Ok(found)
        };
        // A wide frontier may have only a few misses. Leave the first
        // 8 MiB uncompressed to avoid setting up codecs on small deltas.
        // Shared buffers (e.g. from an in-memory CAS) already live in the
        // source; packing them would only add a second copy.
        let staging = Staging::default();
        let retained = AtomicUsize::new(0);
        let read = |i, cid: &Cid| {
            let node = read_node(from, cid)?;
            let bytes = node.fact.bytes();
            let pack = frontier.len() >= PACK_LEVEL
                && bytes.is_unique()
                && retained.fetch_add(bytes.len(), Ordering::Relaxed) >= 8 * 1024 * 1024;
            staging.stage(node, i, pack)
        };
        let nodes = if slow && frontier.len() > WORKERS {
            // Only widen the network probes. Keep the ordinary limit on
            // simultaneous source reads, whose sizes we don't know yet.
            let hits = parallel_with(ARCHIVE_WORKERS, frontier, |_, cid| present(cid))?;
            let missing = frontier
                .iter()
                .zip(hits)
                .filter_map(|(cid, hit)| (!hit).then_some(*cid))
                .collect::<Vec<_>>();
            parallel(&missing, read)?
        } else {
            parallel(frontier, |i, cid| {
                if present(cid)? {
                    return Ok(None);
                }
                read(i, cid).map(Some)
            })?
            .into_iter()
            .flatten()
            .collect()
        };
        slow = !directory && fast.into_inner() <= frontier.len() / 10;
        Ok(nodes)
    })?;
    let mut copied = 0;
    for level in levels.into_iter().rev() {
        copied += level.len();
        let width = map_upload_width(slow, &level);
        // Each worker reuses its decoder and releases the reconstructed
        // bytes after the PUT. Never hold a staging lock across I/O.
        parallel_fold(width, &level, |decoder, payload| {
            to.put(payload.bytes(decoder)?)
                .map_err(cas_error("store map node"))?;
            Ok(())
        })?;
    }
    Ok(copied)
}

// Match the small artifact PUT ceiling and limit the uncompressed
// payload of a widened wave to 24 MiB. Never widen large-node writes.
fn map_upload_width(slow: bool, level: &[Payload]) -> usize {
    if slow && level.len() > WORKERS && level.iter().all(|node| node.len() <= 512 * 1024) {
        48
    } else {
        WORKERS
    }
}

// Check the entire missing subtree before the first write in either
// direction. On wide levels pack the checked nodes into shared slabs
// instead of retaining all their uncompressed bytes until commit.
const NODE_BATCH: usize = 32;
const PACK_LEVEL: usize = 8 * NODE_BATCH;

// Bound compression scratch independently of the number of requests.
#[derive(Default)]
struct Staging([Mutex<Packer>; 4]);

impl Staging {
    fn stage(&self, node: MapNode, i: usize, pack: bool) -> Result<MapNode<Payload>> {
        let MapNode { fact, children } = node;
        let fact = if pack && (4096..=512 * 1024).contains(&fact.bytes().len()) {
            self.0[i % self.0.len()]
                .lock()
                .map_err(|_| Error::Worker)?
                .pack(fact)?
        } else {
            Payload::Resident(fact)
        };
        Ok(MapNode { fact, children })
    }
}

#[derive(Default)]
struct Packer {
    encoder: Option<zstd::bulk::Compressor<'static>>,
    buffer: Vec<u8>,
    slab: BytesMut,
}

impl Packer {
    fn pack(&mut self, fact: Fact) -> Result<Payload> {
        let len = fact.bytes().len();
        self.buffer.clear();
        self.buffer.reserve(zstd::zstd_safe::compress_bound(len));
        let encoder = match &mut self.encoder {
            Some(encoder) => encoder,
            None => self
                .encoder
                .insert(zstd::bulk::Compressor::new(-1).operation("prepare map encoder")?),
        };
        encoder
            .compress_to_buffer(fact.bytes(), &mut self.buffer)
            .operation("pack staged map node")?;
        if self.buffer.len() >= len {
            return Ok(Payload::Resident(fact));
        }
        // Split off immutable views. A slab is at least twice the maximum
        // packed size so a large node cannot strand most of a new slab.
        if self.slab.capacity() < self.buffer.len() {
            self.slab = BytesMut::with_capacity(1 << 20);
        }
        self.slab.extend_from_slice(&self.buffer);
        Ok(Payload::Packed {
            cid: *fact.claim(),
            bytes: self.slab.split().freeze(),
            len,
        })
    }
}

enum Payload {
    Resident(Fact),
    Packed { cid: Cid, bytes: Bytes, len: usize },
}

impl Payload {
    fn len(&self) -> usize {
        match self {
            Self::Resident(fact) => fact.bytes().len(),
            Self::Packed { len, .. } => *len,
        }
    }

    fn cid(&self) -> &Cid {
        match self {
            Self::Resident(fact) => fact.claim(),
            Self::Packed { cid, .. } => cid,
        }
    }

    fn bytes(&self, decoder: &mut Option<zstd::bulk::Decompressor<'static>>) -> Result<Bytes> {
        match self {
            Self::Resident(fact) => Ok(fact.bytes().clone()),
            Self::Packed { cid, bytes, len } => {
                let decoder = match decoder {
                    Some(d) => d,
                    None => decoder
                        .insert(zstd::bulk::Decompressor::new().operation("prepare map decoder")?),
                };
                let decoded = decoder
                    .decompress(bytes, *len)
                    .operation("unpack staged map node")?;
                // Recheck before the destination sees any reconstructed bytes.
                cid.check(&decoded)
                    .map_err(cid_error("verify staged map node"))?;
                Ok(decoded.into())
            }
        }
    }
}

fn commit_level(local: &dyn Cas, level: &[Payload]) -> Result<()> {
    let write = |batch: &[Payload], values| {
        let keys = local
            .put_many(values)
            .map_err(cas_error("store map node"))?;
        if keys.len() != batch.len()
            || keys
                .iter()
                .zip(batch)
                .any(|(key, payload)| !key.same_multihash(payload.cid()))
        {
            return Err(invalid("local store returned unexpected map node CIDs"));
        }
        Ok(())
    };
    let mut decoder = None;
    // Never combine children and parents in a single transaction.
    let batches = level.chunks(NODE_BATCH).map(|batch| {
        let values = batch
            .iter()
            .map(|p| p.bytes(&mut decoder))
            .collect::<Result<_>>()?;
        Ok::<_, Error>((batch, values))
    });
    if !level
        .iter()
        .any(|node| matches!(node, Payload::Packed { .. }))
    {
        for batch in batches {
            let (batch, values) = batch?;
            write(batch, values)?;
        }
        return Ok(());
    }
    // Unpack and check at most one batch ahead of SQLite. Dropping the
    // receiver on a write failure also releases a blocked producer.
    std::thread::scope(|scope| {
        let (send, recv) = std::sync::mpsc::sync_channel(0);
        let reader = std::thread::Builder::new()
            .spawn_scoped(scope, move || {
                for batch in batches {
                    if send.send(batch?).is_err() {
                        break;
                    }
                }
                Ok(())
            })
            .operation("start map decoder")?;
        let result = recv
            .into_iter()
            .try_for_each(|(batch, values)| write(batch, values));
        let read = reader.join().unwrap_or(Err(Error::Worker));
        result.and(read)
    })
}

/// Pull a revision into the host's SQLite store. Probe each level in bulk
/// and schedule remote reads only for misses. Unlike a bucket, SQLite has
/// one writer, so commit siblings together rather than racing to write them.
pub(crate) fn download_nodes(from: &dyn Cas, local: &dyn Cas, root: Cid<Bdasl>) -> Result<usize> {
    let directory = std::env::var_os(POOL_DIR).is_some_and(|dir| !dir.is_empty());
    let mut wave = None;
    let levels = node_levels(root, |frontier| {
        let missing = local
            .missing(frontier)
            .map_err(cas_error("inspect map node"))?;
        let workers = map_read_width(directory, wave);
        let staging = Staging::default();
        let start = Instant::now();
        let nodes = parallel_with(workers, &missing, |i, cid| {
            staging.stage(read_node(from, cid)?, i, missing.len() >= PACK_LEVEL)
        })?;
        // Sample only levels that fit in one ordinary wave, not SQLite
        // probes or the accumulated time of several rounds of GETs.
        if missing.len() <= WORKERS {
            wave = Some(start.elapsed());
        }
        Ok(nodes)
    })?;
    let mut copied = 0;
    for level in levels.into_iter().rev() {
        commit_level(local, &level)?;
        copied += level.len();
    }
    Ok(copied)
}

// The root and upper levels give us a latency sample without extra GETs.
// On fast stores the extra threads cost more than they save. Once a wave
// takes several milliseconds, overlap small map GETs like archive reads.
// The pool setting is only a hint; parallel_with caps width at actual misses.
fn map_read_width(directory: bool, wave: Option<Duration>) -> usize {
    if directory {
        4
    } else if wave.is_some_and(|elapsed| elapsed >= Duration::from_millis(4)) {
        ARCHIVE_WORKERS
    } else {
        WORKERS
    }
}

struct MapNode<T = Fact> {
    fact: T,
    children: Vec<Cid<Bdasl>>,
}

fn read_node(from: &dyn Cas, cid: &Cid) -> Result<MapNode> {
    let fact = from
        .get_fact(cid)
        .map_err(cas_error("read map node"))?
        .ok_or_else(|| invalid(format!("map node {cid} is missing")))?;
    // Do not interpret raw bytes as a node, even if a store returned a
    // different codec in its list of missing keys.
    if fact.claim().format() != Format::DRISL_BLAKE3 {
        return Err(invalid(format!("invalid revision map node CID {cid}")));
    }
    let children = LexiconLayout::child_links(fact.bytes())
        .map_err(|source| Error::Dasl {
            operation: "decode map node".into(),
            source,
        })?
        .ok_or_else(|| invalid(format!("invalid revision map node {cid}")))?;
    Ok(MapNode { fact, children })
}

// Finish checking the whole missing subtree before writing any nodes.
fn node_levels<T, I: IntoIterator<Item = MapNode<T>>>(
    root: Cid<Bdasl>,
    mut fetch: impl FnMut(&[Cid]) -> Result<I>,
) -> Result<Vec<Vec<T>>> {
    let node = |link: Cid<Bdasl>| {
        if link.format() != Format::DRISL_BLAKE3 {
            return Err(invalid(format!("invalid revision map node CID {link}")));
        }
        link.cast::<Packed32>()
            .map_err(cid_error("address map node"))
    };
    let mut levels = Vec::new();
    let mut frontier = vec![node(root)?];
    while !frontier.is_empty() {
        let mut next = BTreeSet::new();
        let mut level = Vec::new();
        for MapNode { fact, children } in fetch(&frontier)? {
            level.push(fact);
            for child in children {
                next.insert(node(child)?);
            }
        }
        levels.push(level);
        frontier = next.into_iter().collect();
    }
    Ok(levels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use covalence_cas_memory::MemoryCas;
    use covalence_cas_prolly::{Layout, Node};
    use covalence_kv_memory::MemoryKv;
    use covalence_lib_dasl::DecodeProfile;

    fn entry(output: &str, artifact: &[u8]) -> Entry {
        Entry {
            output: format!("\"{output}\""),
            artifacts: BTreeMap::from([(output.to_owned(), Sha256::of(artifact))]),
        }
    }

    fn inputs(count: u64) -> BTreeMap<String, Entry> {
        (0..count)
            .map(|i| {
                (
                    format!("{i:016x}"),
                    entry(&format!("{i:016x}.ltar"), &i.to_le_bytes()),
                )
            })
            .collect()
    }

    #[test]
    fn entries_round_trip_and_reject_malformed_keys() {
        let cas = MemoryCas::default().into_dyn();
        let all = inputs(3000);
        let map = build(cas.clone(), &all).unwrap();
        assert_eq!(entries(&map).unwrap(), all);
        let bad = BTreeMap::from([("xyz".to_owned(), entry("000000000000000a.ltar", b"a"))]);
        assert!(build(cas, &bad).is_err());
    }

    #[test]
    fn streaming_install_checks_all_inputs_and_links_in_order() {
        let cas = MemoryCas::default().into_dyn();
        let mut rows = inputs(3000);
        // Repeated names in different leaves must still reach the index in
        // input order: the last CID for a hash wins.
        for (input, entry) in &mut rows {
            entry
                .artifacts
                .insert("ffffffffffffffff.ir".into(), Sha256::of(input.as_bytes()));
        }
        let root = build(cas.clone(), &rows).unwrap().root();
        let map = LexiconTree::open(cas, root);
        let mut inputs = Vec::new();
        let mut links = Vec::new();
        scan_rows(
            map.scan(),
            |input| inputs.push(input),
            |name, cid| links.push((name.to_owned(), cid)),
        )
        .unwrap();
        assert!(inputs.iter().eq(rows.keys()));
        assert!(
            links
                .iter()
                .map(|(k, v)| (k, v))
                .eq(rows.values().flat_map(|row| &row.artifacts))
        );
    }

    fn expanded(rows: BTreeMap<String, InstallEntry>) -> BTreeMap<String, Entry> {
        rows.into_iter()
            .map(|(key, row)| {
                assert!(row.artifacts.windows(2).all(|pair| pair[0].0 < pair[1].0));
                let artifacts = row.artifacts.into_vec().into_iter().collect();
                (
                    key,
                    Entry {
                        output: row.output,
                        artifacts,
                    },
                )
            })
            .collect()
    }

    fn full_plan(
        base: Option<&LexiconTree>,
        target: &LexiconTree,
    ) -> (BTreeMap<String, Entry>, usize) {
        let (entries, count) = install_plan(base, target).unwrap();
        (expanded(entries), count)
    }

    #[test]
    fn seeded_plans_filter_only_placement_not_link_order_or_counts() {
        let cas = MemoryCas::default().into_dyn();
        let mut rows = inputs(3000);
        // Repeated names, aliases of a single hash, and a row without links.
        for (key, entry) in &mut rows {
            for suffix in ["", ".ir", ".olean.private"] {
                entry.artifacts.insert(
                    format!("ffffffffffffffff{suffix}"),
                    Sha256::of(key.as_bytes()),
                );
            }
        }
        rows.last_entry().unwrap().get_mut().artifacts.clear();
        let map = build(cas, &rows).unwrap();
        let (all, count) = install_plan(None, &map).unwrap();
        assert_eq!(count, 3002);
        for stride in [1, 3, 3001] {
            let mut seeded: BTreeSet<_> = rows.keys().step_by(stride).cloned().collect();
            seeded.insert("ffffffffffffffff".into());
            let mut links = Vec::new();
            let (pending, changed, names) = seeded_plan(&map, &seeded, |name, cid| {
                links.push((name.to_owned(), cid));
            })
            .unwrap();
            assert_eq!((changed, names), (all.len(), count));
            assert!(
                pending
                    .iter()
                    .eq(all.iter().filter(|(key, _)| !seeded.contains(*key)))
            );
            assert!(links.iter().eq(all.values().flat_map(|row| &row.artifacts)));
        }
    }

    #[test]
    fn seeded_counts_preserve_full_names_across_compactions_and_seed_gaps() {
        let mut rows = BTreeMap::new();
        let mut seeded = BTreeSet::new();
        let mut expected = BTreeSet::new();
        for i in 0..5000u64 {
            let key = format!("{:016x}", 2 * i);
            if i % 3 != 0 {
                seeded.insert(key.clone());
            }
            seeded.insert(format!("{:016x}", 2 * i + 1));
            let mut row = entry("ffffffffffffffff", b"shared");
            // Two aliases, long shared prefixes, and a repeat of every
            // name after the first buffer has grown several times.
            let hash = u64::MAX - i % 2500;
            for suffix in [".o", ".o.export"] {
                row.artifacts
                    .insert(format!("{hash:016x}{suffix}"), Sha256::of(key.as_bytes()));
            }
            expected.extend(row.artifacts.keys().cloned());
            rows.insert(key, row);
        }
        let map = build(MemoryCas::default().into_dyn(), &rows).unwrap();
        let mut links = rows.values().flat_map(|row| &row.artifacts);
        let (pending, changed, names) = seeded_plan(&map, &seeded, |name, cid| {
            let (key, expected) = links.next().unwrap();
            assert_eq!((name, cid), (key.as_str(), *expected));
        })
        .unwrap();
        assert!(links.next().is_none());
        assert_eq!((changed, names), (rows.len(), expected.len()));
        assert!(
            expanded(pending)
                .iter()
                .eq(rows.iter().filter(|(key, _)| !seeded.contains(*key)))
        );
    }

    #[test]
    fn pin_comparisons_use_full_link_names_not_storage_or_hash_alone() {
        let name = "0000000000000001.olean";
        let output = format!(r#""{name}""#);
        let pin = |file: &str| {
            let row = mapping::Row::with_files(output.clone(), vec![file.to_owned()]);
            PinEntry::resolve(row, |_| Some(Sha256::of(b"same"))).unwrap()
        };
        // Whitespace forces the general decoder and owned names, but
        // serialization produces exactly the same descriptor.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mapping");
        let text = format!(
            "\"{}\"\n[\"0000000000000000\", {output}]\n",
            mapping::SCHEMA
        );
        std::fs::write(&path, text).unwrap();
        let row = mapping::rows(&path).unwrap().pop_first().unwrap().1;
        let recorded = PinEntry::resolve(row, |_| Some(Sha256::of(b"same"))).unwrap();
        assert_eq!(pin(name), recorded);
        assert_ne!(pin(name), pin("0000000000000001"));
        assert_ne!(pin(name), pin("0000000000000001.ilean"));
    }

    #[test]
    fn pin_rows_preserve_opaque_outputs_and_all_links_across_leaves() {
        let cas = MemoryCas::default().into_dyn();
        let mut rows = inputs(1024);
        rows.first_entry().unwrap().get_mut().artifacts.clear();
        let last = rows.last_entry().unwrap().into_mut();
        last.output = "opaque descriptor".into();
        for i in 0..32 {
            let name = format!("0000000000000001.olean.part{i}");
            last.artifacts
                .insert(name.clone(), Sha256::of(name.as_bytes()));
        }
        let map = build(cas.clone(), &rows).unwrap();
        let pins = pin_entries(&map).unwrap();
        let rebuilt = build_pin(cas, &pins).unwrap();
        assert_eq!(rebuilt.root(), map.root());
        assert_eq!(entries(&rebuilt).unwrap(), rows);
    }

    #[test]
    fn replay_preserves_descriptors_and_checks_even_the_last_link() {
        let cas = MemoryCas::default().into_dyn();
        let mut rows = inputs(300);
        rows.last_entry().unwrap().get_mut().output =
            r#"{ "o": ["000000000000012b.ltar"] }"#.into();
        let map = build(cas, &rows).unwrap();
        let expected: BTreeMap<_, _> = rows.into_iter().map(|(k, v)| (k, v.output)).collect();
        assert_eq!(outputs(&map, None).unwrap(), expected);
        let wanted = HashSet::from(["0000000000000000", "000000000000012b"]);
        let selected = outputs(&map, Some(&wanted)).unwrap();
        assert_eq!(selected.len(), 2);
        for input in wanted.iter().copied() {
            assert_eq!(selected[input], expected[input]);
        }

        // A valid link after a SHA-256 artifact, but not itself SHA-256.
        let links = BTreeMap::from([
            (
                "0000000000000000.ir".into(),
                Value::Link(Sha256::of(b"ok").into()),
            ),
            ("ffffffffffffffff.ir".into(), Value::Link(map.root())),
        ]);
        let value = Value::Map(BTreeMap::from([
            ("output".into(), Value::String("null".into())),
            ("artifacts".into(), Value::Map(links)),
        ]));
        let bad = map.insert("ffffffffffffffff".into(), value).unwrap();
        assert!(outputs(&bad, None).is_err());
        assert!(outputs(&bad, Some(&wanted)).is_err());
        assert!(pin_entries(&bad).is_err());
        assert!(scan_rows(bad.scan(), |_| {}, |_, _| {}).is_err());
    }

    #[test]
    fn a_late_invalid_input_fails_before_storing_any_nodes() {
        let cas = Arc::new(MemoryCas::default());
        let mut all = inputs(3000);
        all.insert(
            "fffffffffffffffA".into(),
            entry("000000000000000a.ltar", b"a"),
        );
        assert!(build(cas.clone(), &all).is_err());
        assert!(cas.is_empty());
    }

    #[test]
    fn transfer_holds_only_changed_entries_and_their_new_artifacts() {
        let cas = MemoryCas::default().into_dyn();
        let mut all = inputs(3000);
        let old = build(cas.clone(), &all).unwrap();
        assert_eq!(transfer(None, &old).unwrap().artifacts.len(), 3000);
        assert_eq!(transfer(Some(&old), &old).unwrap(), Transfer::default());
        let edited = entry("00000000000000ff.ltar", b"edited");
        all.insert(format!("{:016x}", 7), edited.clone());
        all.insert(
            format!("{:016x}", 9000),
            entry("0000000000009000.ltar", b"new"),
        );
        let new = build(cas, &all).unwrap();
        let delta = transfer(Some(&old), &new).unwrap();
        assert_eq!(delta.entries.len(), 2);
        assert_eq!(delta.entries[&format!("{:016x}", 7)], edited);
        assert_eq!(delta.artifacts.len(), 2);
        assert!(delta.artifacts.contains_key("00000000000000ff.ltar"));
    }

    #[test]
    fn transfer_excludes_cids_supplied_by_later_removals() {
        let cas = MemoryCas::default().into_dyn();
        let removed = entry("0000000000000001.ltar", b"reused");
        let base = BTreeMap::from([("ffffffffffffffff".into(), removed)]);
        let old = build(cas.clone(), &base).unwrap();
        let rows = [
            entry("0000000000000002.ltar", b"reused"),
            entry("0000000000000003.ir", b"new"),
            entry("0000000000000003.ir", b"new"),
            entry("0000000000000003.c", b"new"),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, entry)| (format!("{i:016x}"), entry))
        .collect();
        let new = build(cas, &rows).unwrap();
        assert_eq!(transfer(None, &new).unwrap().artifacts.len(), 3);
        assert_eq!(full_plan(None, &new), (rows.clone(), 3));
        assert_eq!(full_plan(Some(&old), &new), (rows.clone(), 2));
        let delta = transfer(Some(&old), &new).unwrap();
        assert_eq!(delta.entries, rows);
        assert_eq!(
            delta.artifacts.keys().collect::<Vec<_>>(),
            ["0000000000000003.c", "0000000000000003.ir"]
        );
    }

    #[test]
    fn large_install_counts_match_transfers_after_late_removals() {
        let cas = MemoryCas::default().into_dyn();
        let base = BTreeMap::from([(
            "ffffffffffffffff".into(),
            entry("1111111111111111.ir", b"reused"),
        )]);
        let old = build(cas.clone(), &base).unwrap();
        let mut rows = inputs(4096);
        for (key, row) in &mut rows {
            // Repeat full names across compactions. A later removal supplies
            // every bare hash, but not the alias with a different CID.
            let hash = u64::MAX - u64::from_str_radix(key, 16).unwrap() % 2048;
            row.artifacts
                .insert(format!("{hash:016x}"), Sha256::of(b"reused"));
            row.artifacts
                .insert(format!("{hash:016x}.o.export"), Sha256::of(key.as_bytes()));
        }
        let new = build(cas, &rows).unwrap();
        for from in [None, Some(&old)] {
            let expected = transfer(from, &new).unwrap();
            assert_eq!(
                full_plan(from, &new),
                (expected.entries, expected.artifacts.len())
            );
        }
    }

    #[test]
    fn upload_plan_keeps_the_last_eligible_link_per_name_in_name_order() {
        let cas = MemoryCas::default().into_dyn();
        let name = "0000000000000002.ir";
        let other = "0000000000000001.c";
        let old = build(
            cas.clone(),
            &BTreeMap::from([("ffffffffffffffff".into(), entry(other, b"reused"))]),
        )
        .unwrap();
        let rows = [
            entry(name, b"first"),
            entry(other, b"last"),
            entry(name, b"last"),
            entry(name, b"reused"),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, entry)| (format!("{i:016x}"), entry))
        .collect();
        let new = build(cas, &rows).unwrap();
        for (base, expected) in [(None, b"reused".as_slice()), (Some(&old), b"last")] {
            assert_eq!(full_plan(base, &new), (rows.clone(), 2));
            let plan = upload_plan(base, &new).unwrap();
            assert_eq!(plan.changed, 4);
            assert_eq!(
                plan.artifacts,
                [
                    (other.into(), Sha256::of(b"last")),
                    (name.into(), Sha256::of(expected)),
                ]
            );
        }
        let unchanged = upload_plan(Some(&new), &new).unwrap();
        assert_eq!(unchanged.changed, 0);
        assert!(unchanged.artifacts.is_empty());
    }

    #[test]
    fn upload_plan_resolves_prefix_ties_by_full_name_then_input_order() {
        let cas = MemoryCas::default().into_dyn();
        // Interleave equal prefixes, different suffixes of the same hash,
        // and exact repeats with different CIDs across many leaves.
        let rows = (0..2048u64)
            .map(|i| {
                let prefix = ["ff000000", "00000001", "00ffffff"][i as usize % 3];
                let suffix = ["", ".olean.private", ".olean", ".ir.sig"][i as usize % 4];
                let name = format!("{prefix}{:08x}{suffix}", i % 17);
                (format!("{i:016x}"), entry(&name, &i.to_le_bytes()))
            })
            .collect();
        let old = build(
            cas.clone(),
            &BTreeMap::from([(
                "ffffffffffffffff".into(),
                entry("ffffffffffffffff.c", &2047u64.to_le_bytes()),
            )]),
        )
        .unwrap();
        let new = build(cas, &rows).unwrap();
        for base in [None, Some(&old)] {
            let expected = transfer(base, &new).unwrap();
            let plan = upload_plan(base, &new).unwrap();
            assert_eq!(plan.changed, rows.len());
            assert_eq!(
                plan.artifacts,
                expected.artifacts.into_iter().collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn upload_plan_checks_input_keys_even_though_it_does_not_keep_them() {
        let cas = MemoryCas::default().into_dyn();
        let empty = build(cas.clone(), &BTreeMap::new()).unwrap();
        let value = entry("0000000000000001.ir", b"valid").to_value();
        let bad = LexiconTree::build(cas, [(Bytes::from_static(b"not-a-key"), value)]).unwrap();
        assert!(outputs(&bad, None).is_err());
        assert!(pin_entries(&bad).is_err());
        assert!(seeded_plan(&bad, &BTreeSet::new(), |_, _| {}).is_err());
        for base in [None, Some(&empty)] {
            assert!(install_plan(base, &bad).is_err());
            assert!(upload_plan(base, &bad).is_err());
        }
    }

    #[test]
    fn transfers_reject_malformed_entries_on_either_side_of_a_diff() {
        let cas = MemoryCas::default().into_dyn();
        let empty = build(cas.clone(), &BTreeMap::new()).unwrap();
        let mut rows = inputs(300);
        rows.insert("ffffffffffffffff".into(), entry("bad.art", b"bad"));
        let bad = build(cas, &rows).unwrap();
        assert!(outputs(&bad, None).is_err());
        assert!(pin_entries(&bad).is_err());
        assert!(upload_plan(None, &bad).is_err());
        for (from, to) in [(&empty, &bad), (&bad, &empty)] {
            assert!(install_plan(Some(from), to).is_err());
            assert!(upload_plan(Some(from), to).is_err());
            assert!(transfer(Some(from), to).is_err());
        }
    }

    #[test]
    fn transfers_propagate_diff_errors_after_valid_changes() {
        let cas = Arc::new(MemoryCas::default());
        let rows = inputs(3000);
        let root = build(cas.clone(), &rows).unwrap().root();
        let partial = MemoryCas::default().into_dyn();
        // Omit the last leaf, so the walk can yield changes before it fails.
        let last = rows.last_key_value().unwrap().0.as_bytes();
        for fact in cas.facts() {
            let node = Value::decode_with_profile(fact.bytes(), DecodeProfile::Bdasl).unwrap();
            if let Some(Node::Leaf(items)) = LexiconLayout::decode(node)
                && items.last().unwrap().0.as_ref() == last
            {
                continue;
            }
            partial.put(fact.bytes().clone()).unwrap();
        }
        let empty = build(partial.clone(), &BTreeMap::new()).unwrap();
        let broken = LexiconTree::open(partial, root);
        assert!(matches!(outputs(&broken, None), Err(Error::Map { .. })));
        let mut visited = 0;
        assert!(matches!(
            scan_rows(broken.scan(), |_| visited += 1, |_, _| {}),
            Err(Error::Map { .. })
        ));
        assert!(visited > 0 && visited < rows.len());
        assert!(matches!(
            seeded_plan(&broken, &BTreeSet::new(), |_, _| {}),
            Err(Error::Map { .. })
        ));
        assert!(empty.diff_iter(&broken).unwrap().next().unwrap().is_ok());
        for base in [None, Some(&empty)] {
            assert!(matches!(
                install_plan(base, &broken),
                Err(Error::Map { .. })
            ));
            assert!(matches!(upload_plan(base, &broken), Err(Error::Map { .. })));
        }
        assert!(matches!(
            transfer(Some(&empty), &broken),
            Err(Error::Map { .. })
        ));
    }

    #[test]
    fn copying_nodes_skips_shared_subtrees_and_never_copies_artifacts() {
        let local = MemoryCas::default().into_dyn();
        let remote: Arc<dyn Cas> =
            Arc::new(store(MemoryKv::default().into_dyn(), "linux-x86_64/t").unwrap());
        let mut all = inputs(5000);
        let old = build(local.clone(), &all).unwrap();
        // The revision pointer written by the original Lake pool writer.
        let published = "bafyr4icwfdzakglr3qkg2h34fykz2pi54ltce43errkl2dcliottrsuvkm"
            .parse()
            .unwrap();
        assert_eq!(old.root(), published);
        let first = copy_nodes(&*local, &*remote, published).unwrap();
        assert!(first > 2);
        assert_eq!(
            entries(&LexiconTree::open(remote.clone(), published)).unwrap(),
            all
        );
        assert_eq!(copy_nodes(&*local, &*remote, published).unwrap(), 0);
        all.insert(
            format!("{:016x}", 1),
            entry("00000000000000ee.ltar", b"edited"),
        );
        let new = build(local.clone(), &all).unwrap();
        let changed = copy_nodes(&*local, &*remote, new.root()).unwrap();
        assert!(0 < changed && changed < first / 4, "{changed} of {first}");
        let fresh = MemoryCas::default().into_dyn();
        let total = copy_nodes(&*remote, &*fresh, new.root()).unwrap();
        assert!(total >= first);
        assert_eq!(entries(&LexiconTree::open(fresh, new.root())).unwrap(), all);
    }

    #[test]
    fn only_widen_uploads_of_small_nodes_to_slow_stores() {
        let source = MemoryCas::default().into_dyn();
        let mut packer = Packer::default();
        let mut packed = |size| {
            let key = source.put(vec![0; size].into()).unwrap();
            packer
                .pack(source.get_fact(&key).unwrap().unwrap())
                .unwrap()
        };
        let mut level: Vec<_> = (0..=WORKERS).map(|_| packed(512 * 1024)).collect();
        assert_eq!(map_upload_width(false, &level), WORKERS);
        assert_eq!(map_upload_width(true, &level[..WORKERS]), WORKERS);
        assert_eq!(map_upload_width(true, &level), 48);
        level[WORKERS] = packed(512 * 1024 + 1);
        assert_eq!(map_upload_width(true, &level), WORKERS);
    }

    #[test]
    fn failed_leaf_upload_holds_back_parents_and_retries_from_partial_pool() {
        use covalence_kv_trait::{Error as KvError, KvFuture, ready};

        struct RejectLeaf {
            pool: Arc<dyn Kv>,
            key: String,
        }
        impl Kv for RejectLeaf {
            fn get(&self, key: &[u8]) -> std::result::Result<Option<Bytes>, KvError> {
                // Exercise the slow-probe path without asserting wall time.
                std::thread::sleep(Duration::from_millis(5));
                self.pool.get(key)
            }
            fn put(&self, _: &[u8], _: Bytes) -> std::result::Result<(), KvError> {
                panic!("node creation must be conditional")
            }
            fn put_new(&self, key: &[u8], value: Bytes) -> std::result::Result<bool, KvError> {
                if key == self.key.as_bytes() {
                    return Err(KvError::Io {
                        source: std::io::Error::other("rejected leaf"),
                    });
                }
                self.pool.put_new(key, value)
            }
            fn aget<'a>(&'a self, key: &'a [u8]) -> KvFuture<'a, Option<Bytes>> {
                ready(self.get(key))
            }
            fn aput<'a>(&'a self, key: &'a [u8], value: Bytes) -> KvFuture<'a, ()> {
                ready(self.put(key, value))
            }
        }

        let source = Arc::new(MemoryCas::default());
        let rows = inputs(10_000);
        let root = build(source.clone(), &rows).unwrap().root();
        let levels = node_levels(root, |keys| {
            keys.iter()
                .map(|key| read_node(&*source, key))
                .collect::<Result<Vec<_>>>()
        })
        .unwrap();
        let (leaves, parents) = levels.split_last().unwrap();
        assert!(leaves.len() > ARCHIVE_WORKERS);
        let pool = MemoryKv::default().into_dyn();
        let remote = Arc::new(store(pool.clone(), "scope").unwrap());
        let leaf = leaves.last().unwrap().claim();
        let reject = RejectLeaf {
            pool,
            key: remote.key(&leaf.raw_blake3().unwrap()),
        };
        let failing = store(Arc::new(reject), "scope").unwrap();
        assert!(matches!(
            copy_nodes(&*source, &failing, root),
            Err(Error::Cas { .. })
        ));
        assert!(!remote.has(leaf).unwrap());
        for parent in parents.iter().flatten() {
            assert!(!remote.has(parent.claim()).unwrap());
        }
        let held = leaves
            .iter()
            .filter(|f| remote.has(f.claim()).unwrap())
            .count();
        assert!(held > 0);
        assert_eq!(
            copy_nodes(&*source, &*remote, root).unwrap(),
            source.len() - held
        );
        assert_eq!(entries(&LexiconTree::open(remote, root)).unwrap(), rows);
    }

    #[test]
    fn downloads_store_the_same_nodes_and_skip_unchanged_subtrees() {
        let source = Arc::new(MemoryCas::default());
        let db = Arc::new(covalence_cas_sqlite::SqliteCas::open_in_memory().unwrap());
        let mut rows = inputs(5000);
        let root = build(source.clone(), &rows).unwrap().root();
        let count = download_nodes(&*source, &*db, root).unwrap();
        assert_eq!(count, source.len());
        assert!(count > 32);
        for fact in source.facts() {
            assert_eq!(db.get_fact(fact.claim()).unwrap().unwrap(), fact);
        }
        assert_eq!(
            download_nodes(&MemoryCas::default(), &*db, root).unwrap(),
            0
        );

        rows.insert(format!("{:016x}", 7), entry("0000000000000007.ir", b"new"));
        let next = build(source.clone(), &rows).unwrap().root();
        assert_eq!(
            download_nodes(&*source, &*db, next).unwrap(),
            source.len() - count
        );
        assert_eq!(entries(&LexiconTree::open(db, next)).unwrap(), rows);
    }

    #[test]
    fn wide_copies_round_trip_checked_nodes_and_reuse_the_cached_tree() {
        let source = Arc::new(MemoryCas::default());
        let mut rows = inputs(24_000);
        for entry in rows.values_mut() {
            entry.output = format!(r#"{{"o":{},"extra":"{}"}}"#, entry.output, "x".repeat(512));
        }
        let root = build(source.clone(), &rows).unwrap().root();
        let db = Arc::new(covalence_cas_sqlite::SqliteCas::open_in_memory().unwrap());
        assert!(source.len() > PACK_LEVEL);
        assert_eq!(download_nodes(&*source, &*db, root).unwrap(), source.len());
        assert_eq!(
            download_nodes(&MemoryCas::default(), &*db, root).unwrap(),
            0
        );
        let remote = Arc::new(MemoryCas::default());
        assert_eq!(copy_nodes(&*db, &*remote, root).unwrap(), source.len());
        assert_eq!(
            copy_nodes(&MemoryCas::default(), &*remote, root).unwrap(),
            0
        );
        for fact in source.facts() {
            assert_eq!(remote.get_fact(fact.claim()).unwrap().unwrap(), fact);
        }
        assert_eq!(entries(&LexiconTree::open(remote, root)).unwrap(), rows);
    }

    #[test]
    fn staged_batches_check_reconstructed_bytes_and_stop_on_either_failure() {
        let source = MemoryCas::default().into_dyn();
        let mut packer = Packer::default();
        let mut level: Vec<_> = (0..3 * NODE_BATCH)
            .map(|i| {
                let key = source.put(vec![i as u8; 8192].into()).unwrap();
                packer
                    .pack(source.get_fact(&key).unwrap().unwrap())
                    .unwrap()
            })
            .collect();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nodes.db");
        drop(covalence_cas_sqlite::SqliteCas::open(&path).unwrap());
        let read_only = covalence_cas_sqlite::SqliteCas::open_read_only(&path).unwrap();
        assert!(matches!(
            commit_level(&read_only, &level),
            Err(Error::Cas { .. })
        ));

        // A valid frame for the wrong CID must fail before its batch reaches the CAS.
        let wrong = *level[0].cid();
        let Payload::Packed { cid, .. } = &mut level[NODE_BATCH + 1] else {
            panic!("expected packed node")
        };
        *cid = wrong;
        let target = MemoryCas::default();
        assert!(matches!(
            commit_level(&target, &level),
            Err(Error::Cid { .. })
        ));
        assert_eq!(target.len(), NODE_BATCH);
        assert!(!target.has(level[NODE_BATCH].cid()).unwrap());
    }

    #[test]
    fn only_slow_bucket_reads_widen_the_next_wave() {
        let slow = Some(Duration::from_millis(20));
        assert_eq!(map_read_width(true, slow), 4);
        assert_eq!(map_read_width(false, None), WORKERS);
        assert_eq!(map_read_width(false, Some(Duration::ZERO)), WORKERS);
        assert_eq!(map_read_width(false, slow), ARCHIVE_WORKERS);
    }

    #[test]
    fn missing_tail_of_a_wide_level_leaves_cached_siblings_intact() {
        use covalence_cas_trait::Put;

        let source = Arc::new(MemoryCas::default());
        let root = build(source.clone(), &inputs(10_000)).unwrap().root();
        let local = MemoryCas::default();
        let remote = MemoryCas::default();
        // Keep one leaf only locally. Withhold the last leaf in fetch order.
        let levels = node_levels(root, |keys| {
            keys.iter()
                .map(|key| read_node(&*source, key))
                .collect::<Result<Vec<_>>>()
        })
        .unwrap();
        let leaves = levels.last().unwrap();
        assert!(leaves.len() > ARCHIVE_WORKERS + 2);
        let cached = &leaves[0];
        let missing = leaves.last().unwrap();
        local.put_fact(cached.clone()).unwrap();
        for fact in levels.iter().flatten() {
            if fact != cached && fact != missing {
                remote.put_fact(fact.clone()).unwrap();
            }
        }
        assert!(download_nodes(&remote, &local, root).is_err());
        assert_eq!(local.len(), 1);
        assert_eq!(
            local.get_fact(cached.claim()).unwrap().as_ref(),
            Some(cached)
        );
        remote.put_fact(missing.clone()).unwrap();
        assert_eq!(
            download_nodes(&remote, &local, root).unwrap(),
            source.len() - 1
        );
        for fact in source.facts() {
            assert_eq!(local.get_fact(fact.claim()).unwrap().unwrap(), fact);
        }
    }

    #[test]
    fn corrupt_child_aborts_download_before_any_writes_and_can_be_retried() {
        let kv = MemoryKv::default().into_dyn();
        let remote = Arc::new(store(kv.clone(), "scope").unwrap());
        let rows = inputs(3000);
        let root = build(remote.clone(), &rows).unwrap().root();
        let branch = read_node(&*remote, &root.into()).unwrap();
        let child = branch.children.last().unwrap();
        let key = remote.key(&child.raw_blake3().unwrap());
        let saved = kv.get(key.as_bytes()).unwrap().unwrap();
        let local = Arc::new(MemoryCas::default());
        // A valid compressed node, but under the wrong CID.
        let sibling = remote.key(&branch.children[0].raw_blake3().unwrap());
        let wrong = kv.get(sibling.as_bytes()).unwrap().unwrap();
        assert_ne!(saved, wrong);
        kv.put(key.as_bytes(), wrong).unwrap();
        assert!(matches!(
            download_nodes(&*remote, &*local, root),
            Err(Error::Cas { .. })
        ));
        assert!(local.is_empty());
        kv.put(key.as_bytes(), saved).unwrap();
        download_nodes(&*remote, &*local, root).unwrap();
        assert_eq!(entries(&LexiconTree::open(local, root)).unwrap(), rows);
    }

    #[test]
    fn invalid_leaf_with_matching_digest_aborts_before_writing_siblings() {
        use covalence_lib_cid::{Codec, HashFn};

        let from = MemoryCas::default().into_dyn();
        let good = LexiconLayout::encode(&Node::Leaf(vec![("a".into(), Value::Null)]))
            .unwrap()
            .encode()
            .unwrap();
        let raw = from.put(good.clone().into()).unwrap();
        assert!(read_node(&*from, &raw).is_err());
        let mut bad_key = good.clone();
        // Replace the one-byte key with a text string of the same length.
        let key = bad_key.len() - 3;
        assert_eq!(bad_key[key], 0x41);
        bad_key[key] = 0x61;
        let mut bad_value = good.clone();
        bad_value.pop();
        bad_value.extend([0x81, 0x61, 0xff]); // Invalid UTF-8 inside a nested value.
        for bad in [bad_key, bad_value] {
            let to = MemoryCas::default();
            from.put(bad.clone().into()).unwrap();
            let children =
                [("a", &good), ("b", &bad)].map(|(key, bytes)| covalence_cas_prolly::Child {
                    key: key.into(),
                    count: 1,
                    cid: Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, bytes),
                });
            let parent = LexiconLayout::encode(&Node::Branch(children.into())).unwrap();
            from.put(parent.encode().unwrap().into()).unwrap();
            let root = parent.cid().unwrap();
            assert!(download_nodes(&*from, &to, root).is_err());
            assert!(copy_nodes(&*from, &to, root).is_err());
            assert!(to.is_empty());
        }
    }

    #[test]
    fn copying_nodes_rejects_a_raw_block_as_a_child() {
        let from = MemoryCas::default().into_dyn();
        let to = MemoryCas::default().into_dyn();
        let raw = from.put(Bytes::from_static(b"artifact")).unwrap();
        let branch = Node::Branch(vec![covalence_cas_prolly::Child {
            key: "key".into(),
            count: 1,
            cid: raw.cast().unwrap(),
        }]);
        let record = LexiconLayout::encode(&branch).unwrap();
        let root = record.cid().unwrap();
        from.put(record.encode().unwrap().into()).unwrap();

        assert!(copy_nodes(&*from, &*to, root).is_err());
        assert!(download_nodes(&*from, &*to, root).is_err());
        assert!(!to.has(&raw).unwrap());
        assert!(!to.has(&root.into()).unwrap());
    }

    #[test]
    fn revision_keys_reject_escapes() {
        let commit = "a".repeat(40);
        let key = revision_key("linux-x86_64/t", "o/r", &commit, "pkg").unwrap();
        assert_eq!(key, format!("lake/linux-x86_64/t/rev/o/r/{commit}/pkg"));
        assert!(revision_key("linux-x86_64/t", "o/../r", &commit, "p").is_err());
        assert!(revision_key("linux-x86_64/t", "o/r", "HEAD", "p").is_err());
    }
}
