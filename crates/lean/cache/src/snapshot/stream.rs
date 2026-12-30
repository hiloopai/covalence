//! Read a verified v1 root one row at a time. Only the selected records and
//! their original pack groups need to survive validation.

use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    range::Range,
};

use covalence_lib_serde::{Deserialize, Serialize};
use tempfile::SpooledData;

use super::{
    Artifact, Batch, Closure, FlatMap, Record, Selection, VERSION, check_encoding, flat::Key,
    packs::Size,
};
use crate::{
    error::{Error, IoResult, Result, encode, invalid},
    mapping,
    project::Package,
};

// Match fixed v1 punctuation exactly. Let serde_json consume arbitrary
// values (including nested records), comparing their canonical bytes
// before advancing. A field straddling a window grows it geometrically.
pub(super) struct Window {
    file: Option<File>,
    buf: Vec<u8>,
    start: usize,
    offset: u64, // position of buf[0] in the verified root
}

fn canonical<'a, T: Deserialize<'a> + Serialize>(bytes: &'a [u8]) -> Result<(T, usize)> {
    let mut values = serde_json::Deserializer::from_slice(bytes).into_iter::<T>();
    let value = values
        .next()
        .ok_or_else(|| invalid("missing snapshot value"))?
        .map_err(|source| Error::Json {
            operation: "read build snapshot".into(),
            source,
        })?;
    let len = values.byte_offset();
    check_encoding(&bytes[..len], &value)?;
    Ok((value, len))
}

// Multibase prefix and 36 bytes (four header bytes + digest) in base32.
const CID_LEN: usize = 59;

// A complete canonical record in the verified root. Keep its location, not
// a second copy of every selected body, while transferring the artifacts.
#[derive(Clone, Copy)]
pub(super) struct Span {
    pos: u64,
    len: NonZeroUsize,
}

impl Window {
    pub(super) fn new(data: SpooledData) -> Self {
        // The in-memory spool already holds the whole verified root. Use it
        // as a single window; only a spill can refill from a backing file.
        let (file, buf) = match data {
            SpooledData::InMemory(bytes) => (None, bytes.into_inner()),
            SpooledData::OnDisk(file) => (Some(file), Vec::new()),
        };
        Self {
            file,
            buf,
            start: 0,
            offset: 0,
        }
    }

    // Planning and placement each walk records in wire order within a
    // package. Reuse the same private spool and read ahead across rows.
    pub(super) fn bytes(&mut self, span: Span) -> Result<&[u8]> {
        self.seek(span.pos)?;
        self.fill(span.len.get())?;
        Ok(&self.buf[self.start..self.start + span.len.get()])
    }

    fn position(&self) -> u64 {
        self.offset + self.start as u64
    }

    // Adjacent rows can share the current window, even across a rewind.
    fn seek(&mut self, pos: u64) -> Result<()> {
        if (self.offset..=self.offset + self.buf.len() as u64).contains(&pos) {
            self.start = (pos - self.offset) as usize;
        } else {
            self.file
                .as_mut()
                .ok_or_else(|| invalid("invalid snapshot offset"))?
                .seek(SeekFrom::Start(pos))
                .operation("seek spilled snapshot")?;
            self.buf.clear();
            self.offset = pos;
            self.start = 0;
        }
        Ok(())
    }

    fn fill(&mut self, min: usize) -> Result<()> {
        let remain = self.buf.len() - self.start;
        if remain >= min {
            return Ok(());
        }
        let Some(file) = &mut self.file else {
            return Err(invalid("truncated build snapshot"));
        };
        self.offset += self.start as u64;
        self.buf.copy_within(self.start.., 0);
        self.buf.truncate(remain);
        self.start = 0;
        let len = remain.max(1024 * 1024).max(min - remain);
        file.by_ref()
            .take(len as u64)
            .read_to_end(&mut self.buf)
            .operation("read spilled snapshot")?;
        if self.buf.len() < min {
            return Err(invalid("truncated build snapshot"));
        }
        Ok(())
    }

    fn eat(&mut self, bytes: &[u8]) -> Result<()> {
        self.fill(bytes.len())?;
        if !self.buf[self.start..].starts_with(bytes) {
            return Err(invalid("noncanonical build snapshot"));
        }
        self.start += bytes.len();
        Ok(())
    }

    // The v1 artifact has exactly two fields. Neither a canonical raw SHA-256
    // CID nor a decimal u64 can contain JSON escapes. Match the literals here
    // rather than parsing and reserializing an object for every reference.
    fn artifact(&mut self) -> Result<Artifact<&str>> {
        const BYTES: &[u8] = br#"","bytes":"#;
        const PREFIX: usize = CID_LEN + BYTES.len();
        self.eat(br#"{"cid":""#)?;
        // Keep the CID in the window while reading the byte count. Require
        // the closing brace, even for a number split across two reads.
        self.fill(PREFIX + 2)?;
        if !self.buf[self.start + CID_LEN..].starts_with(BYTES) {
            return Err(invalid("noncanonical snapshot artifact"));
        }
        // Require decimal digits with no sign or leading zeros. Checked
        // arithmetic also bounds the scan to at most 21 digits.
        let mut bytes = 0u64;
        let mut len = PREFIX;
        loop {
            self.fill(len + 1)?;
            let byte = self.buf[self.start + len];
            if byte == b'}' && len > PREFIX {
                break;
            }
            if !byte.is_ascii_digit() || (len > PREFIX && bytes == 0) {
                return Err(invalid("invalid snapshot artifact length"));
            }
            bytes = bytes
                .checked_mul(10)
                .and_then(|n| n.checked_add(u64::from(byte - b'0')))
                .ok_or_else(|| invalid("snapshot artifact length overflow"))?;
            len += 1;
        }
        let cid = str::from_utf8(&self.buf[self.start..self.start + CID_LEN])
            .map_err(|_| invalid("invalid snapshot artifact CID"))?;
        self.start += len + 1;
        let artifact = Artifact { cid, bytes };
        artifact.id()?;
        Ok(artifact)
    }

    fn value<T>(&mut self, mut parse: impl FnMut(&[u8]) -> Result<(T, usize)>) -> Result<T> {
        self.fill(1)?;
        loop {
            let bytes = &self.buf[self.start..];
            match parse(bytes) {
                Err(Error::Json { source, .. }) if source.is_eof() => {
                    let len = bytes.len();
                    self.fill(len + 1)?;
                }
                other => {
                    let (value, len) = other?;
                    self.start += len;
                    return Ok(value);
                }
            }
        }
    }

    fn rows(&mut self, mut visit: impl FnMut(&str, &mut Self) -> Result<()>) -> Result<usize> {
        self.eat(b"{")?;
        let mut key = String::new();
        let mut count = 0;
        loop {
            self.fill(1)?;
            if self.buf[self.start] == b'}' {
                self.start += 1;
                return Ok(count);
            }
            if count != 0 {
                self.eat(b",")?;
            }
            // Borrow unescaped keys while checking order. Only the last key
            // must survive a window refill; reuse its buffer across rows.
            self.value(|bytes| {
                let (Key(next), len) = canonical(bytes)?;
                if count != 0 && key.as_str() >= next.as_ref() {
                    return Err(invalid("unordered snapshot keys"));
                }
                next.as_ref().clone_into(&mut key);
                Ok(((), len))
            })?;
            self.eat(b":")?;
            visit(&key, self)?;
            count += 1;
        }
    }
}

pub(super) fn read<'a>(
    input: &mut Window,
    scope: &str,
    workspace: &str,
    wanted: &[Package],
    closure: Option<&Closure>,
    cache: Option<&Path>,
    storage: &'a mut Vec<String>,
) -> Result<Selection<&'a str>> {
    let mut hints = cache;
    loop {
        let (packages, table) = scan(input, scope, workspace, wanted, closure, hints)?;
        // Confirm listing hits after full validation. If a file vanished,
        // replay the same verified root once without hints before planning
        // transfers or mutating the cache.
        if let Some(dir) = hints.take()
            && packages
                .iter()
                .any(|(name, batch)| !confirmed(dir, name, batch))
        {
            continue;
        }
        *storage = table.chunks;
        return Ok(Selection {
            scope: scope.into(),
            records: packages,
            artifacts: bindings(storage, table.files),
            pack_ranges: table.ranges,
        });
    }
}

fn scan(
    input: &mut Window,
    scope: &str,
    workspace: &str,
    wanted: &[Package],
    closure: Option<&Closure>,
    cache: Option<&Path>,
) -> Result<(BTreeMap<String, Batch>, Table)> {
    input.start = 0;
    input.offset = 0;
    if let Some(file) = &mut input.file {
        file.rewind().operation("rewind snapshot")?;
        input.buf.clear();
    }
    input.eat(br#"{"format":"#)?;
    input.eat(&encode(&VERSION)?)?;
    input.eat(br#","scope":"#)?;
    input.eat(&encode(&scope)?)?;
    input.eat(br#","workspace":"#)?;
    input.eat(&encode(&workspace)?)?;
    input.eat(br#","packages":"#)?;
    let mut packages = BTreeMap::new();
    let mut names = Names::new();
    let count = input.rows(|name, input| {
        let keep = wanted.iter().any(|pkg| pkg.name == name);
        let records = names.package(name, input, keep, closure, cache)?;
        if keep {
            packages.insert(name.to_owned(), records);
        }
        Ok(())
    })?;
    if count == 0 {
        return Err(invalid("empty snapshot packages"));
    }
    let table = names.artifacts(input)?;
    input.eat(b"}")?;
    let more = match &mut input.file {
        Some(file) => file.read(&mut [0]).operation("check snapshot end")? != 0,
        None => false,
    };
    if input.start != input.buf.len() || more {
        return Err(invalid("incomplete or trailing snapshot data"));
    }
    Ok((packages, table))
}

fn confirmed(cache: &Path, name: &str, batch: &Batch) -> bool {
    let mut hits = batch
        .iter()
        .filter(|(_, record)| record.is_none())
        .peekable();
    if hits.peek().is_none() {
        return true;
    }
    let dir = cache.join("outputs").join(name);
    if !dir.canonicalize().is_ok_and(|p| p == dir) {
        return false;
    }
    // Reuse the path allocation, not the result of a prior lookup. Each
    // checked input key is a single 16-digit component without an extension.
    let mut path = dir;
    hits.all(|(key, _)| {
        key.push_json(&mut path);
        let present = path.exists();
        path.pop();
        present
    })
}

// Only checked record keys survive the scan. Keep the exact digits (including
// leading zeroes) inline, without allocating a string for every selected row.
#[derive(Clone, Copy)]
pub(super) struct Input([u8; 16]);

impl Input {
    fn parse(key: &str) -> Result<Self> {
        if !mapping::hex(key, 16) {
            return Err(invalid("invalid snapshot input"));
        }
        Ok(Self(input_key(key)?))
    }

    pub(super) fn push_json(&self, path: &mut PathBuf) {
        path.push(self.as_str());
        path.set_extension("json");
    }

    pub(super) fn as_str(&self) -> &str {
        str::from_utf8(&self.0).expect("validated snapshot hex digits")
    }
}

// Each indexed input must match a checked 16-digit record key below.
fn input_key(key: &str) -> Result<[u8; 16]> {
    key.as_bytes()
        .try_into()
        .map_err(|_| invalid("invalid snapshot module input"))
}

// Multiple modules or facets may name the same input. Selection is the
// union of those matches; a directory listing is only an installation hint.
#[derive(Default)]
struct Indexed {
    selected: bool,
    listed: bool,
}

const LIST_THRESHOLD: usize = 512;

type Listing = std::iter::Peekable<fs::ReadDir>;

fn outputs(cache: &Path, package: &str) -> Option<Listing> {
    let dir = cache.join("outputs").join(package);
    if dir.canonicalize().ok()? != dir {
        return None;
    }
    let mut entries = fs::read_dir(dir).ok()?.peekable();
    entries.peek()?.as_ref().ok()?;
    Some(entries)
}

// Spend at most one directory entry per selected input. Unknown entries
// and incomplete listings simply leave the regular install path in use.
fn listed(entries: Listing, limit: usize, mut mark: impl FnMut(&str)) {
    for entry in entries.take(limit) {
        let Ok(entry) = entry else { break };
        if let Some(name) = entry.file_name().to_str()
            && let Some(key) = name.strip_suffix(".json")
        {
            mark(key);
        }
    }
}

// Inputs are ordered by hash, so module outputs and native objects can
// interleave. Keep a few fully checked records and the exact spans of their
// data strings, without assuming any particular Lake version or schema.
#[derive(Default)]
struct RecordPatterns {
    patterns: [RecordPattern; 4],
    next: usize,
}

#[derive(Default)]
struct RecordPattern {
    wire: Vec<u8>,
    slots: Vec<Range<usize>>,
}

impl RecordPatterns {
    fn matching<'a>(&self, bytes: &'a [u8]) -> Option<(mapping::Names<'a>, usize)> {
        self.patterns.iter().find_map(|pattern| {
            pattern
                .matching(bytes)
                .map(|names| (names, pattern.wire.len()))
        })
    }

    fn validate(&mut self, bytes: &[u8], mut push: impl FnMut(&str)) -> Result<usize> {
        if let Some((names, len)) = self.matching(bytes) {
            for file in names.into_files() {
                push(&file);
            }
            return Ok(len);
        }
        let (record, len) = canonical::<Record>(bytes)?;
        if !record.local() || !record.within_depth() {
            return Err(invalid("invalid snapshot record"));
        }
        for file in record.names()? {
            push(&file);
        }
        // Bound scratch space independently of the largest record. Numeric
        // references and non-borrowed values use the ordinary decoder.
        if len <= 4096 {
            // Invalidate the old wire before reusing its slots: collecting
            // them can fail after recording only a prefix of the new row.
            let pattern = &mut self.patterns[self.next];
            pattern.wire.clear();
            pattern.slots.clear();
            if record.file_slots(&bytes[..len], &mut pattern.slots) {
                pattern.wire.extend_from_slice(&bytes[..len]);
                self.next = (self.next + 1) % self.patterns.len();
            }
        }
        Ok(len)
    }
}

impl RecordPattern {
    fn matching<'a>(&self, bytes: &'a [u8]) -> Option<mapping::Names<'a>> {
        let len = self.wire.len();
        if len == 0 || bytes.len() < len {
            return None;
        }
        // Check all fixed bytes first. Even a change to the last metadata
        // field should fall back before we build a second set of names.
        let mut start = 0;
        for slot in &self.slots {
            if self.wire[start..slot.start] != bytes[start..slot.start] {
                return None;
            }
            start = slot.end;
        }
        if self.wire[start..] != bytes[start..len] {
            return None;
        }
        // Only the contents of unescaped strings may vary. A valid file name
        // cannot contain a quote, escape or control byte. Check every slot in
        // wire order, even when two hashes coincide in either record.
        let mut names = mapping::Names::default();
        for &slot in &self.slots {
            names.file(str::from_utf8(&bytes[slot]).ok()?).ok()?;
        }
        Some(names)
    }
}

// Lake typically uses the same few extensions across the whole build.
// Bound the dictionary even when every file has a different suffix. An
// uncached suffix follows its bucket's other literals in insertion order.
const LITERAL: u8 = 16;

#[derive(Default)]
struct Bucket {
    keys: Vec<u64>,
    literals: String,
}

impl Bucket {
    // The bucket number supplies the high byte of the hash. Use the free
    // byte for a suffix index and a selection bit, not a lossy fingerprint.
    fn push(&mut self, hash: u64, tag: u8, suffix: &str, retain: bool) {
        if tag == LITERAL {
            self.literals.push_str(suffix);
            self.literals.push('\0');
        } else if self.literals.is_empty()
            && self.keys.len() >= 128
            && self.keys.len() == self.keys.capacity()
        {
            // Shared references need not survive until the artifact table.
            // Leave room for at least as many new keys as we kept, so a
            // nearly distinct batch cannot force a sort on every insertion.
            self.compact();
            self.keys.reserve(self.keys.len());
        }
        self.keys
            .push((hash << 8) | (u64::from(tag) << 1) | u64::from(!retain));
    }

    // Without literals, the suffix tag is an exact identity. The low bit
    // sorts selected before skipped, preserving the union on every pass.
    fn compact(&mut self) {
        self.keys.sort_unstable();
        self.keys.dedup_by_key(|key| *key >> 1);
    }

    fn visit(
        mut self,
        suffixes: &[Box<str>],
        mut visit: impl FnMut(u64, &str) -> Result<()>,
    ) -> Result<()> {
        if self.literals.is_empty() {
            self.compact();
            let suffix = |key: u64| suffixes[usize::from((key as u8) >> 1)].as_ref();
            // Packed order is wire order except when different extensions
            // share a hash. Only those ties need a string comparison.
            for group in self.keys.chunk_by_mut(|a, b| *a >> 8 == *b >> 8) {
                group.sort_unstable_by_key(|&key| suffix(key));
                for &key in group.iter() {
                    visit(key, suffix(key))?;
                }
            }
            return Ok(());
        }

        // Literal suffixes follow insertion order; resolve them before
        // sorting. Earlier compacted keys have only interned suffixes.
        let mut literals = self.literals.split_terminator('\0');
        let mut keys = Vec::with_capacity(self.keys.len());
        for &key in &self.keys {
            let tag = (key as u8) >> 1;
            let suffix = if tag == LITERAL {
                literals.next().expect("stored suffix")
            } else {
                &suffixes[usize::from(tag)]
            };
            keys.push((key, suffix));
        }
        // Compare full suffixes, not their encounter order. Selected sorts
        // first, so deduplication preserves the union across all references.
        keys.sort_unstable_by_key(|&(key, suffix)| (key >> 8, suffix, key & 1));
        keys.dedup_by_key(|(key, suffix)| (*key >> 8, *suffix));
        for (key, suffix) in keys {
            visit(key, suffix)?;
        }
        Ok(())
    }
}

// Partition by the first byte so bucket order is wire order. Sort only one
// bucket's references at a time, comparing the entire name including suffix.
struct Names {
    buckets: Vec<Bucket>,
    suffixes: Vec<Box<str>>,
    selected: bool,
}

impl Names {
    fn new() -> Self {
        Self {
            buckets: (0..=u8::MAX).map(|_| Bucket::default()).collect(),
            suffixes: Vec::new(),
            selected: false,
        }
    }

    fn push(&mut self, file: &str, retain: bool) {
        let (hash, suffix) = file.split_at(16);
        let hash = u64::from_str_radix(hash, 16).expect("validated Lake hash");
        let tag = self.suffix(suffix);
        self.buckets[(hash >> 56) as usize].push(hash, tag, suffix, retain);
        self.selected |= retain;
    }

    fn suffix(&mut self, suffix: &str) -> u8 {
        if let Some(tag) = self.suffixes.iter().position(|s| s.as_ref() == suffix) {
            return tag as u8;
        }
        let tag = self.suffixes.len() as u8;
        if tag < LITERAL {
            self.suffixes.push(suffix.into());
        }
        tag
    }

    fn visit(self, mut visit: impl FnMut(&str, bool) -> Result<()>) -> Result<()> {
        use std::fmt::Write;
        let mut name = String::new();
        for (prefix, bucket) in (0..=u8::MAX).zip(self.buckets) {
            bucket.visit(&self.suffixes, |key, suffix| {
                let hash = (u64::from(prefix) << 56) | (key >> 8);
                name.clear();
                write!(name, "{hash:016x}{suffix}").expect("write to string");
                visit(&name, key & 1 == 0)
            })?;
        }
        Ok(())
    }

    fn package(
        &mut self,
        name: &str,
        input: &mut Window,
        keep: bool,
        closure: Option<&Closure>,
        cache: Option<&Path>,
    ) -> Result<Batch> {
        mapping::segment_path(name)?;
        if name.contains('/') {
            return Err(invalid("invalid snapshot package"));
        }
        input.eat(br#"{"index":{"modules":"#)?;
        // Stream the index even for targeted restores. Keep only the distinct
        // inputs needed for coverage, not a second module map or target set.
        let wanted = closure.filter(|_| keep).and_then(|c| c.get(name));
        let longest = wanted
            .into_iter()
            .flatten()
            .map(String::len)
            .max()
            .unwrap_or(0);
        let mut required = HashMap::<_, Indexed>::new();
        let mut matched = 0;
        input.rows(|module, input| {
            let key = input.value(|b| {
                let (key, len) = canonical::<&str>(b)?;
                Ok((input_key(key)?, len))
            })?;
            let entry = required.entry(key).or_default();
            // Invert Index::inputs: an exact module or any ':' facet counts.
            // Bound prefix probes by local target lengths, not a remote key.
            if !entry.selected
                && wanted.is_some_and(|modules| {
                    modules.contains(module)
                        || module
                            .match_indices(':')
                            .take_while(|(i, _)| *i <= longest)
                            .any(|(i, _)| modules.contains(&module[..i]))
                })
            {
                entry.selected = true;
                matched += 1;
            }
            Ok(())
        })?;
        input.eat(br#"},"records":"#)?;
        let limit = if closure.is_some() {
            matched
        } else {
            required.len()
        };
        if keep
            && limit >= LIST_THRESHOLD
            && let Some(entries) = cache.and_then(|cache| outputs(cache, name))
        {
            listed(entries, limit, |key| {
                if let Some(hit) = required.get_mut(key.as_bytes()) {
                    hit.listed = true;
                }
            });
        }
        let mut records = Vec::new();
        let mut unindexed = Vec::new();
        let mut entries = None;
        let mut lookup = cache.filter(|_| keep && closure.is_none());
        let mut pattern = RecordPatterns::default();
        let count = input.rows(|key, input| {
            let key = Input::parse(key)?;
            let indexed = required.remove(&key.0);
            if indexed.is_none()
                && let Some(cache) = lookup.take()
            {
                entries = outputs(cache, name);
            }
            let defer = indexed.is_none() && entries.is_some();
            let entry = indexed.unwrap_or_default();
            let selected = keep && (closure.is_none() || entry.selected);
            let retain = selected && !entry.listed && !defer;
            let pos = input.position();
            input.value(|bytes| {
                // Even deferred rows must contribute to exact coverage. A
                // later miss promotes its names via the usual bucket union.
                let len = pattern.validate(bytes, |file| self.push(file, retain))?;
                if selected {
                    // Defer only the listing decision. The batch already
                    // holds the span needed to promote a miss later.
                    if defer {
                        unindexed.push(records.len());
                    }
                    let len =
                        NonZeroUsize::new(len).ok_or_else(|| invalid("empty snapshot record"))?;
                    records.push((key, (!entry.listed).then_some(Span { pos, len })));
                }
                Ok(((), len))
            })
        })?;
        input.eat(b"}")?;
        if count == 0 || !required.is_empty() {
            return Err(invalid("invalid snapshot module index"));
        }
        if let Some(entries) = entries {
            self.resolve(input, entries, unindexed, &mut records)?;
        }
        Ok(records)
    }

    fn resolve(
        &mut self,
        input: &mut Window,
        entries: Listing,
        unindexed: Vec<usize>,
        records: &mut Batch,
    ) -> Result<()> {
        if unindexed.len() >= LIST_THRESHOLD {
            listed(entries, unindexed.len(), |key| {
                if let Ok(i) = unindexed.binary_search_by(|r| records[*r].0.as_str().cmp(key)) {
                    records[unindexed[i]].1 = None;
                }
            });
        }
        // Only misses need another look at the verified spool. Leave the
        // cursor at the next package (or artifact table) even for sparse hits.
        let end = input.position();
        let mut pattern = RecordPatterns::default();
        for row in unindexed {
            let Some(span) = records[row].1 else { continue };
            let bytes = input.bytes(span)?;
            if pattern.validate(bytes, |file| self.push(file, true))? != bytes.len() {
                return Err(invalid("invalid snapshot record length"));
            }
        }
        input.seek(end)
    }

    fn artifacts(self, input: &mut Window) -> Result<Table> {
        // The exact expected keys are already known. Valid Lake names never
        // need escapes, so matching the sorted set also checks canonical
        // order, uniqueness and coverage in both directions.
        input.eat(br#","artifacts":{"#)?;
        // With no selected names (including a fully warm listing), no
        // pack can be useful. Still match every key and validate every row.
        let plan_packs = self.selected;
        let mut table = Table::default();
        // Release each bucket as we go. Pack boundaries are independent
        // of the hash prefix, so the table carries a group across buckets.
        let mut separator = b"\"".as_slice();
        self.visit(|key, keep| {
            if key.ends_with(".ltar") {
                return Err(invalid("unexpected archive in snapshot"));
            }
            input.eat(separator)?;
            separator = b",\"";
            input.eat(key.as_bytes())?;
            input.eat(b"\":")?;
            let artifact = input.artifact()?;
            if plan_packs {
                table.push(key, artifact, keep);
            }
            Ok(())
        })?;
        table.finish(table.size.bytes);
        input.eat(b"}")?;
        Ok(table)
    }
}

// The window moves on every refill. Store retained names and CIDs together
// in chunks, using offsets until the last append. This avoids two allocations
// per artifact without growing a single buffer as large as the whole table.
struct Row {
    chunk: usize,
    span: Range<usize>,
    key_len: usize,
    bytes: u64,
}

impl Row {
    fn store(chunks: &mut Vec<String>, key: &str, cid: &str, bytes: u64) -> Self {
        const CHUNK: usize = 64 * 1024;
        let len = key.len() + cid.len();
        if chunks.last().is_none_or(|s| s.capacity() - s.len() < len) {
            chunks.push(String::with_capacity(CHUNK.max(len)));
        }
        let chunk = chunks.len() - 1;
        let text = &mut chunks[chunk];
        let start = text.len();
        text.push_str(key);
        text.push_str(cid);
        Self {
            chunk,
            span: (start..text.len()).into(),
            key_len: key.len(),
            bytes,
        }
    }
}

fn bindings(chunks: &[String], rows: Vec<Row>) -> FlatMap<&str, Artifact<&str>> {
    // Collect through Vec so the equal-sized entries can reuse the row buffer.
    let files = rows
        .into_iter()
        .map(|row| {
            let (key, cid) = chunks[row.chunk][row.span].split_at(row.key_len);
            (
                key,
                Artifact {
                    cid,
                    bytes: row.bytes,
                },
            )
        })
        .collect::<Vec<_>>();
    FlatMap(files.into_boxed_slice())
}

// Only skipped, pack-eligible rows are speculative. Selected files
// (including oversized files between pack members) go straight into the
// retained chunks. Pending rows keep their wire order, not storage order.
enum Pending {
    Selected(Row),
    Skipped { key_len: usize, bytes: u64 },
}

#[derive(Default)]
struct Table {
    chunks: Vec<String>,
    files: Vec<Row>,
    ranges: Vec<std::ops::Range<usize>>,
    size: Size,
    selected: Size,
    pending: Vec<Pending>,
    skipped: String,
}

impl Table {
    fn push(&mut self, key: &str, artifact: Artifact<&str>, keep: bool) {
        let Artifact { cid, bytes } = artifact;
        if Size::eligible(bytes) {
            let total = self.size.bytes;
            if self.size.push(bytes) {
                self.finish(total);
            }
            if !keep {
                // Share one reusable buffer across skipped rows. The name
                // is variable length; the checked CID always has CID_LEN bytes.
                self.skipped.push_str(key);
                self.skipped.push_str(cid);
                self.pending.push(Pending::Skipped {
                    key_len: key.len(),
                    bytes,
                });
                return;
            }
            self.selected.push(bytes);
        } else if !keep {
            return;
        }
        let row = Row::store(&mut self.chunks, key, cid, bytes);
        self.pending.push(Pending::Selected(row));
    }

    // Missing files can only be a subset of selected files. A pack that
    // cannot pay off even for the whole selection never needs its other rows.
    fn finish(&mut self, total: u64) {
        let pack = self.selected.worthwhile(total);
        let start = self.files.len();
        let mut text = self.skipped.as_str();
        for row in self.pending.drain(..) {
            match row {
                Pending::Selected(row) => self.files.push(row),
                Pending::Skipped { key_len, bytes } if pack => {
                    let (key, rest) = text.split_at(key_len);
                    let (cid, rest) = rest.split_at(CID_LEN);
                    text = rest;
                    self.files
                        .push(Row::store(&mut self.chunks, key, cid, bytes));
                }
                Pending::Skipped { .. } => {}
            }
        }
        self.skipped.clear();
        if pack {
            self.ranges.push(start..self.files.len());
        }
        self.selected = Size::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use covalence_lib_cid::Sha256;
    use std::io::Write;

    fn window(row: &[u8], split: usize) -> Window {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(row).unwrap();
        file.seek(SeekFrom::Start(split as u64)).unwrap();
        Window {
            file: Some(file),
            buf: row[..split].to_vec(),
            start: 0,
            offset: 0,
        }
    }

    #[test]
    fn interleaved_records_recheck_slots_and_metadata_across_refills() {
        let module =
            br#"{"data":{"c":"0000000000000001.c","o":["0000000000000002.o"]},"service":null}"#;
        let object = br#"{"data":"0000000000000003.o"}"#;
        let alias =
            br#"{"data":{"c":"0000000000000004.c","o":["0000000000000004.o"]},"service":null}"#;
        for split in 0..=alias.len() {
            let mut patterns = RecordPatterns::default();
            patterns.validate(module, |_| {}).unwrap();
            patterns.validate(object, |_| {}).unwrap();
            assert!(patterns.matching(alias).is_some());
            let mut input = window(&[alias.as_slice(), b","].concat(), split);
            let mut files = Vec::new();
            input
                .value(|bytes| {
                    let len = patterns.validate(bytes, |file| files.push(file.to_owned()))?;
                    Ok(((), len))
                })
                .unwrap();
            input.eat(b",").unwrap();
            assert_eq!(files, ["0000000000000004.c"]);
            assert!(patterns.matching(object).is_some());
            let text = str::from_utf8(alias).unwrap();
            for bad in [text.replace("4.o", "4./"), text.replace("null", "true")] {
                assert!(
                    patterns
                        .validate(bad.as_bytes(), |_| panic!("partial match"))
                        .is_err()
                );
            }
        }
    }

    #[test]
    fn partial_slot_collection_cannot_reuse_an_evicted_record() {
        let mut patterns = RecordPatterns::default();
        let row = br#"{"data":["0000000000000001.c","0000000000000002.o"]}"#;
        patterns.validate(row, |_| {}).unwrap();
        for i in 1..patterns.patterns.len() {
            let other = format!(r#"{{"data":null,"meta":{i}}}"#);
            patterns.validate(other.as_bytes(), |_| {}).unwrap();
        }
        // The first slot matches `row`, but the number stops slot collection.
        let mixed = br#"{"data":["0000000000000001.c",3]}"#;
        let mut files = Vec::new();
        patterns
            .validate(mixed, |file| files.push(file.to_owned()))
            .unwrap();
        assert_eq!(files, ["0000000000000001.c", "0000000000000003.art"]);
        files.clear();
        patterns
            .validate(row, |file| files.push(file.to_owned()))
            .unwrap();
        assert_eq!(files, ["0000000000000001.c", "0000000000000002.o"]);
    }

    #[test]
    fn record_pattern_rechecks_each_name_and_rebuilds_aliases_in_wire_order() {
        let one = "0000000000000001.one";
        let alias = "0000000000000001.two";
        let two = "0000000000000002.two";
        let row = |second: &str| {
            format!(
                r#"{{"data":["{one}",{{"x":[true,null,"{second}"]}}],"extra":"{one}","service":null}}"#
            )
        };
        for (first, next, expected) in [(alias, two, vec![one, two]), (two, alias, vec![one])] {
            let mut pattern = RecordPatterns::default();
            pattern.validate(row(first).as_bytes(), |_| {}).unwrap();
            let wire = row(next);
            assert!(pattern.matching(wire.as_bytes()).is_some());
            for split in 0..=wire.len() {
                let mut input = window(format!("{wire},").as_bytes(), split);
                let mut files = Vec::new();
                input
                    .value(|bytes| {
                        let len = pattern.validate(bytes, |file| files.push(file.to_owned()))?;
                        Ok(((), len))
                    })
                    .unwrap();
                input.eat(b",").unwrap();
                assert_eq!(files, expected);
            }
        }
    }

    #[test]
    fn record_pattern_never_accepts_a_changed_envelope_or_an_unsafe_alias() {
        let wire = r#"{"data":["0123456789abcdef.a","0123456789abcdef.b"],"service":null}"#;
        let mut pattern = RecordPatterns::default();
        pattern.validate(wire.as_bytes(), |_| {}).unwrap();
        for bad in [
            wire.replace(".b", "./"),
            wire.replace(".b", ".\""),
            wire.replace(".b", ".\\"),
            wire.replace("null", "true"),
            wire.replace("data", "dAta"),
            wire.replace(",\"service\"", ", \"service\""),
        ] {
            assert!(
                pattern
                    .validate(bad.as_bytes(), |_| panic!("partial match"))
                    .is_err(),
                "{bad}"
            );
        }
        // A numeric leaf after a file cannot silently disappear on replay.
        let mixed = br#"{"data":["0123456789abcdef.a",1]}"#;
        for _ in 0..2 {
            let mut files = Vec::new();
            pattern
                .validate(mixed, |file| files.push(file.to_owned()))
                .unwrap();
            assert_eq!(files, ["0000000000000001.art", "0123456789abcdef.a"]);
        }
    }

    #[test]
    fn streamed_and_targeted_indexes_require_the_same_canonical_coverage() {
        let closure = Closure::from([("demo".into(), ["B".into()].into())]);
        let check = |index: &str, valid| {
            let text =
                format!(r#"{{"index":{index},"records":{{"0123456789abcdef":{{"data":null}}}}}}"#);
            for (keep, targets) in [
                (true, None),
                (false, Some(&closure)),
                (true, Some(&closure)),
            ] {
                let mut input = window(text.as_bytes(), text.len() / 2);
                let batch = Names::new().package("demo", &mut input, keep, targets, None);
                assert_eq!(batch.is_ok(), valid, "{index}");
                if valid {
                    assert_eq!(batch.unwrap().len(), usize::from(keep));
                }
            }
        };
        // Two module names (one escaped) may require the same record.
        check(
            r#"{"modules":{"A\n":"0123456789abcdef","B":"0123456789abcdef"}}"#,
            true,
        );
        for bad in [
            r#"{"modules":{"B":"0123456789abcdef","B":"0123456789abcdef"}}"#,
            r#"{"modules":{"B":"0123456789abcdef","A":"0123456789abcdef"}}"#,
            r#"{"modules":{"B":"\u0030123456789abcdef"}}"#,
            r#"{"modules":{"B":"0123456789abcde"}}"#,
            r#"{"modules":{"B":"0123456789abcdee"}}"#,
            r#"{"modules":{},"extra":{}}"#,
        ] {
            check(bad, false);
        }
    }

    #[test]
    fn targeted_stream_matches_index_lookups_for_aliases_and_facets() {
        use crate::modules::Index;
        use serde_json::json;

        // Aliases before and after matching names must not erase selection.
        let modules = [
            ("A", 1),
            ("Demo", 1),
            ("Demo.Nested", 2),
            ("Demo:", 3),
            ("Demo:c.o:export", 4),
            ("DemoX", 5),
            ("Z", 4),
            ("λ\n:ir", 6),
        ];
        let index = Index {
            modules: modules
                .into_iter()
                .map(|(m, k)| (m.into(), format!("{k:016x}")))
                .collect(),
        };
        // Include an unindexed output, selected only on a full restore.
        let records = (0..=6)
            .map(|k| (format!("{k:016x}"), json!({"data":null})))
            .collect::<BTreeMap<_, _>>();
        let bytes = encode(&json!({"index":index,"records":records})).unwrap();
        for target in ["Demo", "Demo:c.o", "Demo.Nested", "λ\n", "Absent"] {
            let closure = Closure::from([("demo".into(), [target.into()].into())]);
            let expected = index.inputs(target).collect::<Vec<_>>();
            let mut input = window(&bytes, bytes.len() / 3);
            let batch = Names::new()
                .package("demo", &mut input, true, Some(&closure), None)
                .unwrap();
            assert!(
                batch.iter().map(|(key, _)| key.as_str()).eq(records
                    .keys()
                    .filter(|key| expected.contains(key))
                    .map(String::as_str))
            );
        }
    }

    #[test]
    fn unindexed_hints_keep_keys_and_check_shared_and_discarded_files() {
        use super::super::BuildSnapshot;
        use serde_json::json;

        let cache = tempfile::tempdir().unwrap();
        let cache = cache.path().canonicalize().unwrap();
        let dir = cache.join("outputs/demo");
        fs::create_dir_all(&dir).unwrap();
        let key = |i: usize| format!("{i:016x}");
        let path = |i| dir.join(format!("{}.json", key(i)));
        let mut records = BTreeMap::new();
        for i in 0..=LIST_THRESHOLD {
            let data = match i {
                0 => json!([0, 1]),
                1 => json!(1),
                LIST_THRESHOLD => json!(2),
                _ => json!(null),
            };
            records.insert(key(i), json!({"data": data}));
        }
        // One indexed record interleaved with a full batch of unindexed
        // records. Only the first and last unindexed records are local.
        fs::write(path(0), b"local").unwrap();
        fs::write(path(LIST_THRESHOLD), b"local").unwrap();
        let cid = Sha256::of(b"x").to_string();
        let mut root = json!({
            "format": VERSION, "scope": "a/b", "workspace": "o/r",
            "packages": {"demo": {"index": {"modules": {"Demo": key(2)}}, "records": records}},
            "artifacts": {}
        });
        for i in 0..3 {
            root["artifacts"][format!("{}.art", key(i))] = json!({"cid": cid, "bytes": 2000000});
        }
        let mut root = BuildSnapshot::deserialize(root).unwrap();
        fn read<'a>(
            root: &BuildSnapshot,
            targets: Option<&Closure>,
            cache: &Path,
            storage: &'a mut Vec<String>,
        ) -> Result<Selection<&'a str>> {
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(&encode(root).unwrap()).unwrap();
            let package = Package {
                name: "demo".into(),
                dir: Default::default(),
                source: crate::project::Source::Repository,
            };
            super::read(
                &mut Window::new(SpooledData::OnDisk(file)),
                "a/b",
                "o/r",
                &[package],
                targets,
                Some(cache),
                storage,
            )
        }
        let mut storage = Vec::new();
        let warm = read(&root, None, &cache, &mut storage).unwrap();
        let rows = &warm.records["demo"];
        assert_eq!(rows.len(), LIST_THRESHOLD + 1);
        for (i, (input, record)) in rows.iter().enumerate() {
            assert_eq!(input.as_str(), key(i));
            assert_eq!(record.is_none(), i == 0 || i == LIST_THRESHOLD);
        }
        assert_eq!(warm.artifacts.entries().len(), 1);
        assert!(warm.artifacts.get("0000000000000001.art").is_some());
        let closure = Closure::from([("demo".into(), ["Demo".into()].into())]);
        let targeted = read(&root, Some(&closure), &cache, &mut storage).unwrap();
        assert_eq!(targeted.records["demo"].len(), 1);
        assert_eq!(targeted.records["demo"][0].0.as_str(), key(2));
        assert!(targeted.artifacts.entries().is_empty());
        #[cfg(unix)]
        {
            fs::remove_file(path(0)).unwrap();
            std::os::unix::fs::symlink("gone", path(0)).unwrap();
            let replay = read(&root, None, &cache, &mut storage).unwrap();
            assert!(replay.records["demo"].iter().all(|(_, r)| r.is_some()));
            assert_eq!(replay.artifacts.entries().len(), 3);
        }
        root.artifacts.0[2].1.cid = "bad".into();
        assert!(read(&root, None, &cache, &mut storage).is_err());
        assert!(read(&root, Some(&closure), &cache, &mut storage).is_err());
    }

    fn collected(names: Names) -> Vec<(String, bool)> {
        let mut result = Vec::new();
        names
            .visit(|name, keep| {
                result.push((name.to_owned(), keep));
                Ok(())
            })
            .unwrap();
        result
    }

    #[test]
    fn deferred_misses_recover_exact_bodies_across_windows_and_resume_at_next_package() {
        use serde_json::json;
        let cache = tempfile::tempdir().unwrap();
        let cache = cache.path().canonicalize().unwrap();
        let dir = cache.join("outputs/demo");
        fs::create_dir_all(&dir).unwrap();
        let mut records = BTreeMap::new();
        for i in 0..=LIST_THRESHOLD {
            let key = format!("{i:016x}");
            let record = match i {
                0 => json!({"data":[1,"0000000000000001.alias"],"message":"x".repeat(1 << 20)}),
                2 => json!({"data": "0000000000000002.olean"}),
                _ => {
                    fs::write(dir.join(format!("{key}.json")), b"local").unwrap();
                    if i == LIST_THRESHOLD {
                        json!({"data":[1,3],"message":"y".repeat(1 << 21)})
                    } else {
                        json!({"data":null})
                    }
                }
            };
            records.insert(key, record);
        }
        let mut bytes = encode(&json!({"index":{"modules":{}},"records":records})).unwrap();
        bytes.extend_from_slice(br#","next":"#);
        for split in [0, bytes.len()] {
            let mut input = window(&bytes, split);
            let mut names = Names::new();
            let batch = names
                .package("demo", &mut input, true, None, Some(&cache))
                .unwrap();
            input.eat(br#","next":"#).unwrap();
            assert_eq!(batch.len(), records.len());
            for (i, (key, body)) in batch.iter().enumerate() {
                assert_eq!(key.as_str(), format!("{i:016x}"));
                if matches!(i, 0 | 2) {
                    assert_eq!(
                        input.bytes(body.unwrap()).unwrap(),
                        encode(&records[key.as_str()]).unwrap()
                    );
                } else {
                    assert!(body.is_none());
                }
            }
            assert_eq!(
                collected(names),
                [
                    ("0000000000000001.art".into(), true),
                    ("0000000000000002.olean".into(), true),
                    ("0000000000000003.art".into(), false),
                ]
            );
        }
    }

    #[test]
    fn replay_spans_survive_refills_and_fail_on_a_short_spool() {
        use serde_json::json;
        let rows = BTreeMap::from([
            ("0000000000000001", json!({"data": 1, "log": "λ\n"})),
            (
                "0000000000000002",
                json!({"data": null, "log": "x".repeat(2 << 20)}),
            ),
            (
                "0000000000000003",
                json!({"data": "0000000000000003.olean"}),
            ),
        ]);
        let wire = encode(&json!({"index":{"modules":{}},"records":rows})).unwrap();
        let mut input = window(&wire, 0);
        let batch = Names::new()
            .package("demo", &mut input, true, None, None)
            .unwrap();
        assert_eq!(batch.len(), rows.len());
        // Planning and installation may skip different records.
        for i in [0, 1, 2, 0, 2, 1, 2] {
            let (key, span) = batch[i];
            let bytes = input.bytes(span.unwrap()).unwrap();
            assert_eq!(bytes, encode(&rows[key.as_str()]).unwrap());
        }
        let first = batch[0].1.unwrap();
        input
            .file
            .as_ref()
            .unwrap()
            .set_len(first.pos + first.len.get() as u64 - 1)
            .unwrap();
        assert!(input.bytes(first).is_err());
    }

    #[test]
    fn prefix_buckets_preserve_full_names_and_merge_shared_references() {
        let mut names = Names::new();
        let mut expected = BTreeMap::<_, bool>::new();
        for prefix in (0..=u8::MAX).rev() {
            for (suffix, keep) in [(".z", false), (".a", true), ("", false), (".a", false)] {
                let key = format!("{prefix:02x}00000000000000{suffix}");
                names.push(&key, keep);
                *expected.entry(key).or_default() |= keep;
            }
        }
        assert_eq!(collected(names), expected.into_iter().collect::<Vec<_>>());
    }

    #[test]
    fn repeated_compaction_preserves_selection_even_before_late_literals() {
        for literals in [false, true] {
            let mut names = Names::new();
            let mut expected = BTreeMap::<_, bool>::new();
            // One bucket, many repeats, reverse suffix order, and a mix
            // of early, late and never selected names for the same hash.
            for i in 0..4096 {
                let hash = u64::MAX - (i % 7);
                for (suffix, keep) in [(".z", i < 7), (".a", i >= 4089), ("", false)] {
                    let key = format!("{hash:016x}{suffix}");
                    names.push(&key, keep);
                    *expected.entry(key).or_default() |= keep;
                }
            }
            assert!(names.buckets[255].keys.len() <= 128);
            if literals {
                for i in (0..32).rev() {
                    let key = format!("ffffffffffffffff.a{i}");
                    names.push(&key, false);
                    names.push(&key, true);
                    expected.insert(key, true);
                }
            }
            assert_eq!(collected(names), expected.into_iter().collect::<Vec<_>>());
        }
    }

    #[test]
    fn literal_suffixes_interleave_with_interned_names_and_keep_exact_coverage() {
        let mut names = Names::new();
        let mut expected = BTreeMap::new();
        // Fill the dictionary in reverse order, then mix in literal suffixes
        // including the empty suffix and extensions of earlier ones.
        let suffixes = (0..LITERAL).rev().map(|i| format!(".x{i}")).chain([
            ".x1.more".into(),
            ".x".into(),
            "".into(),
            ".x1".into(),
            "".into(),
        ]);
        for suffix in suffixes {
            for hash in [u64::MAX, 1 << 56, (1 << 56) - 1, 0, 1] {
                let key = format!("{hash:016x}{suffix}");
                let keep = hash != 0 && suffix != ".x";
                names.push(&key, false);
                names.push(&key, keep);
                names.push(&key, false);
                expected.insert(key, keep);
            }
        }
        assert_eq!(collected(names), expected.into_iter().collect::<Vec<_>>());
    }

    #[test]
    fn all_skipped_still_checks_artifact_values_and_coverage() {
        let key = "0123456789abcdef.art";
        let cid = Sha256::of(b"a").to_string();
        let wire = format!(r#","artifacts":{{"{key}":{{"cid":"{cid}","bytes":1}}}}"#);
        let read = |text: &str| {
            let mut names = Names::new();
            names.push(key, false);
            names.artifacts(&mut window(text.as_bytes(), text.len() / 2))
        };
        let table = read(&wire).unwrap();
        assert!(table.files.is_empty() && table.ranges.is_empty());
        assert!(table.chunks.is_empty());
        assert!(read(&wire.replace(&cid, &cid.to_uppercase())).is_err());
        assert!(read(&wire.replace(":1}", ":01}")).is_err());
        assert!(read(&wire.replace(key, "0123456789abcdef.alt")).is_err());
    }

    #[test]
    fn pack_members_survive_bucket_changes_and_scratch_reuse() {
        let mib = 1 << 20;
        // Discard the first group. The second spans buckets, with an
        // oversized selection between two differently sized skipped names.
        // The final group has just one selection, so discard its other row.
        let rows = [
            (false, mib),
            (false, 1),
            (true, mib / 2),
            (true, u64::MAX),
            (false, 2),
            (true, mib / 2 - 3),
            (false, 3),
            (true, 4),
        ];
        let mut names = Names::new();
        let mut artifacts = BTreeMap::new();
        for (i, (keep, bytes)) in rows.into_iter().enumerate() {
            let key = format!("{i:02x}00000000000000.{}", "a".repeat(i + 1));
            names.push(&key, keep);
            artifacts.insert(
                key,
                Artifact {
                    cid: Sha256::of(&[i as u8]).to_string(),
                    bytes,
                },
            );
        }
        let mut wire = br#","artifacts":"#.to_vec();
        wire.extend(encode(&artifacts).unwrap());
        let mut input = window(&wire, wire.len() / 2);
        let table = names.artifacts(&mut input).unwrap();
        assert_eq!(table.ranges.len(), 1);
        assert_eq!(table.ranges[0], 0..5);
        let expected = artifacts
            .iter()
            .enumerate()
            .filter(|(i, _)| !matches!(i, 0 | 6))
            .map(|(_, entry)| entry)
            .collect::<BTreeMap<_, _>>();
        assert_eq!(
            encode(&bindings(&table.chunks, table.files)).unwrap(),
            encode(&expected).unwrap()
        );
    }

    #[test]
    fn retained_bindings_cross_chunks_without_changing_pack_order() {
        let mut names = Names::new();
        let mut expected = BTreeMap::new();
        // An exact fit, a skipped pack member, and a name larger than a
        // whole chunk. The skipped member is copied last but sorts second.
        for (i, len) in [65536 - CID_LEN, 19, 70000, 22].into_iter().enumerate() {
            let key = format!("{i:016x}.{}", "x".repeat(len - 17));
            names.push(&key, i != 1);
            expected.insert(
                key,
                Artifact {
                    cid: Sha256::of(&[i as u8]).to_string(),
                    bytes: i as u64 + 1,
                },
            );
        }
        let mut wire = br#","artifacts":"#.to_vec();
        wire.extend(encode(&expected).unwrap());
        let table = names.artifacts(&mut window(&wire, 65536)).unwrap();
        assert!(table.chunks.len() >= 3);
        assert_eq!(table.ranges.len(), 1);
        assert_eq!(table.ranges[0], 0..4);
        assert_eq!(
            encode(&bindings(&table.chunks, table.files)).unwrap(),
            encode(&expected).unwrap()
        );
    }

    #[test]
    fn artifact_survives_every_window_split_and_stops_at_the_brace() {
        for bytes in [0, 1, 10, 1 << 53, u64::MAX] {
            let artifact = Artifact {
                cid: Sha256::of(b"blob").to_string(),
                bytes,
            };
            let mut row = encode(&artifact).unwrap();
            row.push(b',');
            for split in 0..row.len() {
                let mut input = window(&row, split);
                assert_eq!(
                    encode(&input.artifact().unwrap()).unwrap(),
                    &row[..row.len() - 1]
                );
                input.eat(b",").unwrap();
            }
            for end in 0..row.len() - 1 {
                assert!(window(&row[..end], end).artifact().is_err());
            }
        }
    }

    #[test]
    fn artifact_rejects_noncanonical_fields_even_across_refills() {
        let cid = Sha256::of(b"blob").to_string();
        let row = |suffix: &str| format!(r#"{{"cid":"{cid}","bytes":{suffix}}}"#);
        let reject = |s: &str| {
            for split in 0..=s.len() {
                assert!(window(s.as_bytes(), split).artifact().is_err(), "{s}");
            }
        };
        for bad in [
            "",
            "-0",
            "+1",
            "01",
            "00",
            "0x10",
            "１",
            "1\0",
            "1.0",
            "1e0",
            " 1",
            "1 ",
            "18446744073709551616",
            "100000000000000000000",
            r#"1,"bytes":1"#,
            r#"1,"extra":null"#,
        ] {
            reject(&row(bad));
        }
        reject(&row("0").replace(&cid, &cid.to_uppercase()));
        reject(&row("0").replace(&cid, &cid[1..]));
        reject(&row("0").replace(&cid, &format!(r#"\u0062{}"#, &cid[1..])));
        reject(&format!(r#"{{"bytes":0,"cid":"{cid}"}}"#));
    }
}
