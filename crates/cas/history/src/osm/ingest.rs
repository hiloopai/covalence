//! Index bounded regional OpenStreetMap parts and full-history archives.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Write};
use std::process::{Command, Stdio};

use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use roxmltree::{Document, Node};
use serde_json::json;

use super::{Kind, Osm, OsmHistory};
use crate::{
    Compression, Error, Projection, Result, Store, inflate, invalid, map, record, timestamp,
};

fn varint(input: &mut &[u8]) -> Result<usize> {
    let mut n = 0;
    for shift in (0..32).step_by(7) {
        let Some((&byte, rest)) = input.split_first() else {
            break;
        };
        *input = rest;
        if shift == 28 && byte > 15 {
            break;
        }
        n |= usize::from(byte & 127) << shift;
        if byte < 128 {
            return Ok(n);
        }
    }
    Err(invalid("invalid PBF size"))
}

/// Check the complete sequence and expanded sizes of a zlib OSM PBF part.
pub fn validate_pbf(mut data: &[u8]) -> Result<()> {
    // Osmium accepts a partial final header. This profile requires exact framing.
    let mut frames = 0usize;
    let mut expanded = 0;
    while !data.is_empty() {
        let bad_header = || invalid("invalid PBF frame header");
        let (size, rest) = data.split_first_chunk::<4>().ok_or_else(bad_header)?;
        let (header, rest) = rest
            .split_at_checked(u32::from_be_bytes(*size) as usize)
            .ok_or_else(bad_header)?;
        let prefix: &[u8] = if frames == 0 {
            b"\x0a\x09OSMHeader\x18"
        } else {
            b"\x0a\x07OSMData\x18"
        };
        let mut header = header.strip_prefix(prefix).ok_or_else(bad_header)?;
        let size = varint(&mut header)?;
        if !header.is_empty() {
            return Err(bad_header());
        }
        let (blob, rest) = rest
            .split_at_checked(size)
            .ok_or_else(|| invalid("incomplete PBF blob"))?;
        let mut blob = blob
            .strip_prefix(b"\x10")
            .ok_or_else(|| invalid("unsupported PBF blob"))?;
        let limit = varint(&mut blob)?;
        if limit > Input::MAX_BLOB {
            return Err(invalid("oversized PBF blob"));
        }
        let mut blob = blob
            .strip_prefix(b"\x1a")
            .ok_or_else(|| invalid("expected zlib PBF blob"))?;
        let length = varint(&mut blob)?;
        expanded += limit;
        if expanded > Input::MAX_ARCHIVE
            || length != blob.len()
            || inflate(blob, Compression::Zlib { limit })?.len() != limit
        {
            return Err(invalid("invalid PBF blob length"));
        }
        frames += 1;
        data = rest;
    }
    if frames < 2 {
        return Err(invalid("missing OSM data frames"));
    }
    Ok(())
}

fn osmium(data: &[u8], args: &[&str]) -> Result<Vec<u8>> {
    let mut command = Command::new("osmium");
    let mut child = command
        .args(args)
        .args(["-F", "pbf", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().expect("piped stdin");
    let (output, write) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || input.write_all(data));
        (
            child.wait_with_output(),
            writer.join().expect("osmium stdin thread"),
        )
    });
    let output = output?;
    if !output.status.success() {
        #[cfg(unix)]
        let signal = std::os::unix::process::ExitStatusExt::signal(&output.status);
        #[cfg(not(unix))]
        let signal: Option<i32> = None;
        return Err(Error::Process {
            code: output.status.code().unwrap_or(-signal.unwrap_or(1)),
            command: std::iter::once(command.get_program())
                .chain(command.get_args())
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect(),
        });
    }
    // fileinfo only needs the header and can close its pipe before consuming the data.
    if let Err(error) = write
        && error.kind() != ErrorKind::BrokenPipe
    {
        return Err(error.into());
    }
    Ok(output.stdout)
}

fn pbf_header(data: &[u8]) -> Result<serde_json::Value> {
    validate_pbf(data)?;
    let bytes = osmium(data, &["fileinfo", "-j"])?;
    let mut info: serde_json::Value = serde_json::from_slice(&bytes).map_err(invalid)?;
    Ok(info
        .get_mut("header")
        .ok_or_else(|| invalid("missing PBF header"))?
        .take())
}

fn attr<'a>(node: Node<'a, '_>, name: &str) -> Result<&'a str> {
    node.attribute(name)
        .ok_or_else(|| invalid(format!("missing OSM attribute {name}")))
}

fn positive(s: &str) -> Result<i64> {
    if !s.starts_with(['+', '0'])
        && let Ok(number) = s.parse()
        && number > 0
    {
        return Ok(number);
    }
    Err(invalid("expected positive OSM ID or version"))
}

fn e7(s: &str, maximum: i64) -> Result<i64> {
    let digits = s.strip_prefix('-').unwrap_or(s);
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, "0"));
    if fraction.len() > 7
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return Err(invalid("invalid OSM coordinate"));
    }
    let degrees = whole.parse::<i64>().map_err(invalid)?;
    let tail = fraction.parse::<i64>().map_err(invalid)? * 10i64.pow(7 - fraction.len() as u32);
    if degrees > maximum || (degrees == maximum && tail > 0) {
        return Err(invalid("coordinate outside world"));
    }
    let value = degrees * 10_000_000 + tail;
    Ok(if s.starts_with('-') { -value } else { value })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Input {
    Baseline,
    Change,
    Archive,
}

impl Input {
    const MAX_BLOB: usize = 32 << 20;
    const MAX_ARCHIVE: usize = 64 << 20;
}

#[derive(Default)]
struct Rows {
    objects: BTreeMap<[u8; 9], (i64, Vec<Value>)>,
    geometry: Vec<Value>,
    versions: i64,
}

impl Rows {
    fn parse(xml: &[u8], through: &str, input: Input) -> Result<Self> {
        let text = std::str::from_utf8(xml).map_err(invalid)?;
        if text.contains("<!DOCTYPE") || text.contains('\0') {
            return Err(invalid("expected UTF-8 XML without a DTD"));
        }
        let doc = Document::parse(text).map_err(invalid)?;
        let root = doc.root_element();
        let expected = if input == Input::Change {
            "osmChange"
        } else {
            "osm"
        };
        if root.tag_name() != expected.into() || root.attribute("version") != Some("0.6") {
            return Err(invalid("wrong OSM XML schema"));
        }
        let mut rows = Self::default();
        for child in root.children().filter(Node::is_element) {
            if input == Input::Change {
                let deleted = match (child.tag_name().namespace(), child.tag_name().name()) {
                    (None, "create" | "modify") => false,
                    (None, "delete") => true,
                    _ => return Err(invalid("unknown replication action")),
                };
                for node in child.children().filter(Node::is_element) {
                    rows.add(node, through, input, deleted)?;
                }
            } else if child.tag_name() != "bounds".into() {
                rows.add(child, through, input, false)?;
            }
        }
        Ok(rows)
    }

    fn add(
        &mut self,
        node: Node<'_, '_>,
        through: &str,
        input: Input,
        deleted: bool,
    ) -> Result<()> {
        if node.tag_name().namespace().is_some() {
            return Err(invalid("unknown OSM namespace"));
        }
        let kind = Kind::parse(node.tag_name().name())?;
        let oid = positive(attr(node, "id")?)?;
        let version = positive(attr(node, "version")?)?;
        let stamp = attr(node, "timestamp")?;
        timestamp(stamp)?;
        if stamp > through {
            return Err(invalid("object timestamp after cut"));
        }
        let live = match node.attribute("visible").unwrap_or("true") {
            "true" => !deleted,
            "false" => false,
            _ => return Err(invalid("invalid visibility")),
        };
        let mut shape = Vec::new();
        if live && kind == Kind::Node {
            shape.push(Value::Integer(e7(attr(node, "lon")?, 180)?));
            shape.push(Value::Integer(e7(attr(node, "lat")?, 90)?));
        }
        let mut tags = Vec::new();
        for item in node.children().filter(Node::is_element) {
            let tag = item.tag_name();
            if tag == "tag".into() && (live || input == Input::Archive) {
                tags.push(Value::List(vec![
                    Value::String(attr(item, "k")?.into()),
                    Value::String(attr(item, "v")?.into()),
                ]));
            } else if live && kind == Kind::Way && tag == "nd".into() {
                shape.push(Value::Integer(positive(attr(item, "ref")?)?));
            } else if live && kind == Kind::Relation && tag == "member".into() {
                let name = attr(item, "type")?;
                if input == Input::Archive {
                    Kind::parse(name)?;
                }
                shape.push(Value::List(vec![
                    Value::String(name.into()),
                    Value::Integer(positive(attr(item, "ref")?)?),
                    Value::String(attr(item, "role")?.into()),
                ]));
            }
        }
        let shape = if live {
            Value::List(shape)
        } else {
            Value::Null
        };
        let key = kind.key(oid);
        let (previous, versions) = self.objects.entry(key).or_default();
        if version <= *previous {
            return Err(invalid("non-increasing versions within a part"));
        }
        if input != Input::Archive && kind != Kind::Relation {
            self.geometry.push(Value::List(vec![
                Value::String(char::from(key[0]).into()),
                Value::Integer(oid),
                shape.clone(),
            ]));
        }
        versions.push(Value::List(vec![
            Value::Integer(version),
            Value::String(stamp.into()),
            Value::Bool(live),
            shape,
            Value::List(tags),
            Value::Integer(self.versions),
        ]));
        *previous = version;
        self.versions += 1;
        Ok(())
    }

    fn entries(self) -> impl ExactSizeIterator<Item = (Bytes, Value)> {
        self.objects
            .into_iter()
            .map(|(key, (_, versions))| (Bytes::copy_from_slice(&key), Value::List(versions)))
    }
}

impl crate::Adapter for Osm {
    fn input_schema(&self) -> &str {
        Self::schema(self.baseline)
    }

    fn translation(&self) -> &str {
        Self::TRANSLATION
    }

    fn derive(&self, cas: &Store, data: &[u8]) -> Result<Projection> {
        timestamp(&self.utc)?;
        let mut rows = if self.baseline {
            let header = pbf_header(data)?;
            let option = &header["option"];
            if header["with_history"] != false
                || option["osmosis_replication_base_url"] != self.feed
                || option["osmosis_replication_sequence_number"].as_str()
                    != Some(self.sequence.to_string().as_str())
                || option["osmosis_replication_timestamp"] != self.utc
            {
                return Err(invalid("baseline differs from declared replication cut"));
            }
            Rows::parse(
                &osmium(data, &["cat", "-f", "osm"])?,
                &self.utc,
                Input::Baseline,
            )?
        } else {
            Rows::parse(&inflate(data, Compression::Gzip)?, &self.utc, Input::Change)?
        };
        let cursor = json!({"boundary":"end-of-sequence", "sequence":self.sequence,
            "feed":self.feed, "utc":self.utc, "objects":rows.versions});
        let geometry = Value::List(std::mem::take(&mut rows.geometry));
        let objects = map(cas, rows.entries().collect())?;
        let geometry = record(cas, &geometry)?;
        let projection = Projection {
            roots: [
                ("objects".into(), objects.to_string()),
                ("geometry".into(), geometry.to_string()),
            ]
            .into(),
            cursor,
        };
        super::validate(self.input_schema(), &projection)?;
        Ok(projection)
    }
}

impl OsmHistory {
    const SHARD_SIZE: usize = 128;
}

impl crate::Adapter for OsmHistory {
    fn input_schema(&self) -> &str {
        Self::INPUT_SCHEMA
    }

    fn translation(&self) -> &str {
        Self::TRANSLATION
    }

    fn derive(&self, cas: &Store, data: &[u8]) -> Result<Projection> {
        timestamp(&self.through)?;
        if pbf_header(data)?["with_history"] != true {
            return Err(invalid("expected a PBF history header"));
        }
        let rows = Rows::parse(
            &osmium(data, &["cat", "-f", "osh"])?,
            &self.through,
            Input::Archive,
        )?;
        let cursor = json!({"boundary":"end-of-archive", "through":self.through,
            "objects":rows.objects.len(), "versions":rows.versions});
        let mut entries = rows.entries();
        let mut index = Vec::with_capacity(entries.len());
        let mut shards = Vec::new();
        while entries.len() > 0 {
            let mut keys = Vec::new();
            let mut part = Vec::new();
            for (key, versions) in entries.by_ref().take(Self::SHARD_SIZE) {
                keys.push(key.clone());
                part.push(Value::List(vec![Value::Bytes(key), versions]));
            }
            let shard = record(cas, &Value::List(part))?;
            shards.push(Value::Link(shard));
            for (offset, key) in keys.into_iter().enumerate() {
                index.push((
                    key,
                    Value::List(vec![Value::Link(shard), Value::Integer(offset as i64)]),
                ));
            }
        }
        let root = record(
            cas,
            &Value::List(vec![Value::Link(map(cas, index)?), Value::List(shards)]),
        )?;
        let projection = Projection {
            roots: [("history".into(), root.to_string())].into(),
            cursor,
        };
        super::validate_history(Self::INPUT_SCHEMA, &projection)?;
        Ok(projection)
    }
}
