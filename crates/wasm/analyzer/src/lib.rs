#![doc = include_str!("../README.md")]
#![deny(missing_docs, unsafe_code)]

use covalence_cas_trait::{Cas, GetExt};
use covalence_lib_cid::{Bdasl, Cid, Codec, Fact, HashFn};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

pub mod e6_iface;
pub mod guests;
mod memo;
mod runtime;
pub mod wit;
#[cfg(feature = "component-model")]
pub use wit_component::WitComponentHost;
#[cfg(feature = "component-model")]
mod wit_component;

pub use e6_iface::{
    AnalyzerSpec, CALL_GRAPH_SCHEMA, CasAnalyzerRegistry, TASK_GRAPH_SCHEMA, TaskGraphRunner,
    TaskGraphStatus,
};
pub use memo::*;
pub use runtime::*;

/// A raw or DRISL content identifier supported by the analyzer.
pub type BlockId = Cid<Bdasl>;

/// Instruction, linear memory, table and ABI output budgets for one run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FuelProfile {
    /// Maximum Wasmtime instruction fuel.
    pub fuel_limit: u64,
    /// Maximum bytes in linear memory.
    pub max_memory_bytes: usize,
    /// Maximum elements in a guest table.
    pub max_table_elements: u32,
    /// Maximum bytes accepted in one output.
    pub max_output_bytes: usize,
}

impl Default for FuelProfile {
    fn default() -> Self {
        Self {
            fuel_limit: 100_000,
            max_memory_bytes: 65_536,
            max_table_elements: 128,
            max_output_bytes: 4096,
        }
    }
}

impl FuelProfile {
    fn value(self) -> Value {
        Value::List(vec![
            Value::Bytes(self.fuel_limit.to_be_bytes().to_vec().into()),
            Value::Bytes((self.max_memory_bytes as u64).to_be_bytes().to_vec().into()),
            Value::Integer(self.max_table_elements.into()),
            Value::Bytes((self.max_output_bytes as u64).to_be_bytes().to_vec().into()),
        ])
    }
}

/// The ordered facts used and produced by a successful run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecWitness {
    /// Pinned core WebAssembly module.
    pub module_cid: BlockId,
    /// Pinned primary input.
    pub input_cid: BlockId,
    /// Additional blobs in first-open order, without duplicates.
    pub read_blobs: Vec<BlockId>,
    /// Execution budgets.
    pub fuel_profile: FuelProfile,
    /// Wasmtime instruction fuel used by the guest.
    pub fuel_consumed: u64,
    /// Pinned output bytes.
    pub output_cid: BlockId,
}

impl ExecWitness {
    fn value(&self) -> Value {
        record(
            "vc.cov.wasm.witness.v1",
            [
                ("module", Value::Link(self.module_cid)),
                ("input", Value::Link(self.input_cid)),
                (
                    "reads",
                    Value::List(self.read_blobs.iter().copied().map(Value::Link).collect()),
                ),
                ("profile", self.fuel_profile.value()),
                (
                    "fuel",
                    Value::Bytes(self.fuel_consumed.to_be_bytes().to_vec().into()),
                ),
                ("output", Value::Link(self.output_cid)),
            ],
        )
    }

    /// Encode the witness as canonical DRISL.
    pub fn encode(&self) -> Result<Vec<u8>, covalence_lib_dasl::Error> {
        self.value().encode()
    }
}

/// The result of a guest invocation or verified memo lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecOutcome {
    /// Guest output and its witness.
    Success {
        /// Raw BLAKE3 CID of the output.
        output_cid: BlockId,
        /// Guest output bytes.
        output_bytes: Bytes,
        /// Facts used to produce the output.
        witness: Box<ExecWitness>,
    },
    /// The guest exhausted instruction fuel.
    OutOfFuel {
        /// Configured instruction fuel ceiling.
        fuel_limit: u64,
    },
    /// The guest exceeded its linear memory limit.
    MemoryLimitExceeded {
        /// Configured byte ceiling.
        max_memory_bytes: usize,
    },
    /// A required blob was absent.
    MissingBlob {
        /// CID of the absent blob.
        cid: BlockId,
    },
    /// A required blob failed an integrity or record validation check.
    CorruptBlob {
        /// CID under which the blob was found.
        cid: BlockId,
    },
    /// Execution or its backing store failed.
    Trapped {
        /// Diagnostic for the caller.
        message: String,
    },
}

fn trapped(error: impl std::fmt::Display) -> ExecOutcome {
    ExecOutcome::Trapped {
        message: error.to_string(),
    }
}

fn read(cas: &dyn Cas, cid: BlockId) -> Result<Bytes, ExecOutcome> {
    use covalence_cas_trait::Error;
    match cas.get_fact(&cid.into()) {
        Ok(Some(fact)) => Ok(fact.bytes().clone()),
        Ok(None) => Err(ExecOutcome::MissingBlob { cid }),
        Err(Error::Mismatch | Error::Check { .. }) => Err(ExecOutcome::CorruptBlob { cid }),
        Err(error) => Err(trapped(error)),
    }
}

fn store(cas: &dyn Cas, codec: Codec, bytes: Bytes) -> Result<BlockId, ExecOutcome> {
    let id = BlockId::of(codec, HashFn::Blake3, &bytes);
    let key = id.into();
    let fact = Fact::new(key, bytes).map_err(trapped)?;
    if !cas.put_fact(fact).map_err(trapped)?.same_multihash(&key) {
        return Err(trapped("store returned a different digest for the block"));
    }
    Ok(id)
}

fn store_record(cas: &dyn Cas, value: &Value) -> Result<BlockId, ExecOutcome> {
    store(cas, Codec::Drisl, value.encode().map_err(trapped)?.into())
}

fn record<const N: usize>(schema: &str, fields: [(&str, Value); N]) -> Value {
    Value::Map(
        fields
            .into_iter()
            .chain([("$type", Value::String(schema.into()))])
            .map(|(key, value)| (key.into(), value))
            .collect(),
    )
}
