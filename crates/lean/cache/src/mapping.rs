use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
};

use serde_json::Value;

use crate::error::{IoResult, Result, invalid, json};

pub(crate) fn hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether `name` is a Lake artifact file name: 16 hex digits, optionally
/// followed by `.` and an extension of path-safe characters.
pub(crate) fn artifact_name(name: &str) -> bool {
    let (hash, extension) = name.split_once('.').unwrap_or((name, ""));
    hex(hash, 16)
        && !name.ends_with('.')
        && extension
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
pub(crate) struct Names<'a>(BTreeMap<[u8; 16], Cow<'a, str>>);

impl<'a> Names<'a> {
    /// Record a numeric hash under its default `.art` name.
    pub(crate) fn number(&mut self, n: &serde_json::Number) -> Result<()> {
        let hash = n
            .as_u64()
            .ok_or_else(|| invalid("artifact hash is not a UInt64"))?;
        self.insert(Cow::Owned(format!("{hash:016x}.art")));
        Ok(())
    }

    /// Check the entire name, even when its hash has appeared already.
    pub(crate) fn file(&mut self, name: &'a str) -> Result<()> {
        if !artifact_name(name) {
            return Err(invalid("invalid artifact filename"));
        }
        self.insert(Cow::Borrowed(name));
        Ok(())
    }

    fn insert(&mut self, name: Cow<'a, str>) {
        // Every accepted name starts with 16 lower-case hex digits.
        let hash = name.as_bytes().first_chunk().expect("validated Lake hash");
        self.0.entry(*hash).or_insert(name);
    }

    /// Yield each retained name in hash order.
    pub(crate) fn into_files(self) -> impl Iterator<Item = Cow<'a, str>> {
        self.0.into_values()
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

fn descriptor(output: &Value) -> Result<String> {
    serde_json::to_string(output).map_err(|source| crate::error::Error::Json {
        operation: "write Lake output descriptor".into(),
        source,
    })
}

/// Each row of a Lake mapping: its input hash, its output descriptor as JSON,
/// and the file names of the artifacts the descriptor names.
pub(crate) fn rows(mapping: &Path) -> Result<BTreeMap<String, (String, Vec<String>)>> {
    read(mapping, |output, names| {
        Ok((descriptor(output)?, names.into_owned()))
    })
}

/// Checked output descriptors by input hash, without retaining artifact lists.
pub(crate) fn outputs(mapping: &Path) -> Result<BTreeMap<String, String>> {
    read(mapping, |output, _| descriptor(output))
}

/// Checked artifact names by input hash, without retaining descriptor JSON.
pub(crate) fn artifacts(mapping: &Path) -> Result<BTreeMap<String, Vec<String>>> {
    read(mapping, |_, names| Ok(names.into_owned()))
}

/// The input hashes of a fully checked mapping.
pub(crate) fn inputs(mapping: &Path) -> Result<BTreeSet<String>> {
    Ok(read(mapping, |_, _| Ok(()))?.into_keys().collect())
}

// Check every descriptor before projecting the row, even for input-only
// readers. No caller sees a partial mapping if a later row is invalid.
fn read<T>(
    mapping: &Path,
    keep: impl Fn(&Value, Names<'_>) -> Result<T>,
) -> Result<BTreeMap<String, T>> {
    let mut lines =
        BufReader::new(File::open(mapping).operation("open Lake output mappings")?).lines();
    let header = lines
        .next()
        .ok_or_else(|| invalid("empty Lake mapping"))?
        .operation("read mapping header")?;
    if json::<Value>(header.as_bytes())? != SCHEMA {
        return Err(invalid("unsupported Lake mapping schema"));
    }
    let mut rows = BTreeMap::new();
    for line in lines {
        let line = line.operation("read mapping entry")?;
        let (input, output): (String, Value) = json(line.as_bytes())?;
        let row = keep(&output, Names::from_output(&output)?)?;
        if !hex(&input, 16) || rows.insert(input, row).is_some() {
            return Err(invalid("invalid or duplicate Lake input mapping"));
        }
    }
    Ok(rows)
}

/// Write `rows` of input hash and output descriptor as a Lake mapping file.
pub(crate) fn write<'a>(
    path: &Path,
    rows: impl IntoIterator<Item = (&'a String, &'a String)>,
) -> Result<()> {
    let mut text = format!("\"{SCHEMA}\"\n");
    for (input, output) in rows {
        text.push_str(&format!("[\"{input}\",{output}]\n"));
    }
    crate::atomic::write(path, text, "write Lake mapping")
}

/// Check that every artifact the final mapping names is a file in `directory`.
pub(crate) fn check_artifacts(mapping: &Path, directory: &Path) -> Result<()> {
    artifacts(mapping)?
        .into_values()
        .flatten()
        .try_for_each(|name| {
            let path = directory.join(name);
            if !path
                .metadata()
                .operation(format!("read artifact {}", path.display()))?
                .is_file()
            {
                return Err(invalid("artifact is not a file"));
            }
            Ok(())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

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
            rows["0000000000000000"].1,
            ["0000000000000001.art", "0000000000000002.ltar"]
        );
        fs::remove_file(dir.path().join("0000000000000002.ltar")).unwrap();
        assert!(check_artifacts(&mapping, dir.path()).is_err());
        let copy = dir.path().join("copy");
        write(
            &copy,
            rows.iter().map(|(input, (output, _))| (input, output)),
        )
        .unwrap();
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
        let files = artifacts(&path).unwrap();
        assert!(files[first].is_empty());
        assert_eq!(files[last], ["0000000000000001.art", "0000000000000002.ir"]);
    }

    #[test]
    fn all_views_check_late_rows_before_probing_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("map");
        let first = r#"["0000000000000000","0000000000000000.missing"]"#;
        for bad in [
            r#"["0000000000000001",[1,"0000000000000001../bad"]]"#,
            r#"["0000000000000001",{"nested":[-1]}]"#,
            r#"["0000000000000000",false]"#,
            r#"["bad",null]"#,
            "[",
        ] {
            fs::write(&path, format!("\"{SCHEMA}\"\n{first}\n{bad}\n")).unwrap();
            let expected = rows(&path).unwrap_err().to_string();
            assert_eq!(inputs(&path).unwrap_err().to_string(), expected);
            assert_eq!(outputs(&path).unwrap_err().to_string(), expected);
            assert_eq!(artifacts(&path).unwrap_err().to_string(), expected);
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
