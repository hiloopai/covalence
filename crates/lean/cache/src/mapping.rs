use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashSet},
    fs::File,
    io::{BufRead, BufReader, BufWriter, Write},
    ops::Range,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};

use serde_json::Value;

use crate::{
    error::{IoResult, Result, invalid, json},
    storage,
};

pub(crate) fn hex(value: &str, length: usize) -> bool {
    // Check the fixed-width hash without branching on each digit.
    value.len() == length
        && value.bytes().fold(true, |valid, b| {
            valid & (b.is_ascii_digit() | (b'a'..=b'f').contains(&b))
        })
}

/// Whether `name` is a Lake artifact file name: 16 hex digits, optionally
/// followed by `.` and an extension of path-safe characters.
pub(crate) fn artifact_name(name: &str) -> bool {
    let Some((hash, suffix)) = name.split_at_checked(16) else {
        return false;
    };
    if suffix.is_empty() {
        return hex(hash, 16);
    }
    hex(hash, 16)
        && suffix.starts_with('.')
        && !suffix.ends_with('.')
        && suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

pub(crate) fn segment_path(value: &str) -> Result<()> {
    if value.split('/').any(|s| {
        s.is_empty()
            || s == "."
            || s == ".."
            || !s
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    }) {
        return Err(invalid(
            "cache names must contain nonempty ASCII path segments",
        ));
    }
    Ok(())
}

/// The first valid file name per hash, ordered by hash for Lake mappings.
#[derive(Default)]
pub(crate) struct Names<'a> {
    // A typical module has seven borrowed names. Keep that short sorted
    // list inline. Numeric or larger descriptors spill into one vector.
    files: [&'a str; 8],
    len: usize,
    wide: Vec<Cow<'a, str>>,
}

fn hash(name: &str) -> &[u8; 16] {
    name.as_bytes().first_chunk().expect("validated Lake hash")
}

impl<'a> Names<'a> {
    /// Record a numeric hash under its default `.art` name.
    pub(crate) fn number(&mut self, n: &serde_json::Number) -> Result<()> {
        let hash = n
            .as_u64()
            .ok_or_else(|| invalid("artifact hash is not a UInt64"))?;
        self.spill(Cow::Owned(format!("{hash:016x}.art")));
        Ok(())
    }

    /// Check the entire name, even when its hash has appeared already.
    pub(crate) fn file(&mut self, name: &'a str) -> Result<()> {
        if !artifact_name(name) {
            return Err(invalid("invalid artifact filename"));
        }
        if self.wide.is_empty() && self.len < self.files.len() {
            let key = hash(name);
            if let Err(pos) = self.files[..self.len].binary_search_by_key(&key, |file| hash(file)) {
                self.files.copy_within(pos..self.len, pos + 1);
                self.files[pos] = name;
                self.len += 1;
            }
        } else {
            self.spill(Cow::Borrowed(name));
        }
        Ok(())
    }

    fn spill(&mut self, name: Cow<'a, str>) {
        if self.len != 0 {
            self.wide.reserve(self.len * 2);
            self.wide
                .extend(self.files[..self.len].iter().copied().map(Cow::Borrowed));
            self.len = 0;
        } else if self.wide.len() >= 64 && self.wide.len() == self.wide.capacity() {
            // Bound storage by distinct hashes, not repeated aliases. Leave
            // room for at least as many new names as survived this pass.
            self.compact();
            self.wide.reserve(self.wide.len());
        }
        self.wide.push(name);
    }

    // Stable order keeps the first alias even across compactions: earlier
    // bindings always precede newly appended names with the same hash.
    fn compact(&mut self) {
        self.wide.sort_by(|a, b| hash(a).cmp(hash(b)));
        self.wide.dedup_by(|a, b| hash(a) == hash(b));
    }

    /// Yield each retained name in hash order.
    pub(crate) fn into_files(mut self) -> impl Iterator<Item = Cow<'a, str>> {
        if !self.wide.is_empty() {
            self.compact();
        }
        self.files
            .into_iter()
            .take(self.len)
            .map(Cow::Borrowed)
            .chain(self.wide)
    }

    fn from_output(value: &'a Value) -> Result<Self> {
        let mut names = Self::default();
        names.collect(value)?;
        Ok(names)
    }

    fn into_owned(self) -> Vec<String> {
        self.into_files().map(Cow::into_owned).collect()
    }

    fn collect(&mut self, value: &'a Value) -> Result<()> {
        match value {
            Value::Null | Value::Bool(_) => Ok(()),
            Value::Number(n) => self.number(n),
            Value::String(s) => self.file(s),
            Value::Array(values) => values.iter().try_for_each(|v| self.collect(v)),
            Value::Object(values) => values.values().try_for_each(|v| self.collect(v)),
        }
    }
}

/// The artifact file names an output descriptor names.
pub(crate) fn names(output: &Value) -> Result<Vec<String>> {
    Ok(Names::from_output(output)?.into_owned())
}

/// The schema of the Lake mapping files this tool reads and writes.
pub(crate) const SCHEMA: &str = "2026-03-17";

enum Descriptor<'a> {
    Compact(&'a str),
    Parsed(&'a Value),
}

impl Descriptor<'_> {
    fn encode(self) -> Result<String> {
        match self {
            Self::Compact(text) => Ok(text.to_owned()),
            Self::Parsed(output) => {
                serde_json::to_string(output).map_err(|source| crate::error::Error::Json {
                    operation: "write Lake output descriptor".into(),
                    source,
                })
            }
        }
    }
}

// Match only the exact compact spelling of a single artifact or a module
// with three olean files. The literals fix every byte except the input hash
// and artifact names. Neither can contain quotes, escapes or JSON syntax.
// In particular the keys are already in Value's sorted order, so the text
// can be copied verbatim and the first alias of each hash wins as usual.
// Defer all other shapes and all diagnostics to the general decoder.
fn compact(line: &str) -> Option<(&str, &str, Names<'_>)> {
    let (input, output) = line
        .strip_prefix("[\"")?
        .strip_suffix(']')?
        .split_once(',')?;
    let input = input.strip_suffix('"')?;
    if !hex(input, 16) {
        return None;
    }
    let mut names = Names::default();
    if let Some(quoted) = output.strip_prefix('"') {
        names.file(quoted.strip_suffix('"')?).ok()?;
    } else {
        let mut rest = output;
        for prefix in [
            r#"{"c":"#,
            r#","i":"#,
            r#","m":true,"o":["#,
            ",",
            ",",
            r#"],"r":"#,
            r#","rs":"#,
        ] {
            let (name, tail) = rest
                .strip_prefix(prefix)?
                .strip_prefix('"')?
                .split_once('"')?;
            names.file(name).ok()?;
            rest = tail;
        }
        if rest != "}" {
            return None;
        }
    }
    Some((input, output, names))
}

/// An output descriptor and its checked file names in order.
/// Mappings keep the first name per hash. Published rows keep every link.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Row {
    output: String,
    files: Files,
}

#[derive(Debug, PartialEq, Eq)]
enum Files {
    // When every name occurs verbatim, keep byte ranges into the output,
    // not seven more strings per module.
    Inline { spans: [Range<u16>; 7], len: u8 },
    Owned(Vec<String>),
}

impl Files {
    fn inline(output: &Descriptor<'_>, names: &Names<'_>) -> Option<Self> {
        let Descriptor::Compact(text) = output else {
            return None;
        };
        // Only compact outputs retain the exact bytes we checked. Parsed
        // names may be unescaped strings or generated from numbers.
        let mut spans = std::array::from_fn(|_| 0..0);
        if !names.wide.is_empty() || names.len > spans.len() || text.len() > usize::from(u16::MAX) {
            return None;
        }
        for (span, name) in spans.iter_mut().zip(&names.files[..names.len]) {
            let range = text.substr_range(name)?;
            *span = range.start as u16..range.end as u16;
        }
        Some(Self::Inline {
            spans,
            len: names.len as u8,
        })
    }
}

impl Row {
    fn new(output: Descriptor<'_>, names: Names<'_>) -> Result<Self> {
        let files =
            Files::inline(&output, &names).unwrap_or_else(|| Files::Owned(names.into_owned()));
        Ok(Self {
            output: output.encode()?,
            files,
        })
    }

    /// Pair an opaque published descriptor with its checked links. Reuse
    /// matching bytes only as storage: never infer a link from the output,
    /// drop aliases or reorder the supplied names.
    pub(crate) fn with_files(output: String, names: Vec<String>) -> Self {
        let inline = || {
            let mut spans = std::array::from_fn(|_| 0..0);
            // Bound the search to seven passes over a short descriptor.
            if names.len() > spans.len() || output.len() > usize::from(u16::MAX) {
                return None;
            }
            for (span, name) in spans.iter_mut().zip(&names) {
                let start = output.find(name)?;
                *span = start as u16..(start + name.len()) as u16;
            }
            Some(Files::Inline {
                spans,
                len: names.len() as u8,
            })
        };
        let files = inline().unwrap_or(Files::Owned(names));
        Self { output, files }
    }

    pub(crate) fn files(&self) -> impl Iterator<Item = &str> {
        let (spans, owned): (&[Range<u16>], &[String]) = match &self.files {
            Files::Inline { spans, len } => (&spans[..usize::from(*len)], &[]),
            Files::Owned(files) => (&[], files),
        };
        spans
            .iter()
            .map(|r| &self.output[usize::from(r.start)..usize::from(r.end)])
            .chain(owned.iter().map(String::as_str))
    }

    pub(crate) fn output(&self) -> &str {
        &self.output
    }

    #[cfg(test)]
    pub(crate) fn into_output(self) -> String {
        self.output
    }
}

/// The descriptor and artifact names of each input in a checked mapping.
pub(crate) fn rows(mapping: &Path) -> Result<BTreeMap<String, Row>> {
    read(mapping, Row::new)
}

/// Keep linkless rows and rows with at least one possible local artifact.
/// Even an incomplete row can name a file that publication must verify.
pub(crate) fn snapshot_rows(
    mapping: &Path,
    prefixes: &HashSet<[u8; 16]>,
) -> Result<BTreeMap<String, Row>> {
    let mut inputs = HashSet::new();
    let mut rows = BTreeMap::new();
    read_into(
        mapping,
        |output, names| {
            // Test borrowed names before copying the descriptor or sorting
            // the spill buffer. Aliases all have the same prefix.
            let absent = |name: &str| !prefixes.contains(hash(name));
            if (names.len != 0 || !names.wide.is_empty())
                && names.files[..names.len].iter().all(|name| absent(name))
                && names.wide.iter().all(|name| absent(name))
            {
                return Ok(None);
            }
            Row::new(output, names).map(Some)
        },
        |input, row| {
            // Reject duplicates across both retained and discarded rows.
            if !inputs.insert(hash_value(&input)) {
                return false;
            }
            if let Some(row) = row {
                rows.insert(input.into_owned(), row);
            }
            true
        },
    )?;
    Ok(rows)
}

/// Checked output descriptors by input hash, without retaining artifact lists.
pub(crate) fn outputs(mapping: &Path) -> Result<BTreeMap<String, String>> {
    read(mapping, |output, _| output.encode())
}

/// Decode a validated 16-digit lowercase Lake hash.
pub(crate) fn hash_value(input: &str) -> u64 {
    u64::from_str_radix(input, 16).expect("validated Lake hash")
}

/// Visit checked names in file order, keeping the first alias per hash
/// within each row. Discard the visitor's work if any row fails validation.
/// Return the unique input hashes only after checking the whole file.
pub(crate) fn visit_artifacts(mapping: &Path, mut visit: impl FnMut(&str)) -> Result<HashSet<u64>> {
    let mut inputs = HashSet::new();
    read_into(
        mapping,
        |_, names| {
            for name in names.into_files() {
                visit(&name);
            }
            Ok(())
        },
        |input, ()| inputs.insert(hash_value(&input)),
    )?;
    Ok(inputs)
}

/// The input hashes of a fully checked mapping.
pub(crate) fn inputs(mapping: &Path) -> Result<BTreeSet<String>> {
    Ok(read(mapping, |_, _| Ok(()))?.into_keys().collect())
}

fn read<T>(
    mapping: &Path,
    keep: impl FnMut(Descriptor<'_>, Names<'_>) -> Result<T>,
) -> Result<BTreeMap<String, T>> {
    let mut rows = BTreeMap::new();
    read_into(mapping, keep, |input, row| {
        rows.insert(input.into_owned(), row).is_none()
    })?;
    Ok(rows)
}

// Check every descriptor before projecting the row, even for input-only
// readers. Insert receives a validated key and must reject duplicates.
fn read_into<T>(
    mapping: &Path,
    mut keep: impl FnMut(Descriptor<'_>, Names<'_>) -> Result<T>,
    mut insert: impl FnMut(Cow<'_, str>, T) -> bool,
) -> Result<()> {
    let mut reader = BufReader::new(File::open(mapping).operation("open Lake output mappings")?);
    let header = (&mut reader)
        .lines()
        .next()
        .ok_or_else(|| invalid("empty Lake mapping"))?
        .operation("read mapping header")?;
    if json::<Value>(header.as_bytes())? != SCHEMA {
        return Err(invalid("unsupported Lake mapping schema"));
    }
    let mut line = String::new();
    while reader
        .read_line(&mut line)
        .operation("read mapping entry")?
        != 0
    {
        let text = match line.strip_suffix('\n') {
            Some(text) => text.strip_suffix('\r').unwrap_or(text),
            None => &line,
        };
        let (input, row) = if let Some((input, output, names)) = compact(text) {
            (
                Cow::Borrowed(input),
                keep(Descriptor::Compact(output), names)?,
            )
        } else {
            let (input, output): (String, Value) = json(text.as_bytes())?;
            let row = keep(Descriptor::Parsed(&output), Names::from_output(&output)?)?;
            (Cow::Owned(input), row)
        };
        if !hex(&input, 16) || !insert(input, row) {
            return Err(invalid("invalid or duplicate Lake input mapping"));
        }
        // Reuse the row buffer without pinning an outlier for the whole scan.
        line.clear();
        if line.capacity() > 64 * 1024 {
            line = String::new();
        }
    }
    Ok(())
}

/// Write `rows` of input hash and output descriptor as a Lake mapping file.
pub(crate) fn write<'a>(
    path: &Path,
    rows: impl IntoIterator<Item = (&'a String, &'a String)>,
) -> Result<()> {
    crate::atomic::write_with(path, "write Lake mapping", |file| {
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        writeln!(writer, "\"{SCHEMA}\"")?;
        for (input, output) in rows {
            writeln!(writer, "[\"{input}\",{output}]")?;
        }
        writer.flush()
    })
}

/// Validated artifact names for a presence check, in input and hash order.
pub(crate) struct ArtifactFiles {
    names: String,
    rows: BTreeMap<String, Range<usize>>,
}

impl ArtifactFiles {
    /// Validate the entire mapping before looking up even the first file.
    pub(crate) fn read(mapping: &Path) -> Result<Self> {
        // Store one range per input instead of allocating each name separately.
        // Validated artifact names are nonempty and cannot contain newlines.
        let mut names = String::new();
        let rows = read(mapping, |_, files| {
            let start = names.len();
            for file in files.into_files() {
                names.push_str(&file);
                names.push('\n');
            }
            Ok(start..names.len())
        })?;
        Ok(Self { names, rows })
    }

    /// Require every named file. A stale upstream install can be fetched
    /// again, but a build needs the first lookup failure for its diagnostic.
    pub(crate) fn check(&self, directory: &Path) -> Result<()> {
        if self.names.is_empty() {
            return Ok(());
        }
        self.check_with(directory, check_workers(directory, self.rows.len()))
    }

    fn check_with(&self, directory: &Path, workers: usize) -> Result<()> {
        let dir = crate::local::Directory::new(directory.to_owned(), self.rows.len());
        let check = |range: &Range<usize>| {
            for name in self.names[range.clone()].lines() {
                let file = dir
                    .try_is_file(name)
                    .map_err(|source| crate::error::Error::Io {
                        operation: format!("read artifact {}", directory.join(name).display()),
                        source,
                    })?;
                if !file {
                    return Err(invalid("artifact is not a file"));
                }
            }
            Ok(())
        };
        check_rows(self.rows.values(), workers, check)?;
        if !dir.current() {
            return Err(invalid("artifact directory changed during validation"));
        }
        Ok(())
    }
}

/// Concurrent metadata lookups contend on disk-backed overlays. Only
/// split large scans on known tmpfs, and leave small hosts serial.
pub(crate) fn check_workers(directory: &Path, rows: usize) -> usize {
    if rows >= 512 && storage::on_tmpfs(directory) {
        std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(4)
    } else {
        1
    }
}

/// Check validated rows, reporting the first error in mapping order.
pub(crate) fn check_rows<T: Copy + Sync>(
    mut rows: impl Iterator<Item = T>,
    workers: usize,
    check: impl Fn(T) -> Result<()> + Sync,
) -> Result<()> {
    if workers <= 1 {
        rows.try_for_each(check)?;
    } else {
        // Catch a cleared cache before starting workers. Keep lookup
        // errors as ordered results, not the first worker to finish.
        // Only batches *after* a known failure can skip their probes.
        rows.by_ref().take(32).try_for_each(&check)?;
        let rest: Vec<_> = rows.collect();
        let batches: Vec<_> = rest.chunks(64).collect();
        let failed = AtomicUsize::new(batches.len());
        let errors = storage::parallel_with(workers, &batches, |i, batch| {
            if i > failed.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let error = batch.iter().copied().try_for_each(&check).err();
            if error.is_some() {
                failed.fetch_min(i, Ordering::Relaxed);
            }
            Ok(error)
        })?;
        if let Some(error) = errors.into_iter().flatten().next() {
            return Err(error);
        }
    }
    Ok(())
}

/// Check that every artifact the final mapping names is a file in `directory`.
pub(crate) fn check_artifacts(mapping: &Path, directory: &Path) -> Result<()> {
    ArtifactFiles::read(mapping)?.check(directory)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn compact_rows_match_the_general_decoder_even_with_aliases() {
        let module = r#"["0000000000000001",{"c":"0000000000000007.c","i":"0000000000000001.ilean","m":true,"o":["0000000000000007.olean","0000000000000002.olean.server","0000000000000003.olean.private"],"r":"0000000000000004.ir","rs":"0000000000000005.ir.sig"}]"#;
        let single = r#"["ffffffffffffffff","0123456789abcdef.c.o.export"]"#;
        let check = |line: &str| {
            if let Some((input, output, files)) = compact(line) {
                let (key, value): (String, Value) = json(line.as_bytes()).unwrap();
                assert!(hex(input, 16));
                assert_eq!(input, key);
                assert_eq!(output, value.to_string());
                let row = Row::new(Descriptor::Compact(output), files).unwrap();
                assert_eq!(row.output(), output);
                assert_eq!(row.files().collect::<Vec<_>>(), names(&value).unwrap());
            }
        };
        for line in [module, single] {
            assert!(compact(line).is_some());
            check(line);
            // Exercise every delimiter, hash and extension, not just the
            // beginning of the row. Any accepted spelling must be exact.
            for i in 0..line.len() {
                check(&line[..i]);
                for replacement in ["", "0", "g", "\"", "\\", "/", " ", ",", ".", "é"] {
                    let mut changed = line.to_owned();
                    changed.replace_range(i..i + 1, replacement);
                    check(&changed);
                }
            }
        }
        let bad = module.replace("7.olean\"", "7.bad/name\"");
        assert!(compact(&bad).is_none());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("map");
        fs::write(&path, format!("\"{SCHEMA}\"\r\n{single}\r\n{bad}")).unwrap();
        assert_eq!(
            inputs(&path).unwrap_err().to_string(),
            "invalid artifact filename"
        );
    }

    #[test]
    fn publication_rows_keep_checked_names_across_inline_and_owned_descriptors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mapping");
        let single = |len: usize| format!(r#""0000000000000001.{}""#, "x".repeat(len - 19));
        let module = r#"{"c":"0000000000000007.c","i":"0000000000000001.ilean","m":true,"o":["ffffffffffffffff.olean","0000000000000002.olean.server","0000000000000003.olean.private"],"r":"0000000000000004.ir","rs":"0000000000000005.ir.sig"}"#;
        let outputs = [
            module.to_owned(),
            module.replace("ffffffffffffffff", "0000000000000007"),
            single(usize::from(u16::MAX)),
            single(usize::from(u16::MAX) + 1),
            r#""0000000000000001.\u0063""#.to_owned(),
            r#"[0,"0000000000000000.alias",18446744073709551615]"#.to_owned(),
            "null".to_owned(),
        ];
        let mut text = format!("\"{SCHEMA}\"\n");
        for (i, data) in outputs.iter().enumerate().rev() {
            text.push_str(&format!("[\"{i:016x}\",{data}]\n"));
        }
        fs::write(&path, text).unwrap();
        let records = rows(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(records.len(), outputs.len());
        for (i, row) in records.into_values().enumerate() {
            let data: Value = json(outputs[i].as_bytes()).unwrap();
            assert_eq!(matches!(row.files, Files::Inline { .. }), i < 3);
            assert_eq!(row.files().collect::<Vec<_>>(), names(&data).unwrap());
            assert_eq!(row.into_output(), data.to_string());
        }
    }

    #[test]
    fn published_files_keep_full_names_even_when_the_descriptor_is_not_a_mapping() {
        let hash = "0000000000000001";
        let alias = format!("{hash}.olean.private");
        let names = vec![hash.to_owned(), format!("{hash}.olean"), alias.clone()];
        // All three names can borrow overlapping bytes, even after UTF-8.
        let text = format!("λ{alias}");
        for (output, inline) in [
            (text.clone(), true),
            (hash.to_owned(), false),
            (format!("{text}{}", " ".repeat(65536)), false),
        ] {
            let row = Row::with_files(output.clone(), names.clone());
            assert_eq!(matches!(row.files, Files::Inline { .. }), inline);
            assert_eq!(row.files().collect::<Vec<_>>(), names);
            assert_eq!(row.output(), output);
        }
    }

    #[test]
    fn buffered_mapping_round_trip_keeps_fallback_semantics_and_the_last_row() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("map");
        let large = "a".repeat(100_000);
        let lines = [
            r#"["0000000000000001","0000000000000001.ir"]"#.to_owned(),
            format!(r#"["0000000000000002",{{"{large}":false}}]"#),
            r#"["0000000000000003", {"z":"bad", "a":[1,null], "z":"0000000000000002.\u0063"}]"#
                .to_owned(),
            r#"["0000000000000004","0000000000000004.ltar"]"#.to_owned(),
        ];
        fs::write(&path, format!("\"{SCHEMA}\"\r\n{}", lines.join("\r\n"))).unwrap();
        let parsed = rows(&path).unwrap();
        assert_eq!(
            parsed["0000000000000003"].files().collect::<Vec<_>>(),
            ["0000000000000001.art", "0000000000000002.c"]
        );
        let mut expected = format!("\"{SCHEMA}\"\n");
        for line in lines {
            let row: Value = json(line.as_bytes()).unwrap();
            expected.push_str(&format!("{row}\n"));
        }
        write(&path, &outputs(&path).unwrap()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        assert_eq!(rows(&path).unwrap(), parsed);
    }

    #[test]
    fn file_names_require_a_lowercase_hash_and_safe_suffix() {
        let hash = "0123456789abcdef";
        assert!(artifact_name(hash));
        assert!(artifact_name(&format!("{hash}.O-1_..private")));
        for suffix in [".", "..", ".ir.", "0.ir", "ir", ".a/b", ".é", ".a\0b"] {
            assert!(!artifact_name(&format!("{hash}{suffix}")));
        }
        for i in 0..16 {
            for bad in ["", "A", "g", ".", "é"] {
                let mut name = format!("{hash}.ir");
                name.replace_range(i..=i, bad);
                assert!(!artifact_name(&name), "{name}");
            }
        }
    }

    #[test]
    fn aliases_keep_the_first_name_when_the_descriptor_outgrows_inline_storage() {
        let files: Vec<_> = (1..=12).map(|n| format!("{n:016x}.ir")).collect();
        for count in 0..=files.len() {
            let mut names = Names::default();
            for file in files[..count].iter().rev() {
                names.file(file).unwrap();
            }
            assert!(names.file("0000000000000001.bad/name").is_err());
            names.number(&1.into()).unwrap();
            names.file("0000000000000001.alias").unwrap();
            names.file("0000000000000000").unwrap();
            let mut expected = vec!["0000000000000000".to_owned()];
            if count == 0 {
                expected.push("0000000000000001.art".to_owned());
            }
            expected.extend_from_slice(&files[..count]);
            assert_eq!(names.into_owned(), expected);
        }
    }

    #[test]
    fn repeated_compaction_preserves_borrowed_winners_and_checks_late_aliases() {
        let files: Vec<_> = (1..=129).map(|i| format!("{i:016x}.ir")).collect();
        let mut names = Names::default();
        for file in files.iter().rev() {
            names.file(file).unwrap();
        }
        for _ in 0..4096 {
            names.file("0000000000000001.alias").unwrap();
        }
        assert!(names.wide.len() < 4 * files.len());
        assert!(names.file("0000000000000001.bad/name").is_err());
        names.file("0000000000000000").unwrap();
        let mut actual = names.into_files();
        assert_eq!(actual.next().as_deref(), Some("0000000000000000"));
        for file in &files {
            assert!(matches!(actual.next(), Some(Cow::Borrowed(s)) if s == file));
        }
        assert!(actual.next().is_none());
    }

    #[test]
    fn wide_mapping_checks_even_shadowed_names_and_preserves_numeric_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("map");
        let files: Vec<_> = (1..=128).map(|i| format!("{i:016x}.ir")).collect();
        let write = |alias: &str| {
            let data = serde_json::json!([files, [1, 0, alias]]);
            fs::write(
                &path,
                format!("\"{SCHEMA}\"\n[\"0000000000000000\",{data}]\n"),
            )
            .unwrap();
        };
        write("0000000000000000.alias");
        let mut expected = vec!["0000000000000000.art".to_owned()];
        expected.extend_from_slice(&files);
        let rows = rows(&path).unwrap();
        assert_eq!(
            rows["0000000000000000"].files().collect::<Vec<_>>(),
            expected
        );
        write("0000000000000000.bad/name");
        assert!(inputs(&path).is_err());
    }

    #[test]
    fn nested_outputs_and_numeric_hashes_have_one_remote_key_per_hash() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("0000000000000001.art"), b"x").unwrap();
        fs::write(dir.path().join("0000000000000002.ltar"), b"y").unwrap();
        let mapping = dir.path().join("map");
        fs::write(&mapping, "\"2026-03-17\"\n[\"0000000000000000\",{\"metadata\":true,\"nested\":[null,1,\"0000000000000002.ltar\",\"0000000000000002.other\"]}]\n").unwrap();
        check_artifacts(&mapping, dir.path()).unwrap();
        let rows = rows(&mapping).unwrap();
        assert_eq!(
            rows["0000000000000000"].files().collect::<Vec<_>>(),
            ["0000000000000001.art", "0000000000000002.ltar"]
        );
        fs::remove_file(dir.path().join("0000000000000002.ltar")).unwrap();
        assert!(check_artifacts(&mapping, dir.path()).is_err());
        let copy = dir.path().join("copy");
        write(&copy, rows.iter().map(|(input, row)| (input, &row.output))).unwrap();
        assert_eq!(super::rows(&copy).unwrap(), rows);
    }

    #[test]
    fn mapping_views_keep_the_same_order_and_first_name_per_hash() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("map");
        let first = "0000000000000001";
        let last = "ffffffffffffffff";
        let output = r#"["0000000000000002.ir",{"nested":[1,"0000000000000002.c",null]}]"#;
        fs::write(
            &path,
            format!("\"{SCHEMA}\"\n[\"{last}\", {output}]\n[\"{first}\",false]\n"),
        )
        .unwrap();
        assert_eq!(
            inputs(&path).unwrap().into_iter().collect::<Vec<_>>(),
            [first, last]
        );
        let records = outputs(&path).unwrap();
        assert_eq!(records[first], "false");
        assert_eq!(records[last], output);
        let mut files = Vec::new();
        let keys = visit_artifacts(&path, |file| files.push(file.to_owned())).unwrap();
        assert_eq!(keys, HashSet::from([1, u64::MAX]));
        assert_eq!(files, ["0000000000000001.art", "0000000000000002.ir"]);
    }

    #[test]
    fn presence_checks_keep_input_and_hash_order_and_recheck_links() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let map = dir.path().join("map");
        let mut text = format!("\"{SCHEMA}\"\n");
        for i in (0..64).rev() {
            text.push_str(&format!(
                "[\"{i:016x}\",[\"{i:016x}.ir\",\"{i:016x}.alias\",{}]]\n",
                i + 64
            ));
        }
        fs::write(&map, text).unwrap();
        let files = ArtifactFiles::read(&map).unwrap();
        let check = || files.check(dir.path());
        for i in 0..64 {
            for name in [format!("{i:016x}.ir"), format!("{:016x}.art", i + 64)] {
                let path = dir.path().join(name);
                let crate::error::Error::Io { operation, source } = check().unwrap_err() else {
                    panic!("expected a missing file");
                };
                assert_eq!(operation, format!("read artifact {}", path.display()));
                assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
                symlink("map", path).unwrap();
            }
        }
        check().unwrap();
        fs::remove_file(&map).unwrap();
        assert!(check().is_err());
        fs::create_dir(&map).unwrap();
        assert_eq!(check().unwrap_err().to_string(), "artifact is not a file");
    }

    #[test]
    fn parallel_checks_report_the_first_missing_file_in_mapping_order() {
        let dir = tempfile::tempdir().unwrap();
        let map = dir.path().join("map");
        let mut text = format!("\"{SCHEMA}\"\n");
        // A slow first batch: the failure at the start of the next batch
        // must not win. Reuse one present file across all other rows.
        for i in (0..513).rev() {
            let file = match i {
                95 | 96 | 512 => i,
                _ => 0,
            };
            text.push_str(&format!("[\"{i:016x}\",[{file},0]]\n"));
        }
        fs::write(&map, text).unwrap();
        let files = ArtifactFiles::read(&map).unwrap();
        for missing in [0, 95, 96, 512] {
            let path = dir.path().join(format!("{missing:016x}.art"));
            let serial = files.check_with(dir.path(), 1).unwrap_err();
            let fallback = files.check_with(dir.path(), 0).unwrap_err();
            assert_eq!(fallback.to_string(), serial.to_string());
            let parallel = files.check_with(dir.path(), 4).unwrap_err();
            assert_eq!(parallel.to_string(), serial.to_string());
            assert!(parallel.to_string().contains(&path.display().to_string()));
            fs::write(path, b"present").unwrap();
        }
        files.check_with(dir.path(), 4).unwrap();
    }

    #[test]
    fn all_views_check_late_rows_before_probing_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("map");
        let first = r#"["0000000000000000","0000000000000000.missing"]"#;
        for bad in [
            r#"["0000000000000001",[1,"0000000000000001../bad"]]"#,
            r#"["0000000000000001",{"nested":[-1]}]"#,
            r#"["0000000000000001","0000000000000001.ir\n0000000000000002.ir"]"#,
            r#"["0000000000000000",false]"#,
            r#"["bad",null]"#,
            "[",
        ] {
            fs::write(&path, format!("\"{SCHEMA}\"\n{first}\n{bad}\n")).unwrap();
            let expected = rows(&path).unwrap_err().to_string();
            assert_eq!(inputs(&path).unwrap_err().to_string(), expected);
            assert_eq!(outputs(&path).unwrap_err().to_string(), expected);
            assert_eq!(
                visit_artifacts(&path, |_| {}).unwrap_err().to_string(),
                expected
            );
            assert_eq!(
                check_artifacts(&path, dir.path()).unwrap_err().to_string(),
                expected
            );
        }
    }

    #[test]
    fn malformed_or_escaping_outputs_and_duplicate_inputs_fail() {
        let dir = tempfile::tempdir().unwrap();
        let mapping = dir.path().join("map");
        for value in [
            "-1",
            "18446744073709551616",
            "1.1",
            "\"../../outside\"",
            "\"0000000000000001.../../outside\"",
        ] {
            fs::write(
                &mapping,
                format!("\"2026-03-17\"\n[\"0000000000000000\",{value}]\n"),
            )
            .unwrap();
            assert!(check_artifacts(&mapping, dir.path()).is_err());
        }
        fs::write(
            &mapping,
            "\"2026-03-17\"\n[\"0000000000000000\",null]\n[\"0000000000000000\",false]\n",
        )
        .unwrap();
        assert!(check_artifacts(&mapping, dir.path()).is_err());
        for scope in ["../scope", "a//b", "a/./b", "a?secret", "a%2fb", ""] {
            assert!(segment_path(scope).is_err());
        }
    }
}
