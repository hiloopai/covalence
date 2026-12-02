#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

mod arena;
mod btree;
mod canonical;
mod checker;
mod corpus;
mod heap;
mod reader;
mod witness;
mod world;

pub use arena::{NodeId, OneBasedNodeId, SyntaxArena, SyntaxNode};
pub use btree::BTree;
pub use canonical::{Declaration, DeclarationKind, declaration};
pub use checker::{CheckerEpoch, Rule};
pub use corpus::{CorpusBuilder, CorpusManifest, Event, EventKind, LevelEpoch, ingest};
pub use heap::{Cell, CollectStats, Heap, HeapError, Ptr};
pub use reader::Reader;
pub use witness::{
    DependencyManifest, ProofAction, ProofActionOutcome, ProofActionResult, Recorder, Replay,
    Resolution, export_witness_car, replay_from_witness_car, run_proof_action,
};
pub use world::{
    DeclarationChange, DependencyCone, WorldCheckpoint, build_worlds, diff_dependency_cone,
};

use covalence_cas_trait::{Cas, GetExt};
use covalence_lib_cid::{Bdasl, Cid, Codec, Format, HashFn};
use covalence_lib_dasl::Value;
use covalence_lib_error::snafu::Snafu;

/// A parsing, storage or validation failure.
///
/// Proof-checking verdicts are not errors: see [`ProofActionOutcome`].
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The text violates the supported S-expression grammar.
    #[snafu(display("input byte {offset}: {reason}"))]
    Syntax {
        /// Byte offset in the input.
        offset: usize,
        /// The reader rule that failed.
        reason: &'static str,
    },
    /// A record, arena or relationship violates its schema.
    #[snafu(display("invalid Milawa data: {reason}"))]
    Invalid {
        /// The rule that failed.
        reason: &'static str,
    },
    /// A referenced block is absent from the store.
    #[snafu(display("missing block {cid}"))]
    Missing {
        /// The missing block.
        cid: Cid<Bdasl>,
    },
    /// A block's bytes do not hash to its CID.
    #[snafu(display("block {cid} does not match its CID"))]
    Corrupt {
        /// The requested block.
        cid: Cid<Bdasl>,
    },
    /// A store operation failed.
    #[snafu(display("{source}"))]
    Store {
        /// The store failure.
        source: covalence_cas_trait::Error,
    },
    /// DRISL encoding or decoding failed.
    #[snafu(context(false), display("{source}"))]
    Codec {
        /// The codec failure.
        source: covalence_lib_dasl::Error,
    },
    /// A Prolly map operation failed.
    #[snafu(display("{source}"))]
    Map {
        /// The map failure.
        source: covalence_cas_prolly::Error,
    },
    /// A typed set operation failed.
    #[snafu(display("{source}"))]
    Set {
        /// The set failure.
        source: covalence_cas_set::Error,
    },
    /// A CAR archive could not be written or read.
    #[snafu(context(false), display("{source}"))]
    Car {
        /// The archive failure.
        source: covalence_cas_car::Error,
    },
}

impl From<covalence_cas_trait::Error> for Error {
    fn from(source: covalence_cas_trait::Error) -> Self {
        Self::Store { source }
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

type Id = Cid<Bdasl>;

fn arena_count(n: usize) -> Result<u32, Error> {
    u32::try_from(n).map_err(|_| invalid("count exceeds u32"))
}

fn invalid(reason: &'static str) -> Error {
    Error::Invalid { reason }
}

/// The CID of `bytes` under `format`, if it names a BLAKE3 DASL format.
fn cid_of(format: Format, bytes: &[u8]) -> Id {
    let codec = if format == Format::BLAKE3 {
        Codec::Raw
    } else {
        Codec::Drisl
    };
    Cid::<Bdasl>::of(codec, HashFn::Blake3, bytes)
}

fn put_bytes(cas: &dyn Cas, format: Format, bytes: Vec<u8>) -> Result<Id, Error> {
    let cid = cid_of(format, &bytes);
    if !cas.put(bytes.into())?.same_multihash(&cid.into()) {
        return Err(invalid("the store keyed a block under another hash"));
    }
    Ok(cid)
}

fn put(cas: &dyn Cas, value: &Value) -> Result<Id, Error> {
    put_bytes(cas, Format::DRISL_BLAKE3, value.encode()?)
}

fn get(cas: &dyn Cas, cid: Id, format: Format) -> Result<covalence_lib_data::Bytes, Error> {
    if cid.format() != format {
        return Err(invalid("unexpected CID format"));
    }
    match cas.get_fact(&cid.into()) {
        Ok(Some(fact)) => Ok(fact.bytes().clone()),
        Ok(None) => Err(Error::Missing { cid }),
        Err(covalence_cas_trait::Error::Check { .. } | covalence_cas_trait::Error::Mismatch) => {
            Err(Error::Corrupt { cid })
        }
        Err(source) => Err(Error::Store { source }),
    }
}

fn load(cas: &dyn Cas, cid: Id) -> Result<Value, Error> {
    Ok(Value::decode(&get(cas, cid, Format::DRISL_BLAKE3)?)?)
}

fn list(value: Value) -> Result<Vec<Value>, Error> {
    match value {
        Value::List(items) => Ok(items),
        _ => Err(invalid("expected list")),
    }
}

fn link(value: Value) -> Result<Id, Error> {
    match value {
        Value::Link(cid) => Ok(cid),
        _ => Err(invalid("expected link")),
    }
}

fn optional_link(value: Value) -> Result<Option<Id>, Error> {
    match value {
        Value::Null => Ok(None),
        other => link(other).map(Some),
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

/// A record with exactly `fields` besides `$type`, which must be `tag`.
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
