//! Read a spilled v1 root one row at a time. Only the selected records and
//! their original pack groups need to survive validation.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File},
    io::{Read, Seek},
    path::Path,
};

use covalence_lib_serde::{Deserialize, Serialize};

use super::{
    Artifact, Batch, Closure, FlatMap, Record, Selection, VERSION, check_encoding, packs::Size,
    targets,
};
use crate::{
    error::{Error, IoResult, Result, encode, invalid},
    mapping, modules,
    project::Package,
};

// Match fixed v1 punctuation exactly. Let serde_json consume arbitrary
// values (including nested records), comparing their canonical bytes
// before advancing. A field straddling a window grows it geometrically.
struct Window {
    file: File,
    buf: Vec<u8>,
    start: usize,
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

impl Window {
    fn fill(&mut self, min: usize) -> Result<()> {
        let remain = self.buf.len() - self.start;
        if remain >= min {
            return Ok(());
        }
        self.buf.copy_within(self.start.., 0);
        self.buf.truncate(remain);
        self.start = 0;
        let len = remain.max(256 * 1024).max(min - remain);
        self.file
            .by_ref()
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
    fn artifact(&mut self) -> Result<Artifact<Box<str>>> {
        // Multibase prefix and 36 bytes (four header bytes + digest) in base32.
        const CID_LEN: usize = 59;
        self.eat(br#"{"cid":""#)?;
        self.fill(CID_LEN)?;
        let cid = str::from_utf8(&self.buf[self.start..self.start + CID_LEN])
            .map_err(|_| invalid("invalid snapshot artifact CID"))?;
        let cid = Box::from(cid);
        self.start += CID_LEN;
        self.eat(br#"","bytes":"#)?;
        let bytes = self.byte_count()?;
        let artifact = Artifact { cid, bytes };
        artifact.id()?;
        Ok(artifact)
    }

    // Unlike an object, a number may look complete at a window boundary.
    // Require a following byte before accepting the canonical u64.
    fn byte_count(&mut self) -> Result<u64> {
        self.fill(1)?;
        loop {
            let tail = &self.buf[self.start..];
            let (count, len) = canonical::<u64>(tail)?;
            if len < tail.len() {
                self.start += len;
                self.eat(b"}")?;
                return Ok(count);
            }
            self.fill(len + 1)?;
        }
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
        let mut previous = None;
        let mut count = 0;
        loop {
            self.fill(1)?;
            if self.buf[self.start] == b'}' {
                self.start += 1;
                return Ok(count);
            }
            if previous.is_some() {
                self.eat(b",")?;
            }
            let key = self.value(|bytes| canonical::<String>(bytes))?;
            if previous.as_ref().is_some_and(|last| last >= &key) {
                return Err(invalid("unordered snapshot keys"));
            }
            self.eat(b":")?;
            visit(&key, self)?;
            previous = Some(key);
            count += 1;
        }
    }
}

pub(super) fn read(
    mut file: File,
    scope: &str,
    workspace: &str,
    wanted: &[Package],
    closure: Option<&Closure>,
    cache: Option<&Path>,
) -> Result<Selection<'static, Box<str>>> {
    file.rewind().operation("rewind snapshot")?;
    let mut input = Window {
        file,
        buf: Vec::new(),
        start: 0,
    };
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
    let table = names.artifacts(&mut input)?;
    input.eat(b"}")?;
    if input.start != input.buf.len()
        || input.file.read(&mut [0]).operation("check snapshot end")? != 0
    {
        return Err(invalid("incomplete or trailing snapshot data"));
    }
    let selection = Selection {
        scope: scope.into(),
        records: packages,
        artifacts: FlatMap(table.files.into_boxed_slice()),
        pack_ranges: table.ranges,
    };
    // A listing is only a hint. Confirm hits after full validation. If a
    // file vanished, replay this same verified spill once without hints,
    // before any cache mutation or transfer planning.
    if let Some(cache) = cache
        && selection
            .records
            .iter()
            .any(|(name, batch)| !confirmed(cache, name, batch))
    {
        drop(selection);
        drop(names);
        return read(input.file, scope, workspace, wanted, closure, None);
    }
    Ok(selection)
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
    dir.canonicalize().is_ok_and(|p| p == dir)
        && hits.all(|(key, _)| dir.join(format!("{key}.json")).exists())
}

// Each indexed input must match a checked 16-digit record key below.
fn input_key(key: &str) -> Result<[u8; 16]> {
    key.as_bytes()
        .try_into()
        .map_err(|_| invalid("invalid snapshot module input"))
}

// Reuse the module index coverage check. Bound work on unrelated builds;
// unindexed inputs and incomplete listings use normal installation.
fn mark_listed(cache: &Path, package: &str, required: &mut HashMap<[u8; 16], bool>, limit: usize) {
    let dir = cache.join("outputs").join(package);
    if dir.canonicalize().is_ok_and(|p| p == dir)
        && let Ok(entries) = fs::read_dir(dir)
    {
        for entry in entries.take(limit) {
            let Ok(entry) = entry else { break };
            if let Some(name) = entry.file_name().to_str()
                && let Some(key) = name.strip_suffix(".json")
                && let Some(hit) = required.get_mut(key.as_bytes())
            {
                *hit = true;
            }
        }
    }
}

#[derive(Default)]
struct Bucket {
    selected: String,
    skipped: String,
}

impl Bucket {
    // Merge the two sorted sets in wire order. A shared name consumes one
    // artifact row, and is needed if any selected record references it.
    fn entries(&self) -> impl Iterator<Item = (&str, bool)> {
        fn sorted(names: &str) -> Vec<&str> {
            let mut keys = names.split_terminator('\0').collect::<Vec<_>>();
            keys.sort_unstable();
            keys.dedup();
            keys
        }
        let mut selected = sorted(&self.selected).into_iter().peekable();
        let mut skipped = sorted(&self.skipped).into_iter().peekable();
        std::iter::from_fn(move || {
            let key = *selected.peek().into_iter().chain(skipped.peek()).min()?;
            skipped.next_if_eq(&key);
            Some((key, selected.next_if_eq(&key).is_some()))
        })
    }
}

// All validated file names start with sixteen lowercase hex digits. Partition
// by the first two so bucket order is wire order. Sort only one bucket's
// references at a time, still comparing the entire name (including suffix).
struct Names(Vec<Bucket>);

impl Names {
    fn new() -> Self {
        Self((0..=u8::MAX).map(|_| Bucket::default()).collect())
    }

    fn push(&mut self, file: &str, retain: bool) {
        let prefix = u8::from_str_radix(&file[..2], 16).expect("validated Lake hash");
        let bucket = &mut self.0[usize::from(prefix)];
        let names = if retain {
            &mut bucket.selected
        } else {
            &mut bucket.skipped
        };
        names.push_str(file);
        names.push('\0');
    }

    fn entries(&self) -> impl Iterator<Item = (&str, bool)> {
        self.0.iter().flat_map(Bucket::entries)
    }

    fn package(
        &mut self,
        name: &str,
        input: &mut Window,
        keep: bool,
        closure: Option<&Closure>,
        cache: Option<&Path>,
    ) -> Result<Batch<'static>> {
        mapping::segment_path(name)?;
        if name.contains('/') {
            return Err(invalid("invalid snapshot package"));
        }
        input.eat(br#"{"index":"#)?;
        // Only a targeted package needs module-to-input lookups. Otherwise
        // check the canonical index in wire order, keeping just the distinct
        // inputs required for coverage and the optional listing hints.
        let mut required = HashMap::new();
        let index;
        let targets = if keep && closure.is_some() {
            index = input.value(|b| canonical::<modules::Index>(b))?;
            required.reserve(index.modules.len());
            for key in index.modules.values() {
                required.insert(input_key(key)?, false);
            }
            targets(&index, closure, name)
        } else {
            input.eat(br#"{"modules":"#)?;
            input.rows(|_, input| {
                let key = input.value(|b| {
                    let (key, len) = canonical::<&str>(b)?;
                    Ok((input_key(key)?, len))
                })?;
                required.insert(key, false);
                Ok(())
            })?;
            input.eat(b"}")?;
            None
        };
        input.eat(br#","records":"#)?;
        let limit = targets.as_ref().map_or(required.len(), HashSet::len);
        if keep
            && limit >= 512
            && let Some(cache) = cache
        {
            mark_listed(cache, name, &mut required, limit);
        }
        let mut records = Vec::new();
        let count = input.rows(|key, input| {
            if !mapping::hex(key, 16) {
                return Err(invalid("invalid snapshot input"));
            }
            let listed = required.remove(key.as_bytes()).unwrap_or(false);
            let selected = keep && targets.as_ref().is_none_or(|inputs| inputs.contains(key));
            let retain = selected && !listed;
            input.value(|bytes| {
                let (record, len) = canonical::<Record>(bytes)?;
                if !record.local() || !record.within_depth() {
                    return Err(invalid("invalid snapshot record"));
                }
                // Validated Lake names never contain NUL. Store each reference
                // once, without a second owned key for the selection index.
                for file in record.names()? {
                    self.push(&file, retain);
                }
                if selected {
                    records.push((
                        key.to_owned(),
                        retain.then(|| Record::spilled(&bytes[..len])),
                    ));
                }
                Ok(((), len))
            })
        })?;
        input.eat(b"}")?;
        if count == 0 || !required.is_empty() {
            return Err(invalid("invalid snapshot module index"));
        }
        Ok(records)
    }

    fn artifacts(&self, input: &mut Window) -> Result<Table<'_>> {
        // The exact expected keys are already known. Valid Lake names never
        // need escapes, so matching the sorted set also checks canonical
        // order, uniqueness and coverage in both directions.
        input.eat(br#","artifacts":{"#)?;
        let mut table = Table::default();
        let mut size = Size::default();
        for (i, (key, keep)) in self.entries().enumerate() {
            if key.ends_with(".ltar") {
                return Err(invalid("unexpected archive in snapshot"));
            }
            if i != 0 {
                input.eat(b",")?;
            }
            input.eat(b"\"")?;
            input.eat(key.as_bytes())?;
            input.eat(b"\":")?;
            let artifact = input.artifact()?;
            if Size::eligible(artifact.bytes) {
                let total = size.bytes;
                if size.push(artifact.bytes) {
                    table.finish(total);
                }
                if keep {
                    table.selected.push(artifact.bytes);
                }
            } else if !keep {
                continue;
            }
            table.pending.push((key, artifact, keep));
        }
        table.finish(size.bytes);
        input.eat(b"}")?;
        Ok(table)
    }
}

// Missing files can only be a subset of selected files. A pack that
// cannot pay off even for the whole selection never needs its other rows.
#[derive(Default)]
struct Table<'a> {
    files: Vec<(Box<str>, Artifact<Box<str>>)>,
    ranges: Vec<std::ops::Range<usize>>,
    pending: Vec<(&'a str, Artifact<Box<str>>, bool)>,
    selected: Size,
}

impl Table<'_> {
    fn finish(&mut self, total: u64) {
        let pack = self.selected.worthwhile(total);
        let start = self.files.len();
        for (key, artifact, keep) in self.pending.drain(..) {
            if pack || keep {
                self.files.push((key.into(), artifact));
            }
        }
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
        file.write_all(&row[split..]).unwrap();
        file.rewind().unwrap();
        Window {
            file,
            buf: row[..split].to_vec(),
            start: 0,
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
        assert!(
            names
                .entries()
                .eq(expected.iter().map(|(k, &v)| (k.as_str(), v)))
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
            for split in [0, s.len() - 2, s.len()] {
                assert!(window(s.as_bytes(), split).artifact().is_err(), "{s}");
            }
        };
        for bad in [
            "",
            "-0",
            "+1",
            "01",
            "1.0",
            "1e0",
            " 1",
            "1 ",
            "18446744073709551616",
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
