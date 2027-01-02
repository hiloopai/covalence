#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

use std::collections::BTreeMap;
use std::io::Read;
use std::ops::Bound;
use std::sync::Arc;

use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly::Map;
use covalence_cas_trait::{Cas, GetExt, PutDrisl};
use covalence_lib_cid::{Bdasl, Cid, Cid64, Codec, Format, HashFn};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::Snafu;
use covalence_lib_serde::{Deserialize, Serialize};

pub mod appview;
pub mod commoncrawl;
mod delta;
pub mod events;
pub mod osm;
pub mod wikipedia;

/// A history index link.
pub type Link = Cid<Bdasl>;
/// The backing store for a history index.
pub type Store = Arc<dyn Cas>;
/// A result from checking, indexing or querying a history part.
pub type Result<T> = std::result::Result<T, Error>;

/// Failures while translating or reading retained source parts.
#[non_exhaustive]
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
pub enum Error {
    /// The input or a stored history record is invalid.
    #[snafu(display("{message}"))]
    Invalid {
        /// Reason for rejection.
        message: String,
    },
    /// A required index key is missing.
    #[snafu(display("missing key: {key}"))]
    Key {
        /// Requested key.
        key: String,
    },
    /// An index is outside the source part.
    #[snafu(display("index out of range: {index}"))]
    Index {
        /// Requested index.
        index: u64,
    },
    /// An OpenStreetMap sequence cannot follow the preceding cut.
    #[snafu(display("{reason}"))]
    Sequence {
        /// Reason for the mismatch.
        reason: &'static str,
        /// Next sequence, if known.
        expected: Option<u64>,
        /// Sequence in the supplied part.
        received: u64,
    },
    /// An external decoder exited unsuccessfully.
    #[snafu(display("{command:?} exited with {code}"))]
    Process {
        /// Exit status.
        code: i32,
        /// Executable and its arguments.
        command: Vec<String>,
    },
    /// An external decoder failed to run or exchange data.
    #[snafu(context(false), display("{source}"))]
    Io {
        /// The original I/O error.
        source: std::io::Error,
    },
    /// A CAS operation failed.
    #[snafu(context(false), display("{source}"))]
    Cas {
        /// The original store error.
        source: covalence_cas_trait::Error,
    },
    /// A history index could not be stored or read.
    #[snafu(context(false), display("{source}"))]
    Map {
        /// The original Prolly map error.
        source: covalence_cas_prolly::Error,
    },
}

fn invalid(message: impl std::fmt::Display) -> Error {
    Error::Invalid {
        message: message.to_string(),
    }
}

/// Identify the exact source bytes independently of the derived indexes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
pub struct Source {
    /// Origin of the retained part.
    pub upstream: String,
    /// Source version or part identifier.
    pub version: String,
    /// Number of retained bytes.
    pub size: u64,
    /// Lowercase hexadecimal SHA-256 digest of the retained bytes.
    pub sha256: String,
    /// Source attribution.
    pub attribution: String,
}

impl Source {
    /// Check the spelling and length of the digest.
    pub fn validate(&self) -> Result<()> {
        if self.sha256.len() != 64
            || !self
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        {
            return Err(invalid("expected a lowercase SHA-256 digest"));
        }
        Ok(())
    }

    /// Reject bytes that differ from the pinned length or digest.
    pub fn check(&self, data: &[u8]) -> Result<()> {
        self.validate()?;
        if self.size != data.len() as u64
            || self.sha256 != data_encoding::HEXLOWER.encode(&HashFn::Sha256.digest(data))
        {
            return Err(invalid("source size or SHA-256 differs from pin"));
        }
        Ok(())
    }
}

/// Name the derived indexes and the completed source part.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
pub struct Projection {
    /// Named index roots in canonical CID text.
    pub roots: BTreeMap<String, String>,
    /// Adapter-specific cursor, an object of strings and integers.
    pub cursor: serde_json::Value,
}

impl Projection {
    fn root(&self, name: &str) -> Result<Link> {
        self.roots
            .get(name)
            .ok_or_else(|| invalid("missing history root"))?
            .parse()
            .map_err(invalid)
    }

    fn check_roots(&self, expected: &[(&str, Codec)]) -> Result<()> {
        if self.roots.len() != expected.len() {
            return Err(invalid("wrong derived roots"));
        }
        for (name, codec) in expected {
            let cid = self.root(name)?;
            if cid.codec() != codec.code() || cid.hash() != HashFn::Blake3.code() {
                return Err(invalid("wrong derived CID kind"));
            }
        }
        Ok(())
    }

    fn check_cursor(&self, keys: &[&str]) -> Result<()> {
        if !self
            .cursor
            .as_object()
            .is_some_and(|c| c.len() == keys.len() && keys.iter().all(|k| c.contains_key(*k)))
        {
            return Err(invalid("wrong history cursor fields"));
        }
        Ok(())
    }

    fn count(&self, key: &str) -> Result<u64> {
        self.cursor[key]
            .as_u64()
            .ok_or_else(|| invalid("expected a nonnegative integer"))
    }

    fn text(&self, key: &str) -> Result<&str> {
        self.cursor[key]
            .as_str()
            .ok_or_else(|| invalid("expected a string"))
    }
}

/// Translate checked source bytes into linked indexes for one completed part.
pub trait Adapter {
    /// The accepted input profile.
    fn input_schema(&self) -> &str;
    /// The versioned index format.
    fn translation(&self) -> &str;
    /// Consume the complete part and return its stored index roots and cursor.
    fn derive(&self, store: &Store, data: &[u8]) -> Result<Projection>;
}

/// The portable history v1 envelope, retained separately from the CAS.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
pub struct Manifest {
    /// Envelope version.
    pub schema: String,
    /// Source pin recorded at import.
    pub source: Source,
    /// The adapter's input profile.
    pub input_schema: String,
    /// The adapter's versioned output format.
    pub translation: String,
    /// Raw BLAKE3 CID of the retained bytes.
    pub raw_root: String,
    /// Produced index roots and completed-part cursor.
    pub derived: Projection,
}

impl Manifest {
    const SCHEMA: &str = "covalence.history/v1";

    /// Validate the envelope and, for a known translation, its roots and cursor.
    pub fn validate(&self) -> Result<()> {
        if self.schema != Self::SCHEMA {
            return Err(invalid("unsupported history manifest"));
        }
        self.source.validate()?;
        let raw = self.raw_root.parse::<Link>().map_err(invalid)?;
        if raw.format() != Format::BLAKE3 {
            return Err(invalid("expected a raw BLAKE3 root"));
        }
        let d = &self.derived;
        for cid in d.roots.values() {
            cid.parse::<Cid64>().map_err(invalid)?;
        }
        if !d.cursor.as_object().is_some_and(|c| {
            c.values()
                .all(|v| v.is_i64() || v.is_u64() || v.is_string())
        }) {
            return Err(invalid("expected string or integer cursor fields"));
        }
        match self.translation.as_str() {
            commoncrawl::CommonCrawl::TRANSLATION => commoncrawl::validate(&self.input_schema, d),
            wikipedia::Wikipedia::TRANSLATION => wikipedia::validate(&self.input_schema, d),
            osm::Osm::TRANSLATION => osm::validate(&self.input_schema, d),
            osm::OsmHistory::TRANSLATION => osm::validate_history(&self.input_schema, d),
            _ => Ok(()),
        }
    }

    fn check(&self, translation: &str) -> Result<()> {
        self.validate()?;
        if self.translation != translation {
            return Err(invalid("wrong history translation"));
        }
        Ok(())
    }
}

/// Check the source pin, retain the bytes and index a complete part.
///
/// A failed translation can leave stored blocks without a manifest.
pub fn load(
    store: &Store,
    source: &Source,
    adapter: &impl Adapter,
    data: &[u8],
) -> Result<Manifest> {
    source.check(data)?;
    let raw = put(store, data)?;
    let m = Manifest {
        schema: Manifest::SCHEMA.to_owned(),
        source: source.clone(),
        input_schema: adapter.input_schema().to_owned(),
        translation: adapter.translation().to_owned(),
        raw_root: raw.to_string(),
        derived: adapter.derive(store, data)?,
    };
    m.validate()?;
    Ok(m)
}

/// Replay a trusted part in memory and verify every reachable derived block.
///
/// Replay never writes to the supplied store. Scratch space must hold the projection.
pub fn verify(store: &Store, source: &Source, adapter: &impl Adapter, m: &Manifest) -> Result<()> {
    m.validate()?;
    source.validate()?;
    if source != &m.source {
        return Err(invalid("manifest source differs from pin"));
    }
    let raw = required(store, m.raw_root.parse().map_err(invalid)?, "raw block")?;
    let scratch = MemoryCas::default().into_dyn();
    if load(&scratch, source, adapter, &raw)? != *m {
        return Err(invalid("manifest differs from replay"));
    }
    verify_derived(store, &m.derived)
}

fn verify_derived(store: &Store, d: &Projection) -> Result<()> {
    use covalence_cas_client::{BlockWalk, WalkError};
    fn error(e: WalkError) -> Error {
        match e {
            WalkError::Missing { cid } => invalid(format!("missing derived block: {cid}")),
            WalkError::Cas { source } => source.into(),
            other => invalid(other),
        }
    }
    let mut walk = BlockWalk::new(usize::MAX, u64::MAX);
    for cid in d.roots.values() {
        walk.add_root(cid.parse().map_err(invalid)?)
            .map_err(error)?;
    }
    while walk.next_block(store.as_ref()).map_err(error)?.is_some() {}
    Ok(())
}

fn required(store: &Store, cid: Link, kind: &str) -> Result<Bytes> {
    store
        .get_fact(&cid.into())?
        .map(|f| f.bytes().clone())
        .ok_or_else(|| invalid(format!("missing {kind}: {cid}")))
}

fn block(store: &Store, cid: Link) -> Result<Bytes> {
    required(store, cid, "block")
}

fn put(store: &Store, data: &[u8]) -> Result<Link> {
    Ok(covalence_cas_client::put_verified(store.as_ref(), Bytes::copy_from_slice(data))?.into())
}

fn record(store: &Store, value: &Value) -> Result<Link> {
    Ok(store.put_bdasl(value.encode().map_err(invalid)?.into())?)
}

fn map(store: &Store, mut rows: Vec<(Bytes, Value)>) -> Result<Link> {
    rows.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(Map::build(store.clone(), rows)?.root())
}

fn rows(store: &Store, root: Link) -> Result<Vec<(Bytes, Value)>> {
    Ok(Map::open(store.clone(), root)
        .range((Bound::<&[u8]>::Unbounded, Bound::Unbounded))?
        .collect::<std::result::Result<_, _>>()?)
}

fn get(store: &Store, root: Link, key: &[u8]) -> Result<Option<Value>> {
    Ok(Map::open(store.clone(), root).get(key)?)
}

fn timestamp(text: &str) -> Result<()> {
    let valid = text.len() == 20
        && text.starts_with(|c: char| c.is_ascii_digit())
        && !text.starts_with("0000")
        && !text.ends_with(":60Z")
        && chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%SZ")
            .is_ok_and(|date| date.format("%Y-%m-%dT%H:%M:%SZ").to_string() == text);
    if !valid {
        return Err(invalid("expected whole-second UTC timestamp"));
    }
    Ok(())
}

enum Compression {
    Gzip,
    Zlib { limit: usize },
}

impl Compression {
    const LIMIT: usize = 32 << 20;
}

fn inflate(mut data: &[u8], mode: Compression) -> Result<Vec<u8>> {
    use flate2::bufread::{GzDecoder, ZlibDecoder};
    let mut output = Vec::new();
    let limit = match mode {
        Compression::Gzip => Compression::LIMIT,
        Compression::Zlib { limit } => limit.min(Compression::LIMIT),
    };
    let read = limit as u64 + 1;
    match mode {
        Compression::Gzip => GzDecoder::new(&mut data)
            .take(read)
            .read_to_end(&mut output),
        Compression::Zlib { .. } => ZlibDecoder::new(&mut data)
            .take(read)
            .read_to_end(&mut output),
    }
    .map_err(invalid)?;
    if output.len() > limit || !data.is_empty() {
        return Err(invalid("oversize or trailing compressed bytes"));
    }
    Ok(output)
}
