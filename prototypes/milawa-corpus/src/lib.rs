#![doc = include_str!("../README.md")]
#![deny(missing_docs)]
#![forbid(unsafe_code)]

mod arena;
mod corpus;
/// Records and reader contracts for a reflective proof checker.
pub mod e4_iface;
mod reader;
mod stages;

pub use arena::{Arena, Node, NodeId};
pub use corpus::{CorpusManifest, ingest, ingest_with_switches, verify_corpus};
pub use reader::{Event, EventFields, EventKind, Reader};
pub use stages::{
    EVENT_STAGES, EventStage, canonical_event_slice_order, classify_event_filename, classify_stage,
    ingest_stage_dir, ingest_stages, level_for_source_path,
};

use covalence_cas_trait::{Cas, GetExt};
use covalence_lib_cid::{Bdasl, Cid, Format};
use covalence_lib_dasl::Value;
use covalence_lib_error::snafu::Snafu;

/// A parsing, storage, or validation failure.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
pub enum Error {
    /// The input violates the supported reader grammar.
    #[snafu(display("input byte {offset}: {reason}"))]
    Syntax {
        /// Byte offset in the stream.
        offset: usize,
        /// Reader rule that failed.
        reason: &'static str,
    },
    /// A record or relationship violates its schema.
    #[snafu(display("invalid corpus: {reason}"))]
    Invalid {
        /// Schema rule that failed.
        reason: &'static str,
    },
    /// A referenced block is absent.
    #[snafu(display("missing block {cid}"))]
    Missing {
        /// Missing block name.
        cid: Cid<Bdasl>,
    },
    /// The store supplied a fact that fails its hash check.
    #[snafu(display("corrupt block or mismatched storage key: {source}"))]
    Corrupt {
        /// Underlying hash or key error.
        source: covalence_cas_trait::Error,
    },
    /// A store operation failed.
    #[snafu(display("{source}"))]
    Store {
        /// Underlying storage error.
        source: covalence_cas_trait::Error,
    },
    /// DRISL encoding or decoding failed.
    #[snafu(context(false), display("{source}"))]
    Codec {
        /// Underlying codec error.
        source: covalence_lib_dasl::Error,
    },
    /// A Prolly operation failed.
    #[snafu(display("{source}"))]
    Map {
        /// Underlying map error.
        source: covalence_cas_prolly::Error,
    },
    /// A typed set operation failed.
    #[snafu(display("{source}"))]
    Set {
        /// Underlying set error.
        source: covalence_cas_set::Error,
    },
    /// A file could not be read.
    #[snafu(display("{}: {source}", path.display()))]
    Io {
        /// Path of the file.
        path: std::path::PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// A canonical stage file is unreadable, malformed or out of place.
    #[snafu(display("stage {file}: {source}"))]
    Stage {
        /// Stage file name, such as `level2.events`.
        file: &'static str,
        /// The failure within that stage.
        source: Box<Error>,
    },
}

impl From<covalence_cas_trait::Error> for Error {
    fn from(source: covalence_cas_trait::Error) -> Self {
        use covalence_cas_trait::Error as CasError;
        match source {
            CasError::Check { .. } | CasError::Mismatch => Self::Corrupt { source },
            _ => Self::Store { source },
        }
    }
}

impl From<covalence_cas_prolly::Error> for Error {
    fn from(source: covalence_cas_prolly::Error) -> Self {
        use covalence_cas_prolly::Error as MapError;
        match source {
            MapError::Missing { cid } => Self::Missing { cid },
            MapError::Cas { source } => source.into(),
            _ => Self::Map { source },
        }
    }
}

impl From<covalence_cas_set::Error> for Error {
    fn from(source: covalence_cas_set::Error) -> Self {
        use covalence_cas_set::Error as SetError;
        match source {
            SetError::Missing { cid } => Self::Missing { cid },
            SetError::Store { source } => source.into(),
            SetError::Map { source } => source.into(),
            _ => Self::Set { source },
        }
    }
}

fn invalid(reason: &'static str) -> Error {
    Error::Invalid { reason }
}

fn put(cas: &dyn Cas, value: Value) -> Result<Cid<Bdasl>, Error> {
    let bytes = value.encode()?;
    put_bytes(cas, Format::DRISL_BLAKE3, bytes)
}

fn put_bytes(cas: &dyn Cas, format: Format, bytes: Vec<u8>) -> Result<Cid<Bdasl>, Error> {
    let cid = Cid::new(format, covalence_lib_cid::Blake3::of(&bytes).digest())
        .expect("BLAKE3 fits the DASL CID format");
    if !cas.put(bytes.into())?.same_multihash(&cid.into()) {
        return Err(invalid("store rekeyed a block"));
    }
    Ok(cid)
}

fn get(cas: &dyn Cas, cid: Cid<Bdasl>, format: Format) -> Result<covalence_lib_data::Bytes, Error> {
    if cid.format() != format {
        return Err(invalid("unexpected CID format"));
    }
    Ok(cas
        .get_fact(&cid.into())?
        .ok_or(Error::Missing { cid })?
        .bytes()
        .clone())
}

fn load(cas: &dyn Cas, cid: Cid<Bdasl>) -> Result<Value, Error> {
    Ok(Value::decode(&get(cas, cid, Format::DRISL_BLAKE3)?)?)
}

fn list(value: Value) -> Result<Vec<Value>, Error> {
    match value {
        Value::List(items) => Ok(items),
        _ => Err(invalid("expected list")),
    }
}

fn link(value: Value) -> Result<Cid<Bdasl>, Error> {
    match value {
        Value::Link(cid) => Ok(cid),
        _ => Err(invalid("expected link")),
    }
}

fn nat(value: Value) -> Result<u32, Error> {
    match value {
        Value::Integer(n) => u32::try_from(n).map_err(|_| invalid("expected u32")),
        _ => Err(invalid("expected u32")),
    }
}

fn num(n: u32) -> Value {
    Value::Integer(n.into())
}

fn string(value: Value) -> Result<String, Error> {
    match value {
        Value::String(text) => Ok(text),
        _ => Err(invalid("expected string")),
    }
}

fn record<const N: usize>(value: Value, tag: &str, fields: [&str; N]) -> Result<[Value; N], Error> {
    let Value::Map(mut map) = value else {
        return Err(invalid("expected record"));
    };
    if map.remove("$type") != Some(Value::String(tag.into())) || map.len() != N {
        return Err(invalid("unexpected record schema"));
    }
    let mut result = [const { Value::Null }; N];
    for (out, key) in result.iter_mut().zip(fields) {
        *out = map
            .remove(key)
            .ok_or_else(|| invalid("missing record field"))?;
    }
    Ok(result)
}
