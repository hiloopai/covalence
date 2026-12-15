//! Main-slot revision indexes for compressed MediaWiki export parts.

mod xml;

use std::collections::HashMap;

use covalence_lib_cid::{Blake3, Codec, Format};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use data_encoding::HEXLOWER;

use crate::{
    Adapter, Error, Link, Manifest, Projection, Result, Source, Store, delta, get, invalid, map,
    put, record, required, timestamp,
};

/// Translate an entire pinned export into a v1 history index.
pub struct Wikipedia;

impl Wikipedia {
    /// Accepted XML namespace.
    pub const INPUT_SCHEMA: &str = "http://www.mediawiki.org/xml/export-0.11/";
    /// Version of the main-slot translation.
    pub const TRANSLATION: &str = "wikipedia.main-slot/v1";
}

pub(crate) fn validate(schema: &str, d: &Projection) -> Result<()> {
    d.check_roots(&[("history", Codec::Drisl)])?;
    d.check_cursor(&["boundary", "pages", "revisions"])?;
    if schema != Wikipedia::INPUT_SCHEMA || d.text("boundary")? != "end-of-part" {
        return Err(invalid("expected a completed Wikipedia part"));
    }
    d.count("pages")?;
    d.count("revisions")?;
    Ok(())
}

impl Adapter for Wikipedia {
    fn input_schema(&self) -> &str {
        Self::INPUT_SCHEMA
    }

    fn translation(&self) -> &str {
        Self::TRANSLATION
    }

    fn derive(&self, store: &Store, data: &[u8]) -> Result<Projection> {
        let index = xml::project(data, |_, _, _, _, text| match text {
            Text::Present(data) => Ok(Value::Link(put(store, &data)?)),
            _ => Ok(Value::String(text.state().into())),
        })?;
        Ok(Projection {
            roots: [("history".into(), map(store, index.rows)?.to_string())].into(),
            cursor: serde_json::json!({
                "boundary": "end-of-part", "pages": index.pages, "revisions": index.revisions
            }),
        })
    }
}

fn revision_key(page: u64, rid: u64) -> [u8; 16] {
    let mut key = [0; 16];
    key[..8].copy_from_slice(&page.to_be_bytes());
    key[8..].copy_from_slice(&rid.to_be_bytes());
    key
}

fn number(value: &Value) -> Result<u64> {
    match value {
        Value::Integer(n) if *n >= 0 => Ok(*n as u64),
        _ => Err(invalid("expected a nonnegative Wikipedia integer")),
    }
}

fn list(value: &Value) -> Result<&[Value]> {
    match value {
        Value::List(items) => Ok(items),
        _ => Err(invalid("expected a Wikipedia list")),
    }
}

fn drisl_link(cid: Link) -> Result<Link> {
    if cid.format() != Format::DRISL_BLAKE3 {
        return Err(invalid("expected a DRISL BLAKE3 Wikipedia link"));
    }
    Ok(cid)
}

/// Text of one revision, including the distinct unavailable states.
#[derive(Debug, PartialEq, Eq)]
pub enum Text {
    /// UTF-8 XML character data, which may be empty.
    Present(Bytes),
    /// A stub or missing text element.
    Absent,
    /// An explicit deletion marker.
    Suppressed,
}

impl Text {
    /// Return the text state recorded by the translation.
    pub fn state(&self) -> &'static str {
        match self {
            Self::Present(_) => "present",
            Self::Absent => "absent",
            Self::Suppressed => "suppressed",
        }
    }
}

/// One main-slot occurrence in the current part.
#[derive(Debug, PartialEq, Eq)]
pub struct Revision {
    /// Numeric page identifier.
    pub page: u64,
    /// Numeric revision identifier.
    pub revision: u64,
    /// Parent identifier if given, including explicit zero.
    pub parent: Option<u64>,
    /// Whole-second UTC timestamp.
    pub timestamp: String,
    /// Byte offset of the opening revision tag in the decompressed XML.
    pub xml_offset: u64,
    /// Reconstructed text or marker.
    pub text: Text,
}

/// A query over the revision index of one part or release.
pub struct Revisions {
    root: Link,
    interval: Option<u64>,
}

impl Revisions {
    /// Select the index of a v1 part without fetching its blocks.
    pub fn part(manifest: &Manifest) -> Result<Self> {
        manifest.check(Wikipedia::TRANSLATION)?;
        Ok(Self {
            root: manifest.derived.root("history")?,
            interval: None,
        })
    }

    /// Select a v2 release index with its declared checkpoint interval.
    pub fn release(root: Link, interval: u64) -> Result<Self> {
        Ok(Self {
            root: drisl_link(root)?,
            interval: Some(Release::interval(interval)?),
        })
    }

    fn entry(&self, store: &Store, key: &[u8]) -> Result<Value> {
        get(store, self.root, key)?.ok_or_else(|| Error::Key {
            key: HEXLOWER.encode(key),
        })
    }

    /// Read an exact revision and verify any linked blocks and text deltas.
    pub fn restore(&self, store: &Store, page: u64, revision: u64) -> Result<Revision> {
        let value = self.entry(store, &revision_key(page, revision))?;
        let [parent, Value::String(stamp), offset, saved] = list(&value)? else {
            return Err(invalid("invalid Wikipedia revision"));
        };
        timestamp(stamp)?;
        let text = match saved {
            Value::String(state) if state == "absent" => Text::Absent,
            Value::String(state) if state == "suppressed" => Text::Suppressed,
            _ => {
                let name = Name::parse(saved, self.interval.unwrap_or(1))?;
                let bytes = if self.interval.is_some() {
                    name.restore(store)?
                } else {
                    required(store, name.link, "revision text")?
                };
                Text::Present(bytes)
            }
        };
        Ok(Revision {
            page,
            revision,
            parent: if *parent == Value::Null {
                None
            } else {
                Some(number(parent)?)
            },
            timestamp: stamp.clone(),
            xml_offset: number(offset)?,
            text,
        })
    }

    /// Read the latest revision through a UTC cutoff, breaking ties by revision ID.
    pub fn page_at(&self, store: &Store, page: u64, utc: &str) -> Result<Option<Revision>> {
        timestamp(utc)?;
        let value = self.entry(store, &page.to_be_bytes())?;
        let [offset, Value::List(timeline)] = list(&value)? else {
            return Err(invalid("invalid Wikipedia timeline"));
        };
        number(offset)?;
        for item in timeline.iter().rev() {
            let [Value::String(stamp), revision] = list(item)? else {
                return Err(invalid("invalid Wikipedia timeline entry"));
            };
            if stamp.as_str() <= utc {
                return self.restore(store, page, number(revision)?).map(Some);
            }
        }
        Ok(None)
    }
}

fn release_block(store: &Store, cid: Link) -> Result<Bytes> {
    required(store, cid, "Wikipedia release block")
}

// A depth of zero names full text. Otherwise the link names the last patch
// and the digest identifies the text after applying all patches in order.
#[derive(Clone, Copy)]
struct Name {
    link: Link,
    digest: [u8; 32],
    depth: u64,
}

impl Name {
    fn parse(value: &Value, interval: u64) -> Result<Self> {
        if let Value::Link(cid) = value
            && cid.format() == Format::BLAKE3
        {
            return Ok(Self {
                link: *cid,
                digest: *cid.digest(),
                depth: 0,
            });
        }
        if let Value::List(items) = value
            && let [Value::Link(link), Value::Bytes(digest), depth] = items.as_slice()
            && link.format() == Format::DRISL_BLAKE3
            && let Ok(digest) = digest.as_ref().try_into()
            && let Ok(depth) = number(depth)
            && (1..interval).contains(&depth)
        {
            return Ok(Self {
                link: *link,
                digest,
                depth,
            });
        }
        Err(invalid("invalid Wikipedia revision text reference"))
    }

    fn value(self) -> Value {
        if self.depth == 0 {
            return Value::Link(self.link);
        }
        Value::List(vec![
            Value::Link(self.link),
            Value::Bytes(Bytes::copy_from_slice(&self.digest)),
            Value::Integer(self.depth as i64),
        ])
    }

    fn restore(self, store: &Store) -> Result<Bytes> {
        let mut link = self.link;
        let mut patches = Vec::new();
        for _ in 0..self.depth {
            if link.format() != Format::DRISL_BLAKE3 {
                return Err(invalid(
                    "Wikipedia delta chain is shorter than its declared depth",
                ));
            }
            let patch = Value::decode(&release_block(store, link)?).map_err(invalid)?;
            let [Value::Link(base), prefix, suffix, Value::Bytes(middle)] = list(&patch)? else {
                return Err(invalid("invalid Wikipedia delta block"));
            };
            link = *base;
            patches.push((
                usize::try_from(number(prefix)?).map_err(invalid)?,
                usize::try_from(number(suffix)?).map_err(invalid)?,
                middle.clone(),
            ));
        }
        if link.format() != Format::BLAKE3 {
            return Err(invalid(
                "Wikipedia delta chain has no full checkpoint at its declared depth",
            ));
        }
        let mut data = release_block(store, link)?;
        for (prefix, suffix, middle) in patches.into_iter().rev() {
            data = delta::apply(&data, prefix, suffix, &middle)
                .ok_or_else(|| invalid("invalid Wikipedia delta ranges or output size"))?
                .into();
        }
        if self.depth != 0 && Blake3::of(&data).digest() != &self.digest {
            return Err(invalid(
                "reconstructed Wikipedia text differs from its digest",
            ));
        }
        Ok(data)
    }
}

impl Source {
    fn to_value(&self) -> Result<Value> {
        Ok(Value::Map(
            [
                ("upstream".into(), Value::String(self.upstream.clone())),
                ("version".into(), Value::String(self.version.clone())),
                (
                    "size".into(),
                    Value::Integer(self.size.try_into().map_err(invalid)?),
                ),
                ("sha256".into(), Value::String(self.sha256.clone())),
                (
                    "attribution".into(),
                    Value::String(self.attribution.clone()),
                ),
            ]
            .into(),
        ))
    }

    fn from_value(pin: &Value) -> Result<Self> {
        let Value::Map(fields) = pin else {
            return Err(invalid("expected a Wikipedia source pin"));
        };
        let text = |key: &str| match fields.get(key) {
            Some(Value::String(value)) => Ok(value.clone()),
            _ => Err(invalid("invalid source pin field")),
        };
        if fields.len() != 5 {
            return Err(invalid("expected a Wikipedia source pin"));
        }
        let source = Self {
            upstream: text("upstream")?,
            version: text("version")?,
            size: number(
                fields
                    .get("size")
                    .ok_or_else(|| invalid("missing pin size"))?,
            )?,
            sha256: text("sha256")?,
            attribution: text("attribution")?,
        };
        source.validate()?;
        Ok(source)
    }
}

/// A version-two release manifest linking a checked index and optional predecessor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    /// Identifier of the release manifest.
    pub cid: Link,
    /// Pin of the compressed input.
    pub source: Source,
    /// Previous release identifier, if linked.
    pub previous: Option<Link>,
    /// Prolly map root for this part.
    pub history: Link,
    /// Exclusive upper bound on the delta depth.
    pub checkpoint_interval: u64,
    /// Pages in this part.
    pub pages: u64,
    /// Revisions in this part.
    pub revisions: u64,
}

impl Release {
    const SCHEMA: &str = "covalence.wikipedia.release/v2";
    const MAX_INTERVAL: u64 = 32;
    const DEFAULT_INTERVAL: u64 = 16;

    fn interval(n: u64) -> Result<u64> {
        if !(1..=Self::MAX_INTERVAL).contains(&n) {
            return Err(invalid(format!(
                "checkpoint interval must be an integer in 1..{}",
                Self::MAX_INTERVAL
            )));
        }
        Ok(n)
    }

    /// Open a release and check its manifest fields and link types.
    pub fn open(store: &Store, cid: Link) -> Result<Self> {
        let value = Value::decode(&release_block(store, drisl_link(cid)?)?).map_err(invalid)?;
        let [
            Value::String(schema),
            pin,
            previous,
            Value::Link(history),
            interval,
            pages,
            revisions,
        ] = list(&value)?
        else {
            return Err(invalid("expected a v2 Wikipedia release manifest"));
        };
        if schema != Self::SCHEMA {
            return Err(invalid("unsupported Wikipedia release schema"));
        }
        Ok(Self {
            cid,
            source: Source::from_value(pin)?,
            previous: match previous {
                Value::Link(cid) => Some(drisl_link(*cid)?),
                Value::Null => None,
                _ => return Err(invalid("invalid previous Wikipedia release link")),
            },
            history: drisl_link(*history)?,
            checkpoint_interval: Self::interval(number(interval)?)?,
            pages: number(pages)?,
            revisions: number(revisions)?,
        })
    }

    /// Index one pinned part, optionally reusing text from a previous release.
    ///
    /// The first checkpoint interval defaults to 16 and must be in 1..=32.
    /// It must stay the same for linked releases. Failure may leave stored blocks.
    pub fn ingest(
        store: &Store,
        source: Source,
        data: &[u8],
        previous: Option<Link>,
        interval: Option<u64>,
    ) -> Result<Self> {
        source.check(data)?;
        let prior = previous.map(|cid| Self::open(store, cid)).transpose()?;
        let inherited = prior.as_ref().map(|r| r.checkpoint_interval);
        let interval = Self::interval(interval.or(inherited).unwrap_or(Self::DEFAULT_INTERVAL))?;
        if inherited.is_some_and(|old| old != interval) {
            return Err(invalid(
                "checkpoint interval differs from the previous release",
            ));
        }
        let mut writer = Writer {
            store,
            interval,
            prior: match prior {
                None => HashMap::new(),
                Some(r) => crate::rows(store, r.history)?
                    .into_iter()
                    .filter(|(k, _)| k.len() == 16)
                    .collect(),
            },
            page: None,
            current: HashMap::new(),
            last: None,
        };
        let index = xml::project(data, |page, id, parent, stamp, text| {
            writer.store(page, id, parent, stamp, text)
        })?;
        let history = map(store, index.rows)?;
        let cid = record(
            store,
            &Value::List(vec![
                Value::String(Self::SCHEMA.into()),
                source.to_value()?,
                previous.map_or(Value::Null, Value::Link),
                Value::Link(history),
                Value::Integer(interval as i64),
                Value::Integer(index.pages as i64),
                Value::Integer(index.revisions as i64),
            ]),
        )?;
        Ok(Self {
            cid,
            source,
            previous,
            history,
            checkpoint_interval: interval,
            pages: index.pages,
            revisions: index.revisions,
        })
    }
}

struct Writer<'a> {
    store: &'a Store,
    interval: u64,
    prior: HashMap<Bytes, Value>,
    page: Option<u64>,
    // An unavailable current occurrence must shadow the same ID in the prior release.
    current: HashMap<u64, Option<Name>>,
    last: Option<(Name, Bytes)>,
}

impl Writer<'_> {
    fn store(
        &mut self,
        page: u64,
        id: u64,
        parent: Option<u64>,
        stamp: &str,
        text: Text,
    ) -> Result<Value> {
        if self.page != Some(page) {
            self.page = Some(page);
            self.current.clear();
            self.last = None;
        }
        let Text::Present(data) = text else {
            self.current.insert(id, None);
            self.last = None;
            return Ok(Value::String(text.state().into()));
        };
        let digest = *Blake3::of(&data).digest();
        let previous = self.previous(page, id, Some((parent, stamp)))?;
        let name = if let Some(old) = previous.filter(|old| old.digest == digest) {
            old
        } else {
            self.write(page, id, parent, &data, digest)?
        };
        self.current.insert(id, Some(name));
        self.last = Some((name, data));
        Ok(name.value())
    }

    fn previous(
        &self,
        page: u64,
        id: u64,
        same: Option<(Option<u64>, &str)>,
    ) -> Result<Option<Name>> {
        let Some(value) = self.prior.get(revision_key(page, id).as_slice()) else {
            return Ok(None);
        };
        let [parent, Value::String(stamp), _, saved] = list(value)? else {
            return Err(invalid("invalid previous Wikipedia revision"));
        };
        if let Some((pid, ts)) = same
            && (stamp != ts || *parent != pid.map_or(Value::Null, |i| Value::Integer(i as i64)))
        {
            return Ok(None);
        }
        if matches!(saved, Value::String(s) if s == "absent" || s == "suppressed") {
            return Ok(None);
        }
        Name::parse(saved, self.interval).map(Some)
    }

    fn base(&self, page: u64, id: u64, parent: Option<u64>) -> Result<Option<Name>> {
        let base = match parent.filter(|p| *p != id) {
            None => None,
            Some(p) => match self.current.get(&p) {
                Some(name) => *name,
                None => self.previous(page, p, None)?,
            },
        };
        Ok(base.or_else(|| self.last.as_ref().map(|(name, _)| *name)))
    }

    fn write(
        &self,
        page: u64,
        id: u64,
        parent: Option<u64>,
        data: &[u8],
        digest: [u8; 32],
    ) -> Result<Name> {
        if self.interval > 1
            && let Some(base) = self.base(page, id, parent)?
        {
            if digest == base.digest {
                return Ok(base);
            }
            let depth = base.depth + 1;
            if depth < self.interval {
                let text = match &self.last {
                    Some((last, bytes)) if last.link == base.link => bytes.clone(),
                    _ => base.restore(self.store)?,
                };
                let (prefix, suffix, middle) = delta::parts(&text, data);
                let patch = Value::List(vec![
                    Value::Link(base.link),
                    Value::Integer(prefix as i64),
                    Value::Integer(suffix as i64),
                    Value::Bytes(Bytes::copy_from_slice(middle)),
                ]);
                if patch.encode().map_err(invalid)?.len() < data.len() {
                    return Ok(Name {
                        link: record(self.store, &patch)?,
                        digest,
                        depth,
                    });
                }
            }
        }
        Ok(Name {
            link: put(self.store, data)?,
            digest,
            depth: 0,
        })
    }
}
