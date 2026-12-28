//! Read a spilled v1 root one row at a time. Only the selected records and
//! their original pack groups need to survive validation. No cache I/O here.

use std::{
    collections::{BTreeMap, HashSet},
    fs::File,
    io::{Read, Seek},
};

use covalence_lib_serde::{Deserialize, Serialize};

use super::{
    Artifact, Closure, FlatMap, Record, Selection, VERSION, check_encoding, packs::Size, targets,
};
use crate::{
    error::{Error, IoResult, Result, encode, invalid},
    mapping, modules,
    project::Package,
};

// Match fixed v1 punctuation exactly. Let serde_json consume each variable
// field (including arbitrary nested records), comparing its canonical bytes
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
) -> Result<Selection<'static, String>> {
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
    // Validated file names are ASCII without NUL. Borrow the coverage index
    // from a single arena rather than allocating a String per reference.
    let mut names = Names::default();
    let count = input.rows(|name, input| {
        let keep = wanted.iter().any(|pkg| pkg.name == name);
        let records = names.package(name, input, keep, closure)?;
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
    Ok(Selection {
        scope: scope.into(),
        records: packages,
        artifacts: FlatMap(table.files.into_boxed_slice()),
        pack_ranges: table.ranges,
    })
}

#[derive(Default)]
struct Names {
    all: String,
    selected: HashSet<String>,
}

impl Names {
    fn package(
        &mut self,
        name: &str,
        input: &mut Window,
        keep: bool,
        closure: Option<&Closure>,
    ) -> Result<BTreeMap<String, Record<'static>>> {
        mapping::segment_path(name)?;
        if name.contains('/') {
            return Err(invalid("invalid snapshot package"));
        }
        input.eat(br#"{"index":"#)?;
        let index = input.value(|b| canonical::<modules::Index>(b))?;
        let mut required = index
            .modules
            .values()
            .map(String::as_str)
            .collect::<HashSet<_>>();
        let targets = targets(&index, closure, name);
        input.eat(br#","records":"#)?;
        let mut records = BTreeMap::new();
        let count = input.rows(|key, input| {
            if !mapping::hex(key, 16) {
                return Err(invalid("invalid snapshot input"));
            }
            required.remove(key);
            let retain = keep && targets.as_ref().is_none_or(|inputs| inputs.contains(key));
            input.value(|bytes| {
                let (record, len) = canonical::<Record>(bytes)?;
                if !record.local() || !record.within_depth() {
                    return Err(invalid("invalid snapshot record"));
                }
                for file in record.names()? {
                    self.all.push_str(&file);
                    self.all.push('\0');
                    if retain {
                        self.selected.insert(file.into_owned());
                    }
                }
                if retain {
                    records.insert(key.to_owned(), Record::from_output(record.output()?)?);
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

    fn artifacts(self, input: &mut Window) -> Result<Table> {
        // The exact expected keys are already known. Valid Lake names never
        // need escapes, so matching the sorted set also checks canonical
        // order, uniqueness and coverage in both directions.
        input.eat(br#","artifacts":{"#)?;
        let mut refs = self.all.split_terminator('\0').collect::<Vec<_>>();
        refs.sort_unstable();
        refs.dedup();
        let mut table = Table::default();
        let mut size = Size::default();
        for (i, key) in refs.into_iter().enumerate() {
            if key.ends_with(".ltar") {
                return Err(invalid("unexpected archive in snapshot"));
            }
            if i != 0 {
                input.eat(b",")?;
            }
            input.eat(b"\"")?;
            input.eat(key.as_bytes())?;
            input.eat(b"\":")?;
            let artifact = input.value(|b| canonical::<Artifact>(b))?;
            artifact.id()?;
            let keep = self.selected.contains(key);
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
            table.pending.push((key.to_owned(), artifact, keep));
        }
        table.finish(size.bytes);
        input.eat(b"}")?;
        Ok(table)
    }
}

// Missing files can only be a subset of selected files. A pack that
// cannot pay off even for the whole selection never needs its other rows.
#[derive(Default)]
struct Table {
    files: Vec<(String, Artifact)>,
    ranges: Vec<std::ops::Range<usize>>,
    pending: Vec<(String, Artifact, bool)>,
    selected: Size,
}

impl Table {
    fn finish(&mut self, total: u64) {
        let pack = self.selected.worthwhile(total);
        let start = self.files.len();
        for (key, artifact, keep) in self.pending.drain(..) {
            if pack || keep {
                self.files.push((key, artifact));
            }
        }
        if pack {
            self.ranges.push(start..self.files.len());
        }
        self.selected = Size::default();
    }
}
