//! Build manifests: every file under a workspace's build folders for one
//! source tree, so a restore of that tree places them without running Lake.
//!
//! `build` records one from the clean tree it checked, after Lake recorded
//! every package's outputs, and `put` publishes it under
//! `lake/<scope>/builds/<namespace>/<lake>/<tree>` as Zstandard JSON
//! `{"lake": .., "tree": .., "targets": [..], "files": {<path>: {"link": <artifact>} | {"text": <contents>}}}`.
//! `<tree>` is the Git tree of `HEAD` and `<lake>` the first 16 digits of the
//! digest of the Lake that wrote the traces, which the manifest holds whole;
//! the scope covers the platform and toolchain.
//!
//! A restore whose tree, scope and Lake match, and whose host cache holds
//! every artifact the manifest names, places the files and runs no Lake:
//! outputs as hard links into Lake's artifact cache, as Lake's own no-op
//! makes them, and traces and hash files as recorded. Lake traces name
//! artifacts, not paths, so they hold for any checkout of the tree.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    env, fs, io,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use covalence_kv_trait::Kv;
use covalence_lib_data::Bytes;
use covalence_lib_serde::{
    Deserialize, Serialize,
    serde::{Serializer, de},
};
use sha2::{Digest, Sha256};

use crate::{
    error::{Error, IoResult, Result, invalid, json},
    mapping, overlay,
    project::{Package, Project, digest},
    storage::parallel_with,
};

/// Names the build a restore placed, until Lake builds anything else.
const PLACED: &str = ".lake/build/.cov-lake-placed";

/// Forget the placed build before Lake changes the build folders.
pub(crate) fn forget(project: &Project) -> Result<()> {
    match fs::remove_file(project.root.join(PLACED)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(Error::Io {
            operation: "forget the placed build".into(),
            source,
        }),
    }
}

/// The largest file a manifest carries inline; Lake's traces and hash files
/// are far smaller.
const TEXT_LIMIT: u64 = 1 << 20;
/// All presence probes contend on one artifact directory.
const PRESENCE_WORKERS: usize = 4;
/// Build directories, in contrast, span the whole workspace.
const DIRECTORY_WORKERS: usize = 32;
/// Adjacent paths share directories. Limit contention on links and atomic
/// renames without serializing the writes of inline files.
const PLACEMENT_WORKERS: usize = 6;

/// The fully expanded build manifest.
pub(crate) type Manifest = Build<BTreeMap<String, Content>>;

/// Recording needs random access to look up companion hash files.
#[cfg(unix)]
type Capture = Build<BTreeMap<String, Content<String, Inline>>>;

/// Placement only scans the paths and hands them to the workers.
/// Neither the paths nor the contents need room to grow.
type Placement = Build<Vec<(Box<str>, Content<Box<str>, Inline>)>>;

// Setup files and traces of modules with the same imports often differ
// only near their ends. Share equal blocks across large inline files while
// recording or waiting for the seed and maps. Keep small sidecars plain.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", from = "Box<str>")]
pub(crate) enum Inline {
    Plain(Box<str>),
    Blocks(Box<[Arc<[u8]>]>),
}

impl From<Box<str>> for Inline {
    fn from(text: Box<str>) -> Self {
        Self::Plain(text)
    }
}

impl Serialize for Inline {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.text())
    }
}

impl Inline {
    fn shareable(text: &str) -> bool {
        (32 * 1024..=TEXT_LIMIT as usize).contains(&text.len())
    }

    // Blocks can split a code point. Reassemble one validated file at a time,
    // for the JSON writer or when a large .hash file supplies a copy hint.
    fn text(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::Plain(text) => text.as_ref().into(),
            Self::Blocks(blocks) => String::from_utf8(blocks.concat())
                .expect("blocks preserve the original UTF-8 bytes")
                .into(),
        }
    }

    fn share(&mut self, text: &str) -> Option<Self> {
        // Work on validated bytes: UTF-8 characters may cross boundaries.
        // Don't fragment unrelated files to save a handful of blocks.
        const BLOCK: usize = 4096;
        let chunks = text.as_bytes().chunks(BLOCK);
        let count = chunks.len();
        let (prior, equal) = match self {
            Self::Plain(old) => {
                let other = old.as_bytes().chunks(BLOCK);
                (
                    other.len(),
                    chunks.zip(other).filter(|(a, b)| a == b).count(),
                )
            }
            Self::Blocks(old) => (
                old.len(),
                chunks
                    .zip(old.iter())
                    .filter(|(a, b)| *a == b.as_ref())
                    .count(),
            ),
        };
        if 2 * equal < count.max(prior) {
            return None;
        }
        if let Self::Plain(old) = self {
            *self = Self::Blocks(old.as_bytes().chunks(BLOCK).map(Arc::from).collect());
        }
        let Self::Blocks(last) = self else {
            return None;
        };
        let blocks =
            text.as_bytes()
                .chunks(BLOCK)
                .enumerate()
                .map(|(i, bytes)| match last.get(i) {
                    Some(old) if old.as_ref() == bytes => old.clone(),
                    _ => Arc::from(bytes),
                });
        Some(Self::Blocks(blocks.collect()))
    }

    fn bytes(&self) -> std::borrow::Cow<'_, [u8]> {
        match self {
            Self::Plain(text) => text.as_bytes().into(),
            Self::Blocks(blocks) => blocks.concat().into(),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(crate = "covalence_lib_serde::serde", rename_all = "lowercase")]
pub(crate) enum Content<S = String, T = S> {
    /// A hard link to this file of Lake's artifact cache.
    Link(S),
    /// A file with these contents.
    Text(T),
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
pub(crate) struct Build<F> {
    pub lake: String,
    pub tree: String,
    /// The Lake targets the build checked.
    pub targets: Vec<String>,
    /// Every file under the build folders, by path from the workspace root.
    #[serde(
        bound(deserialize = "F: FileTable<'de>"),
        deserialize_with = "read_files"
    )]
    pub files: F,
}

// All readers use the same manifest schema. Only a restore needs to
// retain the published files; a publisher just checks them for validity.
trait FileTable<'de>: Sized {
    fn read<M: de::MapAccess<'de>>(map: M) -> std::result::Result<Self, M::Error>;
}

fn read_files<'de, D: de::Deserializer<'de>, F: FileTable<'de>>(
    reader: D,
) -> std::result::Result<F, D::Error> {
    struct Files<F>(std::marker::PhantomData<F>);

    impl<'de, F: FileTable<'de>> de::Visitor<'de> for Files<F> {
        type Value = F;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a map")
        }

        fn visit_map<M: de::MapAccess<'de>>(self, map: M) -> std::result::Result<F, M::Error> {
            F::read(map)
        }
    }

    reader.deserialize_map(Files(std::marker::PhantomData))
}

// Manifests are written in path order. Keep that run directly for
// placement instead of building a tree and then indexing it again.
fn read_entries<'de, M: de::MapAccess<'de>, S: Ord + Deserialize<'de>, V: Deserialize<'de>, F>(
    mut map: M,
    ordered: impl FnOnce(Vec<(S, V)>) -> F,
    unordered: impl FnOnce(BTreeMap<S, V>) -> F,
) -> std::result::Result<F, M::Error> {
    let mut entries = Vec::new();
    while let Some((path, content)) = map.next_entry::<S, V>()? {
        if entries.last().is_some_and(|(prev, _)| prev >= &path) {
            // Older readers accept arbitrary order and keep the last
            // value for a repeated path. Resume ordinary insertion
            // rather than relying on collect's choice of duplicate.
            let mut files: BTreeMap<_, _> = entries.into_iter().collect();
            files.insert(path, content);
            while let Some((path, content)) = map.next_entry()? {
                files.insert(path, content);
            }
            return Ok(unordered(files));
        }
        entries.push((path, content));
    }
    Ok(ordered(entries))
}

impl<'de, K: Ord + Deserialize<'de>, V: Deserialize<'de>> FileTable<'de> for Vec<(K, V)> {
    fn read<M: de::MapAccess<'de>>(map: M) -> std::result::Result<Self, M::Error> {
        read_entries(map, |entries| entries, |files| files.into_iter().collect())
    }
}

impl<'de> FileTable<'de> for BTreeMap<String, Content> {
    fn read<M: de::MapAccess<'de>>(map: M) -> std::result::Result<Self, M::Error> {
        read_entries(map, |entries| entries.into_iter().collect(), |files| files)
    }
}

// Borrow unescaped paths and contents from the recording. Escaped
// strings compare by their decoded value, just as in the owned map.
#[derive(Deserialize, Serialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(crate = "covalence_lib_serde::serde", transparent)]
struct Recorded<'a>(#[serde(borrow)] std::borrow::Cow<'a, str>);

// Only needed to write a replacement or resolve possible duplicates.
// Keep the same flat layout as placement, but serialize as a JSON map.
struct RecordedFiles<'a>(Vec<(Recorded<'a>, Content<Recorded<'a>>)>);

impl<'de> FileTable<'de> for RecordedFiles<'de> {
    fn read<M: de::MapAccess<'de>>(map: M) -> std::result::Result<Self, M::Error> {
        Vec::read(map).map(Self)
    }
}

impl<'a> RecordedFiles<'a> {
    fn build(raw: &'a [u8]) -> Result<Build<Self>> {
        serde_json::from_slice(raw).map_err(|source| Error::Json {
            operation: "read cache metadata".into(),
            source,
        })
    }
}

impl Serialize for RecordedFiles<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.iter().map(|(path, content)| (path, content)))
    }
}

struct CheckedString;

impl<'de> Deserialize<'de> for CheckedString {
    fn deserialize<D: de::Deserializer<'de>>(reader: D) -> std::result::Result<Self, D::Error> {
        // Require a valid string (including escapes and UTF-8), not an
        // arbitrary JSON value. Discard it only after decoding it as such.
        reader.deserialize_str(Self)
    }
}

impl de::Visitor<'_> for CheckedString {
    type Value = Self;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a string")
    }

    fn visit_str<E>(self, _: &str) -> std::result::Result<Self, E> {
        Ok(self)
    }
}

// An occupied build needs only the links for presence checks. Borrow paths
// until the usual ordering and last-key-wins rules have resolved duplicates.
type Links = Build<Vec<Box<str>>>;

impl<'de> FileTable<'de> for Vec<Box<str>> {
    fn read<M: de::MapAccess<'de>>(map: M) -> std::result::Result<Self, M::Error> {
        let entries = Vec::<(Recorded<'de>, Content<Box<str>, CheckedString>)>::read(map)?;
        Ok(entries
            .into_iter()
            .filter_map(|(_, content)| match content {
                Content::Link(name) => Some(name),
                Content::Text(CheckedString) => None,
            })
            .collect())
    }
}

#[derive(Default)]
struct CheckedFiles {
    // A strictly increasing run has no duplicate paths. Otherwise the
    // caller needs the full decoder to report the distinct file count.
    // Leave it unset when checking only the published targets in batches.
    ordered_count: Option<usize>,
    // Only the two endpoints are needed to validate order across batches.
    first: Option<String>,
    last: Option<String>,
}

impl<'de> FileTable<'de> for CheckedFiles {
    fn read<M: de::MapAccess<'de>>(mut map: M) -> std::result::Result<Self, M::Error> {
        let mut first = None;
        let mut previous = None;
        let mut count = 0;
        let mut ordered = true;
        while let Some(path) = map.next_key::<Recorded<'de>>()? {
            // Even overwritten entries must be well-formed.
            map.next_value::<Content<CheckedString>>()?;
            if previous.as_ref().is_some_and(|last| last >= &path) {
                ordered = false;
            }
            if first.is_none() {
                first = Some(path.0.to_string());
            }
            previous = Some(path);
            count += 1;
        }
        Ok(Self {
            ordered_count: ordered.then_some(count),
            first,
            last: previous.map(|p| p.0.into_owned()),
        })
    }
}

fn published(kv: &dyn Kv, key: &str) -> Result<Option<Bytes>> {
    kv.get(key.as_bytes())
        .map_err(store_error("read build manifest"))
}

fn decompress(frame: &[u8], destination: impl io::Write) -> Result<()> {
    zstd::stream::copy_decode(frame, destination).operation("decode build manifest")
}

// Keep the coverage query tied to the bytes whose targets we checked.
struct Recording<'a> {
    raw: &'a [u8],
    manifest: Build<CheckedFiles>,
}

impl<'a> Recording<'a> {
    fn parse(raw: &'a [u8]) -> Result<Self> {
        Ok(Self {
            raw,
            manifest: json(raw)?,
        })
    }

    // A validated file map contains only strings and
    // single-key link/text objects. Compare the header in serializer order;
    // the map then needs only compact separators and canonical escapes.
    // Leave alternate JSON spellings to the existing normalizing writer.
    fn compact(&self) -> Result<bool> {
        Ok(self.after_header()?.is_some_and(Self::compact_files))
    }

    fn after_header(&self) -> Result<Option<&[u8]>> {
        let Build {
            lake,
            tree,
            targets,
            ..
        } = &self.manifest;
        let header = crate::error::encode(&Manifest {
            lake: lake.clone(),
            tree: tree.clone(),
            targets: targets.clone(),
            files: BTreeMap::new(),
        })?;
        Ok(header
            .strip_suffix(b"}}")
            .and_then(|prefix| self.raw.strip_prefix(prefix)))
    }

    fn compact_files(files: &[u8]) -> bool {
        let mut quoted = false;
        let mut bytes = files.iter();
        while let Some(&byte) = bytes.next() {
            match byte {
                b'"' => quoted = !quoted,
                // JSON already validated the escape. The writer never
                // escapes slashes and may shorten or lowercase Unicode escapes.
                b'\\' if matches!(bytes.next(), Some(b'/' | b'u')) => return false,
                b' ' | b'\n' | b'\r' | b'\t' if !quoted => return false,
                _ => {}
            }
        }
        true
    }

    fn covered(&self, kv: &dyn Kv, key: &str) -> Result<bool> {
        use io::Read;
        let Some(frame) = published(kv, key)? else {
            return Ok(false);
        };
        let mut decoder =
            zstd::Decoder::with_buffer(&frame[..]).operation("decode build manifest")?;
        let mut buffer = vec![0; 128 * 1024];
        let mut matched = 0;
        loop {
            let n = decoder
                .read(&mut buffer)
                .operation("decode build manifest")?;
            if n == 0 {
                // Only equality through EOF proves coverage. A shorter prefix
                // might be a complete manifest or truncated JSON.
                return Ok(matched == self.raw.len()
                    || json::<Build<CheckedFiles>>(&self.raw[..matched])?
                        .covers(&self.manifest.targets));
            }
            if !self.raw[matched..].starts_with(&buffer[..n]) {
                // Replay the equal prefix from the validated recording, then
                // continue the same decoder. A narrow build can be covered by
                // a much larger publication; check it without retaining it.
                let bytes = self.raw[..matched].chain(&buffer[..n]).chain(decoder);
                let build = match Build::<CheckedFiles>::batches::<CheckedString>(
                    bytes,
                    ReadMode::Coverage,
                    |_, _, _| {},
                )? {
                    Some(build) => build,
                    None => Build::<CheckedFiles>::decode(&frame)?,
                };
                return Ok(build.covers(&self.manifest.targets));
            }
            matched += n;
        }
    }

    fn publish(self, kv: &dyn Kv, key: &str) -> Result<usize> {
        // Any build of the tree serves; one that checked fewer targets gives way.
        let covered = self.covered(kv, key)?;
        let raw = self.raw;
        if let Some(count) = self.manifest.files.ordered_count {
            if covered {
                return Ok(count);
            }
            // The writer would reproduce these exact bytes. Compress them
            // without collecting and re-escaping every inline build file.
            if self.compact()? {
                let bytes = zstd::encode_all(raw, 9).operation("encode build manifest")?;
                publish_frame(kv, key, bytes)?;
                return Ok(count);
            }
        }
        // Decode from the same bytes we checked, not a second read that
        // could race another recording. Keep last-key-wins and canonical order.
        let manifest = RecordedFiles::build(raw)?;
        if !covered {
            manifest.put(kv, key)?;
        }
        Ok(manifest.files.0.len())
    }
}

impl<F> Build<F> {
    /// Whether the build checked every one of `targets`; none asks for no
    /// particular target.
    pub fn covers(&self, targets: &[String]) -> bool {
        // Replays commonly ask for the recorded targets in the same order,
        // possibly skipping some. Check that case in one pass without a set.
        let mut published = self.targets.iter();
        for (i, target) in targets.iter().enumerate() {
            if published.any(|name| name == target) {
                continue;
            }
            if i == 0 {
                return false; // The first search already examined every name.
            }
            // Order and multiplicity don't matter. An earlier name can cover
            // any remaining request, including the one we just failed to find.
            let mut missing: HashSet<_> = targets[i..].iter().collect();
            for name in &self.targets {
                missing.remove(name);
                if missing.is_empty() {
                    return true;
                }
            }
            return false;
        }
        true
    }

    fn decode(frame: &[u8]) -> Result<Self>
    where
        Self: de::DeserializeOwned,
    {
        let mut raw = Vec::new();
        decompress(frame, &mut raw)?;
        json(&raw)
    }

    fn matches(&self, lake: &str, tree: &str, targets: &[String]) -> bool {
        self.tree == tree && self.lake == lake && self.covers(targets)
    }
}

// A slice lets serde_json scan strings in bulk. Keep that fast path but
// avoid retaining the entire expanded JSON alongside the placement table.
type Rows<'a, T> = Vec<(Recorded<'a>, Content<Box<str>, T>)>;

// A comma is only a proposed cut. Require the prefix to parse with the
// closing braces of `files` (and, on the first cut, the enclosing build).
// Replacing just the comma with `{` starts the next nonempty file map.
fn split_files(raw: &mut Vec<u8>, first: bool) -> Option<Vec<u8>> {
    let comma = raw.windows(3).rposition(|s| s == b"},\"")? + 1;
    let mut rest = raw.split_off(comma);
    rest[0] = b'{';
    raw.push(b'}');
    if first {
        raw.push(b'}');
    }
    Some(rest)
}

// Leave room for several ordinary inline files (up to TEXT_LIMIT each
// before JSON escaping). Never use the batch size as an EOF.
const RESTORE_BATCH: usize = 4 * 1024 * 1024;

// Escape-heavy traces and setup files cost more to parse than to inflate.
// Sample only the first batch. Keep borrowing paths on the calling thread
// for dense link tables and cheap, mostly unescaped strings. With fewer
// than four rows the proposed worker chunks may not even hold one row.
fn manifest_workers(raw: &[u8], files: usize) -> usize {
    const SAMPLE: usize = 256 * 1024;
    if !(4..RESTORE_BATCH / 512).contains(&files)
        || raw.iter().take(SAMPLE).filter(|&&b| b == b'\\').count() < SAMPLE / 512
    {
        return 1;
    }
    std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(3)
}

// Return the start of the following file map, empty at EOF. A failed
// split asks the caller to retry the original frame with the full parser.
fn file_batch(
    decoder: &mut impl io::Read,
    raw: &mut Vec<u8>,
    first: bool,
    size: usize,
) -> Result<Option<Vec<u8>>> {
    use io::Read;
    let mut limit = size.max(raw.len());
    // An escaped row may outgrow a worker chunk. Allow the same
    // maximum range as the serial reader before falling back.
    loop {
        let space = limit - raw.len();
        let n = decoder
            .by_ref()
            .take(space as u64)
            .read_to_end(raw)
            .operation("decode build manifest")?;
        if n < space {
            // Only the enclosing build's brace is outside the final map.
            if !first && raw.pop() != Some(b'}') {
                return Ok(None);
            }
            return Ok(Some(Vec::new()));
        }
        if let Some(rest) = split_files(raw, first) {
            return Ok(Some(rest));
        }
        if limit == RESTORE_BATCH {
            return Ok(None);
        }
        limit = RESTORE_BATCH;
    }
}

type OwnedRows<T> = Vec<(Box<str>, Content<Box<str>, T>)>;

fn parse_range<T: de::DeserializeOwned>(raw: &[u8]) -> Option<OwnedRows<T>> {
    let mut de = serde_json::Deserializer::from_slice(raw);
    let rows = read_files(&mut de).ok()?;
    de.end().ok()?;
    Some(rows)
}

// One outstanding map per reader. Reclaim the oldest buffer before
// dispatching another, so path checks and inline sharing stay in order.
fn parallel_files<T: de::DeserializeOwned + Send>(
    decoder: &mut impl io::Read,
    mut rest: Vec<u8>,
    workers: usize,
    mut last: String,
    mut add: impl FnMut(Recorded<'_>, Content<Box<str>, T>),
) -> Result<bool> {
    use std::{collections::VecDeque, sync::mpsc, thread};
    const CHUNK: usize = RESTORE_BATCH / 4;
    thread::scope(|scope| {
        let mut slots = VecDeque::new();
        for _ in 0..workers {
            let (send, jobs) = mpsc::sync_channel::<Vec<u8>>(1);
            let (done, receive) = mpsc::sync_channel(1);
            thread::Builder::new()
                .spawn_scoped(scope, move || {
                    for raw in jobs {
                        let rows = parse_range::<T>(&raw);
                        if done.send((raw, rows)).is_err() {
                            break;
                        }
                    }
                })
                .operation("start build manifest reader")?;
            slots.push_back((send, receive));
        }
        let mut pending = 0;
        let mut raw = Vec::with_capacity(CHUNK + 2);
        loop {
            if !rest.is_empty() {
                raw.clear();
                raw.append(&mut rest);
                let Some(next) = file_batch(decoder, &mut raw, false, CHUNK)? else {
                    return Ok(false);
                };
                rest = next;
                slots[pending].0.send(raw).map_err(|_| Error::Worker)?;
                pending += 1;
                if pending < workers && !rest.is_empty() {
                    raw = Vec::with_capacity(CHUNK + 2);
                    continue;
                }
            }
            let (buffer, rows) = slots[0].1.recv().map_err(|_| Error::Worker)?;
            raw = buffer;
            let Some(rows) = rows else { return Ok(false) };
            let Some((tail, _)) = rows.last() else {
                return Ok(false);
            };
            if *rows[0].0 <= *last {
                return Ok(false);
            }
            last.clear();
            last.push_str(tail);
            for (path, value) in rows {
                add(Recorded(path.into_string().into()), value);
            }
            slots.rotate_left(1);
            pending -= 1;
            if pending == 0 {
                return Ok(true);
            }
        }
    })
}

// Publication checks discard all rows. Keep those serial so worker
// allocations don't compete with the replacement encoder.
enum ReadMode {
    Coverage,
    Restore,
}

impl<F: Default> Build<F>
where
    Self: de::DeserializeOwned,
{
    fn read_frame<T: de::DeserializeOwned + Send>(
        frame: &[u8],
        mode: ReadMode,
        add: impl FnMut(&mut F, Recorded<'_>, Content<Box<str>, T>),
    ) -> Result<Self> {
        // Unusual layout, oversized entry, overlapping keys or a bad cut:
        // retry the original frame for last-key-wins and exact diagnostics.
        let decoder = zstd::Decoder::with_buffer(frame).operation("decode build manifest")?;
        match Self::batches(decoder, mode, add)? {
            Some(build) => Ok(build),
            None => Self::decode(frame),
        }
    }

    fn batches<T: de::DeserializeOwned + Send>(
        mut decoder: impl io::Read,
        mode: ReadMode,
        mut add: impl FnMut(&mut F, Recorded<'_>, Content<Box<str>, T>),
    ) -> Result<Option<Self>> {
        let mut raw = Vec::new();
        let mut result: Option<Self> = None;
        let mut last = String::new();
        loop {
            let first = result.is_none();
            let Some(rest) = file_batch(&mut decoder, &mut raw, first, RESTORE_BATCH)? else {
                break;
            };
            if first && rest.is_empty() {
                // Free the Zstandard window before allocating the file table.
                drop(decoder);
                return json(&raw).map(Some);
            }
            let (build, rows) = if let Some(build) = &mut result {
                let mut de = serde_json::Deserializer::from_slice(&raw);
                let Ok(rows) = read_files::<_, Rows<'_, T>>(&mut de) else {
                    break;
                };
                // read_entries sorts and resolves duplicates within a batch.
                // Require disjoint, increasing ranges between batches, even
                // for paths whose inline text we are about to discard.
                if de.end().is_err() || rows.first().is_none_or(|(path, _)| *path.0 <= *last) {
                    break;
                }
                (build, rows)
            } else {
                let Ok(header) = serde_json::from_slice::<Build<Rows<'_, T>>>(&raw) else {
                    break;
                };
                let build = result.insert(Build {
                    lake: header.lake,
                    tree: header.tree,
                    targets: header.targets,
                    files: F::default(),
                });
                (build, header.files)
            };
            let Some((path, _)) = rows.last() else {
                break;
            };
            last.clear();
            last.push_str(&path.0);
            let readers = if first && matches!(mode, ReadMode::Restore) {
                manifest_workers(&raw, rows.len())
            } else {
                1
            };
            for (path, value) in rows {
                add(&mut build.files, path, value);
            }
            if readers > 1 {
                drop(raw);
                let valid = parallel_files(&mut decoder, rest, readers, last, |path, value| {
                    add(&mut build.files, path, value);
                })?;
                return Ok(if valid { result } else { None });
            }
            if rest.is_empty() {
                return Ok(result);
            }
            raw.clear();
            raw.extend_from_slice(&rest);
        }
        Ok(None)
    }
}

impl Links {
    fn for_reuse(frame: &[u8]) -> Result<Self> {
        Self::read_frame::<CheckedString>(frame, ReadMode::Restore, |links, _, content| {
            if let Content::Link(name) = content {
                links.push(name);
            }
        })
    }
}

impl Placement {
    fn for_placement(frame: &[u8]) -> Result<Self> {
        let mut previous: Option<usize> = None;
        Self::read_frame(frame, ReadMode::Restore, |files, path, mut content| {
            // Only compare with the previous large file, even across batches.
            if let Content::Text(Inline::Plain(text)) = &content
                && Inline::shareable(text)
            {
                if let Some(i) = previous
                    && let Content::Text(last) = &mut files[i].1
                    && let Some(shared) = last.share(text)
                {
                    content = Content::Text(shared);
                }
                previous = Some(files.len());
            }
            files.push((path.0.into_owned().into_boxed_str(), content));
        })
    }
}

fn store_error(operation: impl Into<String>) -> impl FnOnce(covalence_kv_trait::Error) -> Error {
    move |source| Error::Store {
        operation: operation.into(),
        source,
    }
}

/// Digest Lake for the Lean version that named the pool scope.
///
/// The version identifies the Lean commit even for a toolchain still
/// arriving from the pool.
/// Include the explicit `LAKE` override and the bundled overlay.
pub(crate) fn lake_for_version(version: &str) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(version.as_bytes());
    hash.update([0]);
    if let Some(lake) = env::var_os("LAKE") {
        let path = Path::new(&lake);
        if path.is_file() {
            hash.update(digest(path)?.as_bytes());
        } else {
            hash.update(lake.as_encoded_bytes());
        }
    }
    hash.update([0]);
    let githash = version
        .split("commit ")
        .nth(1)
        .and_then(|rest| rest.get(..40))
        .filter(|githash| mapping::hex(githash, 40));
    if let Some(overlay) = githash.map(overlay::bundled).transpose()?.flatten() {
        for file in [
            Path::new("bin/lake").with_extension(env::consts::EXE_EXTENSION),
            Path::new("lib/lean/libLake_shared").with_extension(env::consts::DLL_EXTENSION),
        ] {
            let path = overlay.join(&file);
            hash.update(file.to_string_lossy().as_bytes());
            hash.update([0]);
            if path.exists() {
                hash.update(digest(&path)?.as_bytes());
            }
            hash.update([0]);
        }
    }
    Ok(data_encoding::HEXLOWER.encode(&hash.finalize()))
}

/// The Git tree of `HEAD`, when the worktree is clean; any change, untracked
/// files included, may change what Lake builds. So may an ignored Lean file,
/// such as a generated module, outside the `.lake` folders that hold the
/// dependencies and the builds.
pub(crate) fn tree(project: &Project) -> Result<Option<String>> {
    if changed(project)?.is_some() {
        return Ok(None);
    }
    let tree = project.git(&["rev-parse", "HEAD^{tree}"])?;
    if !mapping::hex(&tree, 40) {
        return Err(invalid("expected a 40-digit Git tree"));
    }
    Ok(Some(tree))
}

/// The first change that leaves the worktree unlike `HEAD`'s tree to Lake.
pub(crate) fn changed(project: &Project) -> Result<Option<String>> {
    if let Some(first) = project.git(&["status", "--porcelain"])?.lines().next() {
        return Ok(Some(first.to_owned()));
    }
    // The pathspec spares Git the build folders; Git still lists a nested
    // repository, such as a dependency's checkout, as a folder, so `.lake`
    // folders are left out here too.
    let ignored = project.git(&[
        "ls-files",
        "--others",
        "--ignored",
        "--exclude-standard",
        "--",
        "*.lean",
        ":(exclude,glob)**/.lake/**",
    ])?;
    Ok(ignored
        .lines()
        .find(|path| !path.split('/').any(|part| part == ".lake"))
        .map(str::to_owned))
}

pub(crate) fn key(project: &Project, scope: &str, lake: &str, tree: &str) -> Result<String> {
    let namespace = project.namespace();
    for name in [scope, &namespace] {
        mapping::segment_path(name)?;
    }
    if !mapping::hex(lake, 64) || !mapping::hex(tree, 40) {
        return Err(invalid(
            "a build manifest is keyed by a Lake digest and a Git tree",
        ));
    }
    // A manifest holds the whole digest, so a reader checks the rest; the
    // prefix keeps keys short.
    Ok(format!(
        "lake/{scope}/builds/{namespace}/{}/{tree}",
        &lake[..16]
    ))
}

// Read complete file ranges. Only the parser sees split_files' synthetic
// braces: hash and optionally compress each original byte exactly once.
const RECORDING_BATCH: usize = 4 * 1024 * 1024;

#[derive(Default)]
struct Batches {
    rest: Vec<u8>,
    hash: blake3::Hasher,
}

impl Batches {
    // False means the proposed cut failed. An empty remainder means EOF.
    fn read(
        &mut self,
        file: &mut fs::File,
        path: &Path,
        raw: &mut Vec<u8>,
        output: &mut impl io::Write,
    ) -> Result<bool> {
        use io::Read;
        raw.clear();
        raw.append(&mut self.rest);
        let offset = raw.len();
        let space = RECORDING_BATCH - offset;
        let n = file
            .by_ref()
            .take(space as u64)
            .read_to_end(raw)
            .operation(format!("read {}", path.display()))?;
        self.hash.update(&raw[offset..]);
        output
            .write_all(&raw[offset..])
            .operation("encode build manifest")?;
        if n < space {
            if offset == 0 || raw.pop() != Some(b'}') {
                return Ok(false);
            }
        } else if let Some(next) = split_files(raw, offset == 0) {
            self.rest = next;
        } else {
            return Ok(false);
        }
        Ok(true)
    }
}

struct CheckedRecording {
    lake: String,
    tree: String,
    targets: Vec<String>,
    count: usize,
    digest: blake3::Hash,
}

impl CheckedRecording {
    // Check disjoint path ranges in file order, with at most four batches
    // in flight. Recycle the oldest buffer before reading another range.
    fn read(file: &mut fs::File, path: &Path) -> Result<Option<Self>> {
        let mut batches = Batches::default();
        let mut raw = Vec::with_capacity(RECORDING_BATCH + 2);
        if !batches.read(file, path, &mut raw, &mut io::sink())? {
            return Ok(None);
        }
        let Ok(first) = Recording::parse(&raw) else {
            return Ok(None);
        };
        if first.after_header()?.is_none() {
            return Ok(None);
        }
        let build = first.manifest;
        let (Some(mut count), Some(mut last)) = (build.files.ordered_count, build.files.last)
        else {
            return Ok(None);
        };
        // Sparse tables of near-limit strings spend most of their time
        // scanning and copying partial rows. Keep the direct reader there.
        if count < 4 {
            return Ok(None);
        }
        let ordered = std::thread::scope(|threads| -> Result<bool> {
            let mut jobs = std::collections::VecDeque::new();
            loop {
                if !batches.read(file, path, &mut raw, &mut io::sink())? {
                    return Ok(false);
                }
                jobs.push_back(
                    std::thread::Builder::new()
                        .spawn_scoped(threads, move || (CheckedFiles::parse(&raw), raw))
                        .operation("start build recording validator")?,
                );
                let end = batches.rest.is_empty();
                if !end && jobs.len() < 4 {
                    raw = Vec::with_capacity(RECORDING_BATCH + 2);
                    continue;
                }
                loop {
                    let Some(job) = jobs.pop_front() else {
                        return Ok(true);
                    };
                    let (files, buffer) = job.join().map_err(|_| Error::Worker)?;
                    let Some(CheckedFiles {
                        ordered_count: Some(n),
                        first: Some(first),
                        last: Some(tail),
                    }) = files
                    else {
                        return Ok(false);
                    };
                    if last >= first {
                        return Ok(false);
                    }
                    last = tail;
                    count += n;
                    if !end {
                        raw = buffer;
                        break;
                    }
                }
            }
        })?;
        Ok(ordered.then(|| Self {
            lake: build.lake,
            tree: build.tree,
            targets: build.targets,
            count,
            digest: batches.hash.finalize(),
        }))
    }

    // Equal digests through decoder EOF prove the same validated bytes,
    // even when the publisher used another compression level or framing.
    fn covered(&self, frame: &[u8]) -> Result<bool> {
        let mut hash = blake3::Hasher::new();
        decompress(frame, &mut hash)?;
        if hash.finalize() == self.digest {
            return Ok(true);
        }
        let published = Build::<CheckedFiles>::read_frame::<CheckedString>(
            frame,
            ReadMode::Coverage,
            |_, _, _| {},
        )?;
        Ok(published.covers(&self.targets))
    }

    fn publish(&self, mut file: fs::File, path: &Path, kv: &dyn Kv, key: &str) -> Result<usize> {
        use io::Seek;
        if let Some(frame) = published(kv, key)?
            && self.covered(&frame)?
        {
            return Ok(self.count);
        }
        // A save atomically replaces the path. Reuse the open descriptor on
        // a miss and reject even an in-place edit before sending the frame.
        file.rewind()
            .operation(format!("rewind {}", path.display()))?;
        const ENCODE: &str = "encode build manifest";
        let mut encoder = zstd::Encoder::new(Vec::new(), 9).operation(ENCODE)?;
        let mut batches = Batches::default();
        // Only a miss needs to check the writer's canonical JSON spelling.
        let compact = std::thread::scope(|threads| -> Result<bool> {
            let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(0);
            let check =
                threads.spawn(move || rx.into_iter().all(|bytes| Recording::compact_files(&bytes)));
            loop {
                let mut raw = Vec::with_capacity(RECORDING_BATCH + 2);
                if !batches.read(&mut file, path, &mut raw, &mut encoder)? {
                    return Err(invalid("build recording changed during publication"));
                }
                // The checker exits early on a noncanonical spelling.
                let _ = tx.send(raw);
                if batches.rest.is_empty() {
                    break;
                }
            }
            drop(tx);
            check.join().map_err(|_| Error::Worker)
        })?;
        if batches.hash.finalize() != self.digest {
            return Err(invalid("build recording changed during publication"));
        }
        let frame = encoder.finish().operation(ENCODE)?;
        if compact {
            publish_frame(kv, key, frame)?;
        } else {
            let mut raw = Vec::new();
            decompress(&frame, &mut raw)?;
            RecordedFiles::build(&raw)?.put(kv, key)?;
        }
        Ok(self.count)
    }
}

impl CheckedFiles {
    fn parse(raw: &[u8]) -> Option<Self> {
        let mut de = serde_json::Deserializer::from_slice(raw);
        let files = read_files(&mut de).ok()?;
        de.end().ok()?;
        Some(files)
    }
}

/// Publish the recorded build of this clean tree and report its file count.
pub(crate) fn publish(project: &Project, kv: &dyn Kv, scope: &str) -> Result<Option<usize>> {
    let path = project.build_manifest();
    let mut file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(Error::Io {
                operation: format!("read {}", path.display()),
                source,
            });
        }
    };
    use io::Read;
    let size = file
        .metadata()
        .ok()
        .filter(|m| m.is_file())
        .map_or(0, |m| m.len());
    // Keep small recordings on the direct path: their raw bytes cost
    // less than the scanner, Zstandard windows and concurrent buffers.
    let mut raw = Vec::new();
    let read_all = |file: &mut fs::File, raw: &mut Vec<u8>| -> Result<()> {
        raw.reserve_exact(size as usize);
        file.read_to_end(raw)
            .operation(format!("read {}", path.display()))?;
        Ok(())
    };
    let tree_id = if size >= 40 * 1024 * 1024 {
        // Overlap Git with validation, but report local errors first. Do
        // not probe the store until the whole recording has been checked.
        let (checked, tree_id) = std::thread::scope(|scope| -> Result<_> {
            let git = scope.spawn(|| tree(project));
            let checked = CheckedRecording::read(&mut file, &path)?;
            if checked.is_none() {
                // Failed cut, sparse table or unordered paths: preserve
                // last-key-wins and diagnostics with the original reader.
                use io::Seek;
                file.rewind()
                    .operation(format!("rewind {}", path.display()))?;
                read_all(&mut file, &mut raw)?;
            }
            Ok((checked, git.join().unwrap_or(Err(Error::Worker))))
        })?;
        if let Some(build) = checked {
            if tree_id?.as_ref() != Some(&build.tree) {
                return Ok(None);
            }
            let key = key(project, scope, &build.lake, &build.tree)?;
            return build.publish(file, &path, kv, &key).map(Some);
        }
        Some(tree_id)
    } else {
        read_all(&mut file, &mut raw)?;
        None
    };
    let recording = Recording::parse(&raw)?;
    let manifest = &recording.manifest;
    if tree_id.unwrap_or_else(|| tree(project))?.as_ref() != Some(&manifest.tree) {
        return Ok(None);
    }
    let key = key(project, scope, &manifest.lake, &manifest.tree)?;
    recording.publish(kv, &key).map(Some)
}

/// The published manifest of this clean tree's build with the same Lake
/// and Lean `version`, if it checked every one of `targets`.
pub(crate) fn find(
    project: &Project,
    kv: &dyn Kv,
    scope: &str,
    version: &str,
    targets: &[String],
) -> Result<Option<Restore>> {
    // Hash the Lake binaries while Git checks the worktree. Always join
    // and report digest errors first, even for a dirty tree.
    let (lake, tree) = std::thread::scope(|threads| {
        let lake = threads.spawn(|| lake_for_version(version));
        let tree = tree(project);
        (lake.join().unwrap_or(Err(Error::Worker)), tree)
    });
    let lake = lake?;
    let Some(tree) = tree? else {
        return Ok(None);
    };
    let Some(frame) = published(kv, &key(project, scope, &lake, &tree)?)? else {
        return Ok(None);
    };
    Restore::prepare(project, frame, &lake, &tree, targets)
}

fn occupied(project: &Project) -> bool {
    fs::read_dir(project.root.join(".lake/build")).is_ok_and(|mut entries| entries.next().is_some())
}

/// A checked build, ready to place or expecting to reuse the existing folders.
pub(crate) enum Restore {
    /// The folders looked empty. Keep every file for placement.
    Ready(Placement),
    /// Keep only links and the original compressed manifest until placement.
    Occupied { build: Links, frame: Bytes },
}

impl Restore {
    fn prepare(
        project: &Project,
        frame: Bytes,
        lake: &str,
        tree: &str,
        targets: &[String],
    ) -> Result<Option<Self>> {
        if occupied(project) {
            let build = Links::for_reuse(&frame)?;
            Ok(build
                .matches(lake, tree, targets)
                .then_some(Self::Occupied { build, frame }))
        } else {
            let build = Placement::for_placement(&frame)?;
            Ok(build
                .matches(lake, tree, targets)
                .then_some(Self::Ready(build)))
        }
    }

    /// Whether the cache holds every linked artifact, even for an existing build.
    pub fn present(&self, artifacts: &Path) -> Result<bool> {
        match self {
            Self::Ready(build) => build.present(artifacts),
            Self::Occupied { build, .. } => {
                Placement::links_present(artifacts, build.files.iter().map(AsRef::as_ref))
            }
        }
    }

    /// Reuse or place the build after checking that its artifacts are present.
    pub fn place(&self, project: &Project, packages: &[Package], artifacts: &Path) -> Result<bool> {
        match self {
            Self::Ready(build) => build.place(project, packages, artifacts),
            Self::Occupied { build, frame } => {
                if let Some(result) = build.existing(project) {
                    return Ok(result);
                }
                // The folder check was only a hint. If the build disappeared,
                // recover the files from the same bytes, not a new store read.
                Placement::for_placement(frame)?.place(project, packages, artifacts)
            }
        }
    }
}

/// A package's build folder from the workspace root, its `..` resolved
/// (path dependencies may name each other through their parents); `None`
/// when it lies outside the workspace.
fn folder(package: &Package) -> Option<PathBuf> {
    let mut folder = PathBuf::new();
    for part in package.dir.join(".lake/build").components() {
        match part {
            Component::Normal(name) => folder.push(name),
            Component::CurDir => {}
            Component::ParentDir => {
                if !folder.pop() {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(folder)
}

/// Only the metadata needed after the directory walk.
#[cfg(unix)]
struct BuildFile {
    path: PathBuf,
    id: (u64, u64),
    len: u64,
    executable: bool,
}

/// Every file under `directory`; `None` if it holds anything else, such as a
/// symbolic link, which a manifest does not describe.
#[cfg(unix)]
fn walk(directory: &Path) -> Result<Option<Vec<BuildFile>>> {
    use std::os::unix::fs::MetadataExt;
    let mut found = Vec::new();
    let mut pending = vec![directory.to_owned()];
    while let Some(directory) = pending.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(source) => {
                return Err(Error::Io {
                    operation: format!("read {}", directory.display()),
                    source,
                });
            }
        };
        for entry in entries {
            let entry = entry.operation("read build folder")?;
            let metadata = entry.metadata().operation("read build entry metadata")?;
            if metadata.is_dir() {
                pending.push(entry.path());
            } else if metadata.is_file() {
                found.push(BuildFile {
                    path: entry.path(),
                    id: (metadata.dev(), metadata.ino()),
                    len: metadata.len(),
                    executable: metadata.mode() & 0o111 != 0,
                });
            } else {
                return Ok(None);
            }
        }
    }
    // Each file.hash comes before file. Reuse its recorded text as
    // the lookup hint instead of opening a possible sidecar for every
    // unlinked file (including traces and the .hash files themselves).
    found.sort_unstable_by(|a, b| b.path.as_os_str().cmp(a.path.as_os_str()));
    Ok(Some(found))
}

/// Compare copies in bounded space, checking both streams through EOF.
#[cfg(unix)]
fn same_bytes(path: &Path, candidate: &Path) -> io::Result<bool> {
    use io::{BufRead, BufReader};
    const BUFFER: usize = 64 * 1024;
    let mut a = BufReader::with_capacity(BUFFER, fs::File::open(path)?);
    let mut b = BufReader::with_capacity(BUFFER, fs::File::open(candidate)?);
    loop {
        let left = a.fill_buf()?;
        let right = b.fill_buf()?;
        let n = left.len().min(right.len());
        if n == 0 {
            return Ok(left.is_empty() && right.is_empty());
        }
        if left[..n] != right[..n] {
            return Ok(false);
        }
        a.consume(n);
        b.consume(n);
    }
}

#[cfg(unix)]
fn open_directory(path: &Path) -> io::Result<fs::File> {
    use rustix::fs::{Mode, OFlags, open};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    Ok(open(path, flags, Mode::empty())?.into())
}

/// The walk sorts siblings together. Keep only the last directory open,
/// never file contents or a handle across recordings.
#[cfg(unix)]
#[derive(Default)]
struct InlineReader(Option<(PathBuf, fs::File)>);

#[cfg(unix)]
impl InlineReader {
    fn read(&mut self, path: &Path, len: u64) -> io::Result<Vec<u8>> {
        use io::Read;
        use rustix::fs::{Mode, OFlags, openat};

        let parent = path.parent().expect("walked file has a parent");
        let name = path.file_name().expect("walked file has a name");
        let (_, dir) = match &self.0 {
            Some(pair) if pair.0 == parent => pair,
            _ => self.0.insert((parent.to_owned(), open_directory(parent)?)),
        };
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
        let file = fs::File::from(openat(dir, name, flags, Mode::empty())?);
        // The walk already measured the file. Use that as a capacity hint,
        // not an EOF check; detect growth past the limit without a second stat.
        let mut bytes = Vec::with_capacity(len as usize + 1);
        file.take(TEXT_LIMIT + 1).read_to_end(&mut bytes)?;
        Ok(bytes)
    }
}

/// Keep the directory order independently of the inode index. Unix names
/// cannot contain NUL, so a single offset identifies a whole name.
#[cfg(unix)]
struct ArtifactNames {
    names: String,
    inodes: Vec<((u64, u64), usize)>,
}

#[cfg(unix)]
impl ArtifactNames {
    fn read(entries: fs::ReadDir, sizes: Option<HashSet<u64>>) -> Result<Self> {
        use std::os::unix::fs::MetadataExt;

        let mut names = String::new();
        let mut inodes = Vec::new();
        for entry in entries {
            let entry = entry.operation("read Lake artifact cache")?;
            let metadata = entry.metadata().operation("read Lake artifact metadata")?;
            // A hard link has the same length as its build file and a
            // copy must pass the length check below. Keep symlinks: the
            // copy check follows them, but DirEntry::metadata does not.
            if metadata.is_file()
                && sizes
                    .as_ref()
                    .is_some_and(|sizes| !sizes.contains(&metadata.len()))
            {
                continue;
            }
            if let Ok(name) = entry.file_name().into_string() {
                inodes.push(((metadata.dev(), metadata.ino()), names.len()));
                names.push_str(&name);
                names.push('\0');
            }
        }
        inodes.sort_unstable();
        Ok(Self { names, inodes })
    }

    fn name(&self, offset: usize) -> &str {
        self.names[offset..]
            .split_once('\0')
            .expect("terminated name")
            .0
    }

    fn linked(&self, id: (u64, u64)) -> Option<&str> {
        // The last alias in directory order wins, as with repeated inserts.
        let end = self.inodes.partition_point(|&(key, _)| key <= id);
        let &(key, offset) = self.inodes[..end].last()?;
        (key == id).then(|| self.name(offset))
    }

    // Sort fixed-size keys instead of comparing strings across the whole
    // cache. The offset breaks ties in directory order, including aliases.
    fn copies(&self, key: impl Fn(&str) -> u64) -> Vec<(u64, usize)> {
        let mut index = Vec::with_capacity(self.inodes.len());
        let mut offset = 0;
        for name in self.names.split_terminator('\0') {
            if let Some((hash, _)) = name.split_once('.') {
                index.push((key(hash), offset));
            }
            offset += name.len() + 1;
        }
        index.sort_unstable();
        index
    }

    fn candidates<'a>(
        &'a self,
        index: &'a [(u64, usize)],
        key: u64,
        hash: &'a str,
    ) -> impl Iterator<Item = &'a str> {
        let start = index.partition_point(|&(k, _)| k < key);
        index[start..]
            .iter()
            .take_while(move |&&(k, _)| k == key)
            .map(|&(_, offset)| self.name(offset))
            // A table key is only a hint. Compare the exact Lake hash too.
            .filter(move |name| name.split_once('.').is_some_and(|(h, _)| h == hash))
    }
}

impl Manifest {
    /// The build folders of `packages` under the project root, each output a
    /// hard link into `artifacts`, Lake's artifact cache, and every other file
    /// small text. `None`, with the reason printed, for anything else.
    #[cfg(unix)]
    pub fn record(
        project: &Project,
        packages: &[Package],
        artifacts: &Path,
        lake: String,
        tree: String,
        targets: &[String],
    ) -> Result<Option<Capture>> {
        use std::{
            cell::OnceCell,
            hash::{BuildHasher, RandomState},
        };
        if let Some(package) = packages.iter().find(|package| folder(package).is_none()) {
            println!(
                "Lake cache: no build manifest: {} lies outside the workspace",
                package.name
            );
            return Ok(None);
        }
        let entries = fs::read_dir(artifacts).operation("read Lake artifact cache")?;
        // A shared host cache can dwarf the build. Use the existing walk
        // to rule out impossible lengths before indexing artifact names.
        // Limit lookahead to one walk plus a bounded prefix; for larger
        // workspaces keep indexing the full cache and walk the rest lazily.
        const LOOKAHEAD: usize = 32 * 1024;
        let mut walks = packages.iter().filter_map(folder).map(|folder| {
            let files = walk(&project.root.join(&folder));
            (folder, files)
        });
        let mut pending = Vec::new();
        let mut count = 0;
        let mut sizes = HashSet::new();
        for batch in walks.by_ref() {
            pending.push(batch);
            let Some((_, Ok(Some(files)))) = pending.last() else {
                // Report the error or unsupported folder in package order.
                break;
            };
            count += files.len().max(1);
            if count > LOOKAHEAD {
                break;
            }
            sizes.extend(files.iter().map(|file| file.len));
        }
        let cached = ArtifactNames::read(entries, (count <= LOOKAHEAD).then_some(sizes))?;
        // Lake can leave a copy when an artifact already existed. Only
        // index names by hash if a copy needs looking up.
        let by_hash = OnceCell::new();
        let state = RandomState::new();
        let key = |hash: &str| state.hash_one(hash);
        let same_artifact = |path: &Path, len: u64, hash: &str| -> Result<Option<String>> {
            let hash = hash.trim();
            let index = by_hash.get_or_init(|| cached.copies(key));
            for name in cached.candidates(index, key(hash), hash) {
                let candidate = artifacts.join(name);
                if fs::metadata(&candidate).is_ok_and(|metadata| metadata.len() == len)
                    && same_bytes(path, &candidate).operation(format!(
                        "compare {} with {}",
                        path.display(),
                        candidate.display()
                    ))?
                {
                    return Ok(Some(name.to_owned()));
                }
            }
            Ok(None)
        };
        let mut files = BTreeMap::<String, Content<String, Inline>>::new();
        let mut previous = None;
        let mut executables = 0;
        let mut reader = InlineReader::default();
        for (folder, found) in pending.into_iter().chain(walks) {
            let Some(found) = found? else {
                println!(
                    "Lake cache: no build manifest: {} holds more than files",
                    folder.display()
                );
                return Ok(None);
            };
            let bin = project.root.join(&folder).join("bin");
            for BuildFile {
                path,
                id,
                len,
                executable,
            } in found
            {
                let relative = path
                    .strip_prefix(&project.root)
                    .ok()
                    .and_then(Path::to_str)
                    .map(|path| path.replace(std::path::MAIN_SEPARATOR, "/"));
                let Some(relative) = relative else {
                    println!(
                        "Lake cache: no build manifest: {} is not UTF-8",
                        path.display()
                    );
                    return Ok(None);
                };
                // A restore needs no packed archive; seeds hold unpacked files.
                if relative == PLACED
                    || relative.ends_with(".ltar")
                    || relative.ends_with(".ltar.hash")
                {
                    continue;
                }
                // Executables stay out, as seeds leave them to the pool:
                // Lake links one when a target needs it.
                if executable && path.starts_with(&bin) {
                    executables += 1;
                    continue;
                }
                let linked = if let Some(name) = cached.linked(id) {
                    Some(name.to_owned())
                } else {
                    match files.get(&format!("{relative}.hash")) {
                        Some(Content::Text(hash)) => same_artifact(&path, len, &hash.text())?,
                        // Linked sidecars have no inline bytes. In bin a
                        // sidecar can itself be an omitted executable.
                        None if !path.starts_with(&bin) => None,
                        _ => match fs::read_to_string(format!("{}.hash", path.display())) {
                            Ok(hash) => same_artifact(&path, len, &hash)?,
                            Err(_) => None,
                        },
                    }
                };
                let content = match linked {
                    Some(name) => Content::Link(name),
                    None if len <= TEXT_LIMIT => {
                        let bytes = reader
                            .read(&path, len)
                            .operation(format!("read {relative}"))?;
                        if bytes.len() as u64 > TEXT_LIMIT {
                            println!(
                                "Lake cache: no build manifest: {relative} grew beyond the text limit"
                            );
                            return Ok(None);
                        }
                        let Ok(text) = String::from_utf8(bytes) else {
                            println!(
                                "Lake cache: no build manifest: {relative} is neither a cached artifact nor text"
                            );
                            return Ok(None);
                        };
                        // Remember only the last large file, skipping small
                        // sidecars just as the placement reader does.
                        let mut shared = None;
                        if Inline::shareable(&text)
                            && let Some(path) = previous.replace(relative.clone())
                            && let Some(Content::Text(last)) = files.get_mut(&path)
                        {
                            shared = last.share(&text);
                        }
                        Content::Text(shared.unwrap_or_else(|| Inline::Plain(text.into())))
                    }
                    None => {
                        println!(
                            "Lake cache: no build manifest: {relative} is neither a cached artifact nor small"
                        );
                        return Ok(None);
                    }
                };
                files.insert(relative, content);
            }
        }
        if executables > 0 {
            println!(
                "Lake cache: the build manifest leaves out {executables} executables, which Lake links when a target needs them"
            );
        }
        Ok(Some(Capture {
            lake,
            tree,
            targets: targets.to_vec(),
            files,
        }))
    }

    #[cfg(not(unix))]
    pub fn record(
        _: &Project,
        _: &[Package],
        _: &Path,
        _: String,
        _: String,
        _: &[String],
    ) -> Result<Option<Self>> {
        Ok(None)
    }
}

impl<F: Serialize> Build<F> {
    // Buffer the serializer's small writes, not a second copy of every trace.
    // Drain the buffer explicitly so a final write error cannot be lost on
    // drop. Don't flush the underlying compressor before finishing its frame.
    fn write_json(&self, destination: impl io::Write, capacity: usize) -> io::Result<()> {
        let mut writer = io::BufWriter::with_capacity(capacity, destination);
        serde_json::to_writer(&mut writer, self)?;
        writer
            .into_inner()
            .map_err(io::IntoInnerError::into_error)?;
        Ok(())
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        // Batch filesystem writes more coarsely than in-memory compression.
        crate::atomic::write_with(path, "save build manifest", |file| {
            self.write_json(file, 8 * 1024 * 1024)
        })
    }

    fn put(&self, kv: &dyn Kv, key: &str) -> Result<()> {
        const ENCODE: &str = "encode build manifest";
        let mut encoder = zstd::Encoder::new(Vec::new(), 9).operation(ENCODE)?;
        self.write_json(&mut encoder, 128 * 1024)
            .operation(ENCODE)?;
        let bytes = encoder.finish().operation(ENCODE)?;
        publish_frame(kv, key, bytes)
    }
}

fn publish_frame(kv: &dyn Kv, key: &str, bytes: Vec<u8>) -> Result<()> {
    kv.put(key.as_bytes(), Bytes::from(bytes))
        .map_err(store_error("publish build manifest"))
}

impl Placement {
    /// Whether `artifacts` holds every artifact this manifest links.
    pub fn present(&self, artifacts: &Path) -> Result<bool> {
        let links = self.files.iter().filter_map(|(_, content)| match content {
            Content::Link(name) => Some(name.as_ref()),
            Content::Text(_) => None,
        });
        Self::links_present(artifacts, links)
    }

    fn links_present<'a>(
        artifacts: &Path,
        mut links: impl Iterator<Item = &'a str>,
    ) -> Result<bool> {
        // A cold cache can rule out placement before we index the whole build.
        let Some(first) = links.next() else {
            return Ok(true);
        };
        if !artifacts.join(first).is_file() {
            return Ok(false);
        }

        // Probe each distinct name once. Each batch stops on its first miss
        // and returns just one result instead of one per file.
        let mut names = links.filter(|name| *name != first).collect::<Vec<_>>();
        names.sort_unstable();
        names.dedup();
        let size = names.len().div_ceil(PRESENCE_WORKERS).max(1);
        let batches = names.chunks(size).collect::<Vec<_>>();
        // Share one directory lookup, not its contents. Like is_file, statat
        // follows symlinks. A searchable directory need not be readable.
        #[cfg(unix)]
        let dir = open_directory(artifacts).ok();
        let present = parallel_with(PRESENCE_WORKERS, &batches, |_, batch| {
            Ok(batch.iter().all(|name| {
                #[cfg(unix)]
                if let Some(dir) = &dir {
                    use rustix::fs::{AtFlags, FileType, statat};
                    return statat(dir, *name, AtFlags::empty())
                        .is_ok_and(|stat| FileType::from_raw_mode(stat.st_mode).is_file());
                }
                artifacts.join(name).is_file()
            }))
        })?;
        Ok(present.into_iter().all(|present| present))
    }

    /// Place this manifest's files into the build folders of `packages`,
    /// when they are empty or hold this build already; `false` leaves a
    /// build of another tree to Lake, which updates only what changed. Only
    /// call it when [`Self::present`] holds.
    pub fn place(&self, project: &Project, packages: &[Package], artifacts: &Path) -> Result<bool> {
        let started = Instant::now();
        if let Some(result) = self.existing(project) {
            return Ok(result);
        }
        let marker = project.root.join(PLACED);
        let folders = packages.iter().filter_map(folder).collect::<Vec<_>>();
        // Paths are sorted, so most consecutive files belong to the same
        // package. Check that folder first, still validating every path.
        let mut current = None;
        for (path, _) in &self.files {
            let inside = |folder: &&PathBuf| Path::new(path.as_ref()).starts_with(folder);
            current = current
                .filter(inside)
                .or_else(|| folders.iter().find(inside));
            if current.is_none() || path.split('/').any(|part| matches!(part, "" | "." | "..")) {
                return Err(invalid(format!(
                    "build manifest names {path}, outside the build folders"
                )));
            }
        }
        for folder in &folders {
            match fs::remove_dir_all(project.root.join(folder)) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(source) => {
                    return Err(Error::Io {
                        operation: format!("remove {}", folder.display()),
                        source,
                    });
                }
            }
        }
        let directories = self
            .files
            .iter()
            .filter_map(|(path, _)| Path::new(path.as_ref()).parent())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        parallel_with(DIRECTORY_WORKERS, &directories, |_, directory| {
            fs::create_dir_all(project.root.join(directory)).operation("create build folder")
        })?;
        parallel_with(PLACEMENT_WORKERS, &self.files, |_, (path, content)| {
            let target = project.root.join(path.as_ref());
            match content {
                // Lake copies when it cannot link, as across file systems.
                Content::Link(name) => fs::hard_link(artifacts.join(name.as_ref()), &target)
                    .or_else(|_| fs::copy(artifacts.join(name.as_ref()), &target).map(|_| ()))
                    .operation(format!("place {path}")),
                Content::Text(text) => {
                    crate::atomic::write(&target, text.bytes(), &format!("write {path}"))
                }
            }
        })?;
        if let Some(parent) = marker.parent() {
            fs::create_dir_all(parent).operation("create build folder")?;
        }
        crate::atomic::write(&marker, self.mark(), "mark the placed build")?;
        println!(
            "Lake cache: placed the build of tree {} ({} files) in {:.1} s; Lake has nothing to rebuild",
            self.tree,
            self.files.len(),
            started.elapsed().as_secs_f64()
        );
        Ok(true)
    }
}

impl<F> Build<F> {
    fn existing(&self, project: &Project) -> Option<bool> {
        if fs::read_to_string(project.root.join(PLACED)).is_ok_and(|placed| placed == self.mark()) {
            println!(
                "Lake cache: the build folders hold the build of tree {} already",
                self.tree
            );
            return Some(true);
        }
        occupied(project).then_some(false)
    }

    fn mark(&self) -> String {
        format!("{} {}", self.lake, self.tree)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    use super::*;
    use crate::project::Source;

    fn project(root: &Path) -> Project {
        Project {
            root: root.to_owned(),
            workspace: String::new(),
            repository: "o/r".into(),
            record: root.join("record"),
            lean: crate::toolchain::Lean::default(),
        }
    }

    #[test]
    fn manifest_writers_preserve_json_and_the_published_frame() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manifest");
        let kv = covalence_kv_memory::MemoryKv::default();
        let mut manifest = Manifest {
            lake: "l".into(),
            tree: "t".into(),
            targets: vec!["A".into()],
            files: BTreeMap::from([("A.olean".into(), Content::Link("a.olean".into()))]),
        };
        for copies in [1, 32_768] {
            manifest
                .files
                .insert("A.trace".into(), Content::Text("λ\"\n".repeat(copies)));
            let json = crate::error::encode(&manifest).unwrap();
            manifest.save(&path).unwrap();
            assert_eq!(fs::read(&path).unwrap(), json);
            manifest.put(&kv, "build").unwrap();
            let frame = kv.get(b"build").unwrap().unwrap();
            assert_eq!(&frame[..], zstd::encode_all(&json[..], 9).unwrap());
            assert_eq!(Manifest::decode(&frame).unwrap(), manifest);
        }
    }

    #[test]
    fn covered_recordings_skip_encoding_and_misses_require_the_validated_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("build.json");
        let mut manifest = Manifest {
            lake: "l".into(),
            tree: "t".into(),
            targets: vec!["A".into()],
            files: BTreeMap::new(),
        };
        for i in 0..12 {
            manifest.files.insert(
                format!("file{i:02}"),
                Content::Text("λ\n\"".repeat(128 * 1024)),
            );
        }
        let mut raw = crate::error::encode(&manifest).unwrap();
        let check = |bytes: &[u8]| {
            fs::write(&path, bytes).unwrap();
            let mut file = fs::File::open(&path).unwrap();
            let checked = CheckedRecording::read(&mut file, &path).unwrap();
            (file, checked)
        };
        let kv = covalence_kv_memory::MemoryKv::default();
        let (file, checked) = check(&raw);
        let build = checked.unwrap();
        assert_eq!(build.targets, manifest.targets);
        assert_eq!(build.count, manifest.files.len());
        assert_eq!(
            build.publish(file, &path, &kv, "build").unwrap(),
            build.count
        );
        let frame = kv.get(b"build").unwrap().unwrap();
        assert_eq!(&frame[..], zstd::encode_all(&raw[..], 9).unwrap());

        // A hit must not even rewind the input. A miss cannot send bytes
        // that changed in place between validation and compression.
        use io::Seek;
        let mut file = fs::File::open(&path).unwrap();
        file.seek(io::SeekFrom::Start(17)).unwrap();
        let mut changed = raw.clone();
        let i = changed.iter().position(|b| *b == b'A').unwrap();
        changed[i] = b'B';
        fs::write(&path, changed).unwrap();
        assert_eq!(
            build
                .publish(file.try_clone().unwrap(), &path, &kv, "build")
                .unwrap(),
            build.count
        );
        assert_eq!(file.stream_position().unwrap(), 17);
        assert!(build.publish(file, &path, &kv, "missing").is_err());
        assert!(kv.get(b"missing").unwrap().is_none());

        // The complete remote frame must be valid even on an exact prefix.
        let mut broken = frame.to_vec();
        broken.extend_from_slice(&frame[..4]);
        assert!(build.covered(&broken).is_err());

        raw.truncate(raw.len() - 2);
        let prefix = raw.len();
        for tail in [
            r#","file00":{"link":"z"}}}"#,
            r#","z":{"text":false}}}"#,
            "}}null",
        ] {
            raw.truncate(prefix);
            raw.extend_from_slice(tail.as_bytes());
            assert!(check(&raw).1.is_none());
        }
        // A valid noncanonical tail must be normalized on a miss.
        raw.truncate(prefix);
        raw.extend_from_slice(br#","z":{"text":"\u03bb"}}}"#);
        let (file, checked) = check(&raw);
        checked
            .unwrap()
            .publish(file, &path, &kv, "alternate")
            .unwrap();
        manifest.files.insert("z".into(), Content::Text("λ".into()));
        manifest.put(&kv, "canonical").unwrap();
        assert_eq!(kv.get(b"alternate").unwrap(), kv.get(b"canonical").unwrap());
    }

    #[test]
    fn direct_publication_matches_the_normalizing_writer() {
        let compare = |raw: &[u8], compact: bool| {
            let kv = covalence_kv_memory::MemoryKv::default();
            let expected: Manifest = json(raw).unwrap();
            expected.put(&kv, "expected").unwrap();
            assert_eq!(Recording::parse(raw).unwrap().compact().unwrap(), compact);
            let publish = || {
                Recording::parse(raw)
                    .unwrap()
                    .publish(&kv, "actual")
                    .unwrap()
            };
            assert_eq!(publish(), expected.files.len());
            assert_eq!(kv.get(b"actual").unwrap(), kv.get(b"expected").unwrap());
            // A matching retry must keep the same distinct path count too.
            assert_eq!(publish(), expected.files.len());
        };
        let mut manifest = Manifest {
            lake: "l".into(),
            tree: "t".into(),
            targets: vec!["quote\" λ".into()],
            files: BTreeMap::new(),
        };
        compare(&crate::error::encode(&manifest).unwrap(), true);
        manifest.files.insert(
            "a \"quoted\" path".into(),
            Content::Text("a b\n\t\r\u{8}\u{c}\\u1234\\/\" λ".repeat(16_384)),
        );
        manifest
            .files
            .insert("b".into(), Content::Link("a/b".into()));
        compare(&crate::error::encode(&manifest).unwrap(), true);

        for raw in [
            r#"{"tree":"t","lake":"l","targets":[],"files":{}}"#,
            r#"{"lake":"l","tree":"t","targets":[],"files":{"x":{"text":"a\/b"}}}"#,
            r#"{"lake":"l","tree":"t","targets":[],"files":{"x":{"text":"\u001F"}}}"#,
            r#"{"lake":"l","tree":"t","targets":[],"files":{"x":{"te\u0078t":"a"}}}"#,
            r#"{"lake":"l","tree":"t","targets":[],"files":{"x":{"text":"a\" "} }}"#,
            r#"{"lake":"l","tree":"t","targets":[],"files":{"x":{"link":"\\"}}} "#,
        ] {
            compare(raw.as_bytes(), false);
        }
    }

    #[test]
    fn publication_counts_decoded_paths_and_writes_the_same_frame() {
        let kv = covalence_kv_memory::MemoryKv::default();
        for (files, count) in [
            (r#"{}"#, Some(0)),
            (
                r#"{"A":{"link":"a"},"\u0042":{"text":"\u03bb\n"}}"#,
                Some(2),
            ),
            (r#"{"A":{"text":"first"},"\u0041":{"link":"a"}}"#, None),
            (
                r#"{"Z":{"link":"z"},"A":{"text":"a"},"Z":{"text":"last"}}"#,
                None,
            ),
        ] {
            let raw = format!(r#"{{"lake":"l","tree":"t","targets":["A"],"files":{files}}}"#);
            let checked: Build<CheckedFiles> = json(raw.as_bytes()).unwrap();
            assert_eq!(checked.files.ordered_count, count);
            let recorded: Build<RecordedFiles<'_>> = serde_json::from_str(&raw).unwrap();
            let expected: Manifest = json(raw.as_bytes()).unwrap();
            assert_eq!(recorded.files.0.len(), expected.files.len());
            recorded.put(&kv, "recorded").unwrap();
            expected.put(&kv, "expected").unwrap();
            assert_eq!(kv.get(b"recorded").unwrap(), kv.get(b"expected").unwrap());
            let store = covalence_kv_memory::MemoryKv::default();
            let published = Recording::parse(raw.as_bytes())
                .unwrap()
                .publish(&store, "build")
                .unwrap();
            assert_eq!(published, expected.files.len());
            assert_eq!(store.get(b"build").unwrap(), kv.get(b"expected").unwrap());
        }
    }

    #[test]
    fn coverage_checks_exact_names_in_any_order_without_consuming_matches() {
        let manifest = Manifest {
            lake: "l".into(),
            tree: "t".into(),
            targets: vec!["+A".into(), "B".into(), "B".into(), "C".into()],
            files: BTreeMap::new(),
        };
        for (requested, covered) in [
            (vec![], true),
            (vec!["+A", "C"], true),
            (vec!["C", "+A", "C", "B", "C"], true),
            (vec!["A", "B"], false),
            (vec!["B", "C", "A"], false),
            (vec!["C", "+A", "B", "C:olean"], false),
        ] {
            let targets = requested.into_iter().map(String::from).collect::<Vec<_>>();
            assert_eq!(manifest.covers(&targets), covered, "{targets:?}");
        }
    }

    #[test]
    fn publication_checks_the_whole_manifest_even_when_the_targets_match() {
        let kv = covalence_kv_memory::MemoryKv::default();
        let covers = |targets: &[String]| {
            let raw = crate::error::encode(&serde_json::json!({
                "lake": "l", "tree": "t", "targets": targets, "files": {}
            }))
            .unwrap();
            Recording::parse(&raw)?.covered(&kv, "build")
        };
        let write = |raw: &[u8]| {
            let frame = zstd::encode_all(raw, 1).unwrap();
            kv.put(b"build", Bytes::from(frame.clone())).unwrap();
            frame
        };
        assert!(!covers(&[]).unwrap());
        let valid = br#"{"lake":"l","tree":"t","targets":["A","B"],"files":{"Z":{"link":"z"},"A":{"text":"\u03bb\n"},"\u0041":{"link":"a"}}}"#;
        let mut frame = write(valid);
        let full = Manifest::decode(&frame).unwrap();
        // Check both an exact retry and a larger published file.
        assert!(
            Recording::parse(valid)
                .unwrap()
                .covered(&kv, "build")
                .unwrap()
        );
        assert!(covers(&["A".into()]).unwrap());
        for targets in [
            vec![],
            vec!["B".into(), "A".into()],
            vec!["A".into(), "C".into()],
        ] {
            assert_eq!(covers(&targets).unwrap(), full.covers(&targets));
        }
        // A matching first frame cannot hide a malformed suffix.
        let extra = zstd::encode_all(&b"null"[..], 1).unwrap();
        kv.put(b"build", Bytes::from([&frame[..], &extra].concat()))
            .unwrap();
        assert!(covers(&[]).is_err());
        frame.pop();
        kv.put(b"build", Bytes::from(frame)).unwrap();
        assert!(covers(&[]).is_err());

        for files in [
            r#"[]"#,
            r#"{"A":{"link":null},"A":{"link":"ok"}}"#,
            r#"{"A":{"link":"a"},"Z":{"unknown":"z"}}"#,
            r#"{"A":{"text":42}}"#,
            r#"{"A":{"text":"\ud800"}}"#,
            r#"{"\udcff":{"text":"x"}}"#,
            r#"{"A":{"text":"x"}} ,"files":{}"#,
            r#"{} ,"unexpected":0"#,
        ] {
            let raw = format!(r#"{{"lake":"l","tree":"t","targets":["A"],"files":{files}}}"#);
            let frame = write(raw.as_bytes());
            assert!(
                serde_json::from_str::<Build<RecordedFiles<'_>>>(&raw).is_err(),
                "{files}"
            );
            assert!(Manifest::decode(&frame).is_err(), "{files}");
            assert_eq!(
                Links::decode(&frame).unwrap_err().to_string(),
                Placement::decode(&frame).unwrap_err().to_string(),
                "{files}"
            );
            assert!(covers(&["A".into()]).is_err(), "{files}");
        }
    }

    #[test]
    fn a_matching_prefix_never_proves_publication_coverage() {
        let kv = covalence_kv_memory::MemoryKv::default();
        // Put the targets after a long shared prefix, across decoder writes.
        let manifest = |target: &str| {
            format!(
                r#"{{"lake":"l","tree":"t","files":{{"A":{{"text":"{}"}}}},"targets":["{target}"]}}"#,
                "x".repeat(256 * 1024)
            )
        };
        let local = manifest("A");
        let check = |frame: Vec<u8>| {
            kv.put(b"build", Bytes::from(frame)).unwrap();
            Recording::parse(local.as_bytes())?.covered(&kv, "build")
        };
        let frame = |bytes: &[u8]| zstd::encode_all(bytes, 1).unwrap();
        let (left, right) = local.as_bytes().split_at(128 * 1024);
        assert!(check([frame(left), frame(right)].concat()).unwrap());
        assert!(!check(frame(manifest("B").as_bytes())).unwrap());
        assert!(check(frame(left)).is_err());
        assert!(check(frame(local.replace("[\"A\"]", "[1]").as_bytes())).is_err());

        let equal = frame(local.as_bytes());
        assert!(check([equal.clone(), frame(b" ")].concat()).unwrap());
        assert!(check([equal.clone(), frame(b"null")].concat()).is_err());
        let mut cut = frame(b"extra");
        cut.pop();
        assert!(check([equal, cut].concat()).is_err());
    }

    #[test]
    fn coverage_checks_differing_batches_before_replacing_a_publication() {
        let kv = covalence_kv_memory::MemoryKv::default();
        let mut published = Manifest {
            lake: "l".into(),
            tree: "t".into(),
            targets: vec!["A".into(), "B".into()],
            files: BTreeMap::new(),
        };
        for i in 0..10 {
            published
                .files
                .insert(format!("file{i}"), Content::Text("λ\n".repeat(128 * 1024)));
        }
        let raw = crate::error::encode(&published).unwrap();
        let frame = |bytes: &[u8]| zstd::encode_all(bytes, 1).unwrap();
        // The mismatch can come before the first file or after a whole
        // batch of equal bytes. Both publications cover the requested build.
        let narrow = br#"{"lake":"l","tree":"t","targets":["B"],"files":{}}"#;
        published.files.remove("file9");
        let shorter = crate::error::encode(&published).unwrap();
        let stored = Bytes::from(frame(&raw));
        kv.put(b"build", stored.clone()).unwrap();
        for (local, count) in [(narrow.as_slice(), 0), (shorter.as_slice(), 9)] {
            let recording = Recording::parse(local).unwrap();
            assert_eq!(recording.publish(&kv, "build").unwrap(), count);
            assert_eq!(kv.get(b"build").unwrap().unwrap(), stored);
        }

        // Even when replacement is needed, validate the last file and EOF.
        let other = br#"{"lake":"l","tree":"t","targets":["C"],"files":{}}"#;
        let publish = || Recording::parse(other).unwrap().publish(&kv, "build");
        let prefix = frame(&raw[..raw.len() - 2]);
        for tail in [
            frame(br#", "last":{"link":false}}}"#),
            frame(b"}}null"),
            frame(b"}}")[..4].to_vec(),
        ] {
            let bad = Bytes::from([&prefix[..], &tail].concat());
            kv.put(b"build", bad.clone()).unwrap();
            assert!(publish().is_err());
            assert_eq!(kv.get(b"build").unwrap().unwrap(), bad);
        }
        kv.put(b"build", stored).unwrap();
        assert_eq!(publish().unwrap(), 0);
        assert_eq!(
            &kv.get(b"build").unwrap().unwrap()[..],
            zstd::encode_all(&other[..], 9).unwrap()
        );
    }

    #[test]
    fn manifest_writing_reports_errors_including_the_last_buffer() {
        let mut manifest = Manifest {
            lake: "l".into(),
            tree: "t".into(),
            targets: Vec::new(),
            files: BTreeMap::new(),
        };
        for len in [1, 256 * 1024] {
            manifest
                .files
                .insert("A.trace".into(), Content::Text("x".repeat(len)));
            let mut short = [0; 16];
            let error = manifest.write_json(&mut short[..], 1024).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::WriteZero);
        }
    }

    type PlainPlacement = Build<Vec<(Box<str>, Content<Box<str>>)>>;

    // Compare the original strings, not how a restore stores them.
    fn unpack(build: Placement) -> PlainPlacement {
        let files = build
            .files
            .into_iter()
            .map(|(path, content)| {
                let value = match content {
                    Content::Link(name) => Content::Link(name),
                    Content::Text(text) => {
                        Content::Text(str::from_utf8(&text.bytes()).unwrap().into())
                    }
                };
                (path, value)
            })
            .collect();
        Build {
            lake: build.lake,
            tree: build.tree,
            targets: build.targets,
            files,
        }
    }

    #[test]
    fn manifest_decoding_keeps_the_last_value_for_each_path() {
        let manifest =
            |files: &str| format!(r#"{{"lake":"l","tree":"t","targets":[],"files":{files}}}"#);
        for files in [
            r#"{}"#,
            r#"{"A":{"text":"a"},"B":{"link":"b"}}"#,
            r#"{"A":{"link":"a"},"\u0041":{"text":"new"}}"#,
            r#"{"A":{"link":"a"},"B":{"text":"b"},"A":{"text":"new"},"B":{"link":"last"}}"#,
            r#"{"B":{"text":"b"},"C":{"link":"c"},"A":{"link":"a"},"B":{"link":"new"}}"#,
        ] {
            let expected: BTreeMap<String, Content> = json(files.as_bytes()).unwrap();
            let text = manifest(files);
            assert_eq!(json::<Manifest>(text.as_bytes()).unwrap().files, expected);
            let links: Vec<Box<str>> = expected
                .values()
                .filter_map(|value| match value {
                    Content::Link(name) => Some(name.as_str().into()),
                    Content::Text(_) => None,
                })
                .collect();
            assert_eq!(json::<Links>(text.as_bytes()).unwrap().files, links);
            assert_eq!(
                unpack(json::<Placement>(text.as_bytes()).unwrap()).files,
                json::<BTreeMap<Box<str>, Content<Box<str>>>>(files.as_bytes())
                    .unwrap()
                    .into_iter()
                    .collect::<Vec<_>>()
            );
        }
        // Invalid entries must fail even if overwritten or after a key reversal.
        for files in [
            r#"{"A":{"link":0},"A":{"text":"new"}}"#,
            r#"{"B":{"text":"b"},"A":{"link":"a"},"C":{"unknown":"c"}}"#,
        ] {
            let text = manifest(files);
            assert!(json::<Manifest>(text.as_bytes()).is_err());
            assert!(json::<Placement>(text.as_bytes()).is_err());
            assert!(json::<Links>(text.as_bytes()).is_err());
        }
    }

    #[test]
    fn parallel_file_ranges_check_order_even_for_discarded_text() {
        // Force multiple readers even on single-core test hosts. Each
        // map except the last contains just one large inline file.
        let text = "x".repeat(600_000);
        let prefix = ["B", "C", "D", "E"]
            .map(|key| format!(r#""{key}":{{"text":"{text}"}}"#))
            .join(",");
        let read = |tail: &str| {
            let mut paths = Vec::new();
            let input = format!("{prefix},{tail}}}}}");
            let valid = parallel_files::<CheckedString>(
                &mut input.as_bytes(),
                vec![b'{'],
                3,
                "A".into(),
                |path, _| paths.push(path.0.into_owned()),
            )
            .unwrap();
            valid.then_some(paths)
        };
        assert_eq!(
            read(r#""F":{"link":"file"}"#).unwrap(),
            ["B", "C", "D", "E", "F"]
        );
        assert!(read(r#""\u0042":{"link":"file"}"#).is_none());
        assert!(read(r#""F":{"text":0}"#).is_none());
    }

    #[test]
    fn batched_restores_match_whole_manifests_across_file_and_frame_boundaries() {
        let mut prefix =
            String::from(r#"{"lake":"l","tree":"t","targets":[],"files":{"A":{"link":"first"}"#);
        // Span several batches with escaped inline files and a link between them.
        let text = format!("{}{}", r"λ\n".repeat(4096), "x".repeat(496 * 1024));
        for i in 0..18 {
            prefix.push_str(&format!(
                r#", "B{i:02}":{{"text":"{text}"}},"B{i:02}.o":{{"link":"{i}"}}"#
            ));
        }
        let compress = |s: &str| zstd::encode_all(s.as_bytes(), 1).unwrap();
        // The escaped row outgrows a worker chunk. Split the frame
        // inside its value, not at a JSON boundary.
        prefix.push_str(r#", "B99":{"text":""#);
        prefix.push_str(&r"\u03bb".repeat(180_000));
        let split = compress(&prefix);
        let ordered = [&split[..], &compress(r#""}}}"#)].concat();
        prefix.push_str(r#""}"#);
        let first = compress(&prefix);
        let decoder = zstd::Decoder::with_buffer(&ordered[..]).unwrap();
        let reused =
            Links::batches::<CheckedString>(decoder, ReadMode::Restore, |_, _, _| {}).unwrap();
        assert!(reused.is_some());
        for suffix in [
            r#","C":{"text":"end"}}}"#,
            // Overwrite a link in the first batch under an escaped spelling.
            r#", "\u0041":{"text":"last"}}}"#,
            r#", "Z":{"text":"before"},"Z":{"link":"after"}}} "#,
        ] {
            let frame = [&first[..], &compress(suffix)].concat();
            assert_eq!(
                unpack(Placement::for_placement(&frame).unwrap()),
                Build::decode(&frame).unwrap()
            );
            assert_eq!(
                Links::for_reuse(&frame).unwrap(),
                Links::decode(&frame).unwrap()
            );
        }
        for tail in [
            compress(r#","C":{"text":"\ud800"}}}"#),
            compress(r#"},"files":{}}"#),
            compress(r#"}}{}"#),
            compress(r#",}}"#),
            compress(r#"}"#),
            [compress(r#"}}"#), first[..4].to_vec()].concat(),
        ] {
            let frame = [&first[..], &tail].concat();
            let error = Placement::decode(&frame).unwrap_err().to_string();
            assert_eq!(
                Placement::for_placement(&frame).unwrap_err().to_string(),
                error
            );
            assert_eq!(Links::for_reuse(&frame).unwrap_err().to_string(), error);
        }
    }

    #[test]
    fn placement_shares_only_matching_blocks_and_writes_exact_inline_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let mut files = BTreeMap::new();
        // Cross both a block boundary within λ and the 4 MiB batch cut.
        let start = format!("{}λ", "a".repeat(4095));
        for i in 0..10 {
            let text = format!("{start}{i}{}\n{}", "b".repeat(508 * 1024), "c".repeat(i));
            files.insert(format!(".lake/build/{i}.setup.json"), Content::Text(text));
            files.insert(
                format!(".lake/build/{i}.trace"),
                Content::Text("small".into()),
            );
        }
        let manifest = Manifest {
            lake: "l".into(),
            tree: "t".into(),
            targets: vec![],
            files,
        };
        let frame = zstd::encode_all(serde_json::to_vec(&manifest).unwrap().as_slice(), 1).unwrap();
        let build = Placement::for_placement(&frame).unwrap();
        let blocks = |i: usize| {
            let Content::Text(Inline::Blocks(blocks)) = &build.files[i].1 else {
                panic!("expected shared setup file");
            };
            blocks
        };
        assert!(Arc::ptr_eq(&blocks(0)[0], &blocks(18)[0]));
        assert!(!Arc::ptr_eq(&blocks(0)[1], &blocks(18)[1]));
        let packages = [Package {
            name: "root".into(),
            source: Source::Repository,
            dir: "".into(),
        }];
        assert!(
            build
                .place(&project(tmp.path()), &packages, tmp.path())
                .unwrap()
        );
        for (path, content) in manifest.files {
            let Content::Text(text) = content else {
                panic!("expected inline file")
            };
            assert_eq!(fs::read(tmp.path().join(path)).unwrap(), text.as_bytes());
        }
        assert_eq!(fs::read(tmp.path().join(PLACED)).unwrap(), b"l t");
    }

    #[test]
    fn occupied_build_rechecks_links_and_recovers_inline_files_after_eviction() {
        let tmp = tempfile::tempdir().unwrap();
        let project = project(tmp.path());
        let packages = [Package {
            name: "root".into(),
            dir: "".into(),
            source: Source::Repository,
        }];
        let marker = tmp.path().join(PLACED);
        fs::create_dir_all(marker.parent().unwrap()).unwrap();
        fs::write(&marker, "l t").unwrap();
        let raw = br#"{"lake":"l","tree":"t","targets":["A"],"files":{
            ".lake/build/Z":{"link":"ignored"},
            ".lake/build/A":{"link":"a"},
            ".lake/build/\u005a":{"text":"\u03bb\n"}}}"#;
        let frame = Bytes::from(zstd::encode_all(&raw[..], 1).unwrap());
        let prepare = |lake, tree, target: &str| {
            Restore::prepare(&project, frame.clone(), lake, tree, &[target.to_owned()]).unwrap()
        };
        assert!(prepare("other", "t", "A").is_none());
        assert!(prepare("l", "other", "A").is_none());
        assert!(prepare("l", "t", "B").is_none());
        let restore = prepare("l", "t", "A").unwrap();
        assert!(matches!(restore, Restore::Occupied { .. }));
        assert!(!restore.present(tmp.path()).unwrap());
        fs::write(tmp.path().join("a"), "artifact").unwrap();
        assert!(restore.present(tmp.path()).unwrap());
        let place = || restore.place(&project, &packages, tmp.path()).unwrap();
        assert!(place());
        assert!(!tmp.path().join(".lake/build/A").exists());
        fs::write(&marker, "other").unwrap();
        assert!(!place());
        assert_eq!(fs::read_to_string(&marker).unwrap(), "other");
        fs::remove_dir_all(marker.parent().unwrap()).unwrap();
        assert!(place());
        assert_eq!(
            fs::read(tmp.path().join(".lake/build/A")).unwrap(),
            b"artifact"
        );
        assert_eq!(
            fs::read_to_string(tmp.path().join(".lake/build/Z")).unwrap(),
            "λ\n"
        );
        assert_eq!(fs::read_to_string(marker).unwrap(), "l t");
    }

    #[test]
    fn presence_requires_every_distinct_link_and_ignores_inline_files() {
        let dir = tempfile::tempdir().unwrap();
        let artifacts = dir.path();
        let mut manifest = Placement {
            lake: "l".into(),
            tree: "t".into(),
            targets: Vec::new(),
            files: vec![(
                "A.trace".into(),
                Content::Text(Inline::Plain("trace".into())),
            )],
        };
        assert!(manifest.present(artifacts).unwrap());
        for path in ["B", "C"] {
            manifest
                .files
                .push((path.into(), Content::Link("first".into())));
        }
        assert!(!manifest.present(artifacts).unwrap());
        fs::write(artifacts.join("first"), "").unwrap();
        assert!(manifest.present(artifacts).unwrap());

        // Leave a short final batch and check its last name too.
        for i in 0..2 * PRESENCE_WORKERS {
            let name = format!("file{i:04}");
            fs::write(artifacts.join(&name), "").unwrap();
            manifest
                .files
                .push((name.clone().into(), Content::Link(name.into())));
        }
        assert!(manifest.present(artifacts).unwrap());
        manifest
            .files
            .push(("Z".into(), Content::Link("last".into())));
        fs::create_dir(artifacts.join("last")).unwrap();
        assert!(!manifest.present(artifacts).unwrap());
    }

    #[test]
    fn presence_rechecks_links_and_their_targets() {
        let dir = tempfile::tempdir().unwrap();
        let artifacts = dir.path();
        fs::write(artifacts.join("first"), "file").unwrap();
        std::os::unix::fs::symlink("target", artifacts.join("other")).unwrap();
        let manifest = Placement {
            lake: "l".into(),
            tree: "t".into(),
            targets: Vec::new(),
            files: vec![
                ("A".into(), Content::Link("first".into())),
                ("B".into(), Content::Link("other".into())),
            ],
        };
        let target = artifacts.join("target");
        assert!(!manifest.present(artifacts).unwrap());
        fs::write(&target, "file").unwrap();
        assert!(manifest.present(artifacts).unwrap());
        fs::remove_file(&target).unwrap();
        fs::create_dir(&target).unwrap();
        assert!(!manifest.present(artifacts).unwrap());
    }

    #[test]
    fn inline_reads_reopen_each_name_and_use_the_walked_size_only_as_a_hint() {
        let dir = tempfile::tempdir().unwrap();
        let one = dir.path().join("A.trace");
        let two = dir.path().join("sub/A.trace");
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(&one, b"first").unwrap();
        fs::write(&two, b"second").unwrap();
        let mut reader = InlineReader::default();
        assert_eq!(reader.read(&one, 1).unwrap(), b"first");
        fs::write(&one, b"next").unwrap();
        assert_eq!(reader.read(&one, 5).unwrap(), b"next");
        assert_eq!(reader.read(&two, 6).unwrap(), b"second");
        fs::write(&two, vec![0; TEXT_LIMIT as usize + 2]).unwrap();
        assert_eq!(reader.read(&two, 6).unwrap().len() as u64, TEXT_LIMIT + 1);
        fs::remove_file(&two).unwrap();
        std::os::unix::fs::symlink(&one, &two).unwrap();
        assert!(reader.read(&two, 6).is_err());
    }

    #[test]
    fn a_recorded_build_places_into_another_checkout() {
        let temporary = tempfile::tempdir().unwrap();
        let artifacts = temporary.path().join("cache/artifacts");
        fs::create_dir_all(&artifacts).unwrap();
        fs::write(artifacts.join("0123456789abcdef.olean"), "olean").unwrap();
        let one = temporary.path().join("one");
        let lib = one.join(".lake/packages/dep/.lake/build/lib/lean");
        fs::create_dir_all(&lib).unwrap();
        fs::hard_link(
            artifacts.join("0123456789abcdef.olean"),
            lib.join("A.olean"),
        )
        .unwrap();
        fs::write(lib.join("A.olean.hash"), "0123456789abcdef").unwrap();
        fs::write(lib.join("A.trace"), r#"{"depHash": "1"}"#).unwrap();
        // Rebuilt with the bytes of an artifact already cached: Lake leaves a
        // copy, not a link. Too large to carry inline.
        let large = vec![0xffu8; (TEXT_LIMIT + 1) as usize];
        fs::write(artifacts.join("fedcba9876543210.c"), &large).unwrap();
        let ir = one.join(".lake/packages/dep/.lake/build/ir");
        fs::create_dir_all(&ir).unwrap();
        fs::write(ir.join("A.c"), &large).unwrap();
        fs::write(ir.join("A.c.hash"), "fedcba9876543210").unwrap();
        // An executable Lake linked, which seeds leave to the pool too.
        let bin = one.join(".lake/build/bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("tool"), [0xff, 0xfe, 0x00]).unwrap();
        fs::set_permissions(bin.join("tool"), fs::Permissions::from_mode(0o755)).unwrap();
        let packages = [
            Package {
                name: "root".into(),
                source: Source::Repository,
                dir: "".into(),
            },
            Package {
                name: "dep".into(),
                source: Source::Git {
                    repository: "o/d".into(),
                    commit: "a".repeat(40),
                },
                dir: ".lake/packages/dep".into(),
            },
        ];
        let manifest = Manifest::record(
            &project(&one),
            &packages,
            &artifacts,
            "l".into(),
            "t".into(),
            &["A".into()],
        )
        .unwrap()
        .unwrap();
        let path = temporary.path().join("manifest.json");
        manifest.save(&path).unwrap();
        let manifest: Manifest = json(&fs::read(&path).unwrap()).unwrap();
        let prefix = ".lake/packages/dep/.lake/build/lib/lean";
        let ir = ".lake/packages/dep/.lake/build/ir";
        assert_eq!(
            manifest.files,
            BTreeMap::from([
                (
                    format!("{ir}/A.c"),
                    Content::Link("fedcba9876543210.c".into())
                ),
                (
                    format!("{ir}/A.c.hash"),
                    Content::Text("fedcba9876543210".into())
                ),
                (
                    format!("{prefix}/A.olean"),
                    Content::Link("0123456789abcdef.olean".into())
                ),
                (
                    format!("{prefix}/A.olean.hash"),
                    Content::Text("0123456789abcdef".into())
                ),
                (
                    format!("{prefix}/A.trace"),
                    Content::Text(r#"{"depHash": "1"}"#.into())
                ),
            ])
        );
        assert!(manifest.covers(&[]) && manifest.covers(&["A".into()]));
        assert!(!manifest.covers(&["B".into()]));

        let manifest: Placement = json(&fs::read(&path).unwrap()).unwrap();
        let two = temporary.path().join("two");
        fs::create_dir_all(two.join(".lake/build")).unwrap();
        fs::write(two.join(".lake/build/other"), "").unwrap();
        assert!(manifest.present(&artifacts).unwrap());
        // Another tree's build is left to Lake.
        let place = || {
            manifest
                .place(&project(&two), &packages, &artifacts)
                .unwrap()
        };
        assert!(!place());
        fs::remove_file(two.join(".lake/build/other")).unwrap();
        assert!(place());
        // The placed build stays, until Lake builds anything else.
        assert!(place());
        forget(&project(&two)).unwrap();
        fs::write(two.join(".lake/build/built"), "").unwrap();
        assert!(!place());
        let placed = fs::metadata(two.join(prefix).join("A.olean")).unwrap();
        let cached = fs::metadata(artifacts.join("0123456789abcdef.olean")).unwrap();
        assert_eq!(placed.ino(), cached.ino());
        assert_eq!(
            fs::read_to_string(two.join(prefix).join("A.trace")).unwrap(),
            r#"{"depHash": "1"}"#
        );

        fs::remove_file(artifacts.join("0123456789abcdef.olean")).unwrap();
        assert!(!manifest.present(&artifacts).unwrap());

        // A copy whose bytes differ from the artifact its hash names is not it.
        let mut other = large.clone();
        other[0] = 0;
        fs::remove_file(one.join(ir).join("A.c")).unwrap();
        fs::write(one.join(ir).join("A.c"), &other).unwrap();
        let record = Manifest::record(
            &project(&one),
            &packages,
            &artifacts,
            "l".into(),
            "t".into(),
            &[],
        );
        assert!(record.unwrap().is_none());
    }

    #[test]
    fn artifact_indexes_resolve_aliases_in_directory_order_even_on_key_collisions() {
        // Fix the read order rather than relying on a filesystem's enumeration.
        let mut names = String::new();
        let mut inodes = Vec::new();
        for (id, name) in [
            ((1, 8), "α.z.extra"),
            ((1, 9), "αβ.other"),
            ((1, 8), "α.a"),
            ((2, 8), "no-dot"),
            ((1, 7), ".hidden"),
        ] {
            inodes.push((id, names.len()));
            names.push_str(name);
            names.push('\0');
        }
        inodes.sort_unstable();
        let cache = ArtifactNames { names, inodes };
        assert_eq!(cache.linked((1, 8)), Some("α.a"));
        assert_eq!(cache.linked((2, 8)), Some("no-dot"));
        for id in [(0, 8), (1, 10), (3, 8)] {
            assert_eq!(cache.linked(id), None);
        }
        let index = cache.copies(|_| 0);
        let matches = |hash| cache.candidates(&index, 0, hash).collect::<Vec<_>>();
        assert_eq!(matches("α"), ["α.z.extra", "α.a"]);
        assert_eq!(matches("αβ"), ["αβ.other"]);
        assert_eq!(matches(""), [".hidden"]);
        assert!(matches("α.z").is_empty());
        assert!(matches("no-dot").is_empty());
    }

    #[test]
    fn artifact_length_filter_keeps_copy_symlinks_and_falls_back_to_all_names() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        fs::create_dir(&cache).unwrap();
        fs::write(cache.join("unused.ir"), b"other size").unwrap();
        fs::write(cache.join("kept.c"), [0xff]).unwrap();
        std::os::unix::fs::symlink("kept.c", cache.join("copy.c")).unwrap();
        let read = |sizes| ArtifactNames::read(fs::read_dir(&cache).unwrap(), sizes).unwrap();
        assert_eq!(read(None).inodes.len(), 3);
        let filtered = read(Some(HashSet::from([1])));
        assert_eq!(filtered.inodes.len(), 2);
        let index = filtered.copies(|_| 0);
        assert_eq!(
            filtered.candidates(&index, 0, "kept").next(),
            Some("kept.c")
        );
        assert_eq!(
            filtered.candidates(&index, 0, "copy").next(),
            Some("copy.c")
        );
    }

    #[test]
    fn recording_shares_large_text_without_changing_json_or_copy_hints() {
        let dir = tempfile::tempdir().unwrap();
        let artifacts = dir.path().join("artifacts");
        let build = dir.path().join(".lake/build");
        fs::create_dir_all(&artifacts).unwrap();
        fs::create_dir_all(&build).unwrap();
        // Walk order is descending. Split a code point across two blocks,
        // and give the two setup files different final blocks.
        let prefix = format!("{}λ{}", "a".repeat(4095), "b".repeat(32 * 1024));
        let padding = " ".repeat(32 * 1024);
        let texts = [
            ("Z.setup.json", format!("{prefix}\"\\\n")),
            ("Y.trace", "small".into()),
            ("X.setup.json", format!("{prefix}other")),
            ("B.hash", format!("{padding}missing")),
            ("A.hash", format!("{padding}right\n")),
        ];
        for (name, text) in &texts {
            fs::write(build.join(name), text).unwrap();
        }
        fs::write(artifacts.join("right.olean"), [0xff]).unwrap();
        fs::write(build.join("A"), [0xff]).unwrap();
        let packages = [Package {
            name: "root".into(),
            source: Source::Repository,
            dir: "".into(),
        }];
        let record = || {
            Manifest::record(
                &project(dir.path()),
                &packages,
                &artifacts,
                "l".into(),
                "t".into(),
                &[],
            )
            .unwrap()
        };
        let capture = record().unwrap();
        let blocks = |name: &str| {
            let Content::Text(Inline::Blocks(blocks)) =
                &capture.files[&format!(".lake/build/{name}")]
            else {
                panic!("expected shared text for {name}");
            };
            blocks
        };
        assert!(Arc::ptr_eq(
            &blocks("Z.setup.json")[0],
            &blocks("X.setup.json")[0]
        ));
        assert!(Arc::ptr_eq(&blocks("B.hash")[0], &blocks("A.hash")[0]));
        let mut files =
            BTreeMap::from([(".lake/build/A".into(), Content::Link("right.olean".into()))]);
        for (name, text) in texts {
            files.insert(format!(".lake/build/{name}"), Content::Text(text));
        }
        let expected = Manifest {
            lake: "l".into(),
            tree: "t".into(),
            targets: vec![],
            files,
        };
        let path = dir.path().join("manifest");
        capture.save(&path).unwrap();
        assert_eq!(
            fs::read(path).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );

        fs::write(build.join("A"), [0xfe]).unwrap();
        assert!(record().is_none());
    }

    #[test]
    fn recording_keeps_distinct_copy_hints_for_the_same_inode() {
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let build = dir.path().join(".lake/build");
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&build).unwrap();
        let original = cache.join("first.olean");
        fs::write(&original, [0xff]).unwrap();
        fs::hard_link(&original, cache.join("second.olean.private")).unwrap();
        fs::hard_link(
            &original,
            cache.join(std::ffi::OsStr::from_bytes(b"third.\xff")),
        )
        .unwrap();
        for stem in ["first", "second"] {
            fs::copy(&original, build.join(stem)).unwrap();
            fs::write(build.join(format!("{stem}.hash")), format!(" {stem}\n")).unwrap();
        }
        let packages = [Package {
            name: "root".into(),
            source: Source::Repository,
            dir: "".into(),
        }];
        let record = || {
            Manifest::record(
                &project(dir.path()),
                &packages,
                &cache,
                "l".into(),
                "t".into(),
                &[],
            )
            .unwrap()
        };
        let files = record().unwrap().files;
        assert_eq!(
            files[".lake/build/first"],
            Content::Link("first.olean".into())
        );
        assert_eq!(
            files[".lake/build/second"],
            Content::Link("second.olean.private".into())
        );
        fs::write(build.join("second.hash"), "third").unwrap();
        assert!(record().is_none());
    }

    #[test]
    fn matching_a_copy_checks_both_files_through_eof() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("built");
        let b = dir.path().join("cached");
        let mut bytes = vec![42; 256 * 1024 + 1];
        fs::write(&a, &bytes).unwrap();
        fs::write(&b, &bytes).unwrap();
        assert!(same_bytes(&a, &b).unwrap());
        *bytes.last_mut().unwrap() = 0;
        fs::write(&b, &bytes).unwrap();
        assert!(!same_bytes(&a, &b).unwrap());
        bytes.pop();
        fs::write(&b, &bytes).unwrap();
        assert!(!same_bytes(&a, &b).unwrap());
        assert!(!same_bytes(&b, &a).unwrap());
    }

    #[test]
    fn sidecars_select_candidates_but_only_matching_bytes_link() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("artifacts");
        let build = dir.path().join(".lake/build");
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(build.join("bin")).unwrap();
        let key = "0123456789abcdef";
        let candidate = "0123456789abcdef.olean";
        let sidecar = "fedcba9876543210.art";
        fs::write(cache.join(candidate), "right").unwrap();
        fs::write(cache.join("0123456789abcdef.c"), "other").unwrap();
        fs::write(cache.join(sidecar), key).unwrap();
        // Ordinary inline hash, linked hash, omitted hash, and a hash
        // which is itself a rebuilt copy named by a second sidecar.
        for name in ["A", "B", "bin/C", "D"] {
            fs::write(build.join(name), "right").unwrap();
        }
        fs::write(build.join("A.hash"), format!("{key}\n")).unwrap();
        fs::hard_link(cache.join(sidecar), build.join("B.hash")).unwrap();
        fs::write(build.join("bin/C.hash"), key).unwrap();
        fs::set_permissions(build.join("bin/C.hash"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(build.join("D.hash"), key).unwrap();
        fs::write(build.join("D.hash.hash"), "fedcba9876543210").unwrap();
        fs::write(build.join("E"), "wrong").unwrap();
        fs::write(build.join("E.hash"), key).unwrap();
        let packages = [Package {
            name: "root".into(),
            source: Source::Repository,
            dir: "".into(),
        }];
        let record = || {
            Manifest::record(
                &project(dir.path()),
                &packages,
                &cache,
                "l".into(),
                "t".into(),
                &[],
            )
            .unwrap()
        };
        let files = record().unwrap().files;
        for name in ["A", "B", "bin/C", "D"] {
            assert_eq!(
                files[&format!(".lake/build/{name}")],
                Content::Link(candidate.into())
            );
        }
        assert_eq!(files[".lake/build/D.hash"], Content::Link(sidecar.into()));
        assert_eq!(
            files[".lake/build/E"],
            Content::Text(Inline::Plain("wrong".into()))
        );
        assert!(!files.contains_key(".lake/build/bin/C.hash"));
        fs::write(build.join("E"), [0xff; 5]).unwrap();
        assert!(record().is_none());
        fs::remove_file(build.join("E")).unwrap();
        std::os::unix::fs::symlink(cache.join(candidate), build.join("E")).unwrap();
        assert!(record().is_none());
    }

    #[test]
    fn placement_stays_inside_the_build_folders() {
        let temporary = tempfile::tempdir().unwrap();
        let packages = [Package {
            name: "root".into(),
            source: Source::Repository,
            dir: "".into(),
        }];
        for path in ["src/A.lean", ".lake/build/../../escape"] {
            let manifest = Placement {
                lake: "l".into(),
                tree: "t".into(),
                targets: Vec::new(),
                files: vec![(path.into(), Content::Text(Inline::Plain("".into())))],
            };
            assert!(
                manifest
                    .place(&project(temporary.path()), &packages, temporary.path())
                    .is_err(),
                "{path}"
            );
        }
    }

    #[test]
    fn placement_rechecks_siblings_before_clearing_any_package() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let packages = ["a", "b"].map(|name| Package {
            name: name.into(),
            source: Source::Repository,
            dir: name.into(),
        });
        let sentinel = root.join("a/.lake/build/old");
        fs::create_dir_all(sentinel.parent().unwrap()).unwrap();
        fs::write(&sentinel, "old").unwrap();
        for invalid in [
            "b/.lake/build/Z/../../escape",
            "b/.lake/build2/Z.trace",
            "c/.lake/build/Z.trace",
        ] {
            let manifest = Placement {
                lake: "l".into(),
                tree: "t".into(),
                targets: Vec::new(),
                files: ["a/.lake/build/A.trace", "b/.lake/build/B.trace", invalid]
                    .into_iter()
                    .map(|path| (path.into(), Content::Text(Inline::Plain("".into()))))
                    .collect(),
            };
            assert!(
                manifest.place(&project(root), &packages, root).is_err(),
                "{invalid}"
            );
            assert_eq!(fs::read(&sentinel).unwrap(), b"old");
            assert!(!root.join(PLACED).exists());
        }
    }

    #[test]
    fn build_folders_resolve_parents_inside_the_workspace() {
        let package = |dir: &str| Package {
            name: "p".into(),
            source: Source::Repository,
            dir: dir.into(),
        };
        assert_eq!(
            folder(&package("vendor/veir/../lean-sail")),
            Some(PathBuf::from("vendor/lean-sail/.lake/build"))
        );
        assert_eq!(folder(&package("")), Some(PathBuf::from(".lake/build")));
        assert_eq!(folder(&package("../..")), None);
    }

    #[test]
    fn keys_name_scope_workspace_lake_and_tree() {
        let temporary = tempfile::tempdir().unwrap();
        let (lake, tree) = ("b".repeat(64), "c".repeat(40));
        assert_eq!(
            key(&project(temporary.path()), "linux-x86_64/s", &lake, &tree).unwrap(),
            format!("lake/linux-x86_64/s/builds/o/r/{}/{tree}", &lake[..16])
        );
        assert!(key(&project(temporary.path()), "s", "l", &tree).is_err());
    }
}
