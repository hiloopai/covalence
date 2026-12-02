//! Versioned interfaces for mapping E5’s core Wasm execution onto E6.

use covalence_lib_data::Bytes;

use crate::{BlockId, FuelProfile};

/// The schema identifier for E6 call graph records.
pub const CALL_GRAPH_SCHEMA: &str = "vc.cov.sqlite.callgraph.v1";
/// The schema identifier for E6 task graph status records.
pub const TASK_GRAPH_SCHEMA: &str = "vc.cov.sqlite.taskgraph.v1";

/// The registered module and limits selected for an analyzer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnalyzerSpec {
    /// CAS CID of the registered module.
    pub module: BlockId,
    /// Execution budgets fixed by registration.
    pub profile: FuelProfile,
}

/// Resolve a registered analyzer by its immutable descriptor CID.
pub trait CasAnalyzerRegistry {
    /// Registry lookup error.
    type Error;

    /// Look up the module and limits recorded by the descriptor.
    fn resolve(&self, descriptor: BlockId) -> Result<AnalyzerSpec, Self::Error>;
}

/// A guest invocation's verified blob resource in the component-boundary adapter.
pub trait WitCasBlobHandle {
    /// Failure to read the resource.
    type Error;

    /// Return the CID bound to this handle.
    fn cid(&self) -> BlockId;
    /// Return the verified size in bytes.
    fn len(&self) -> u64;
    /// Return whether the blob is empty.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Read the exact interval or return an error.
    fn read(&self, offset: u64, len: u32) -> Result<Bytes, Self::Error>;
}

/// Open blobs for exact range reads authenticated to their pinned CID.
pub trait RangeVerifiedBlobSource {
    /// Verified blob resource retained for the invocation.
    type Handle: WitCasBlobHandle<Error = Self::Error>;
    /// Failure to verify or read the blob.
    type Error;

    /// Open a resource whose reads are checked against the CID.
    fn open(&self, cid: BlockId) -> Result<Self::Handle, Self::Error>;
}

/// CAS result pointers produced by one E6 tree analysis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskGraphStatus {
    /// Analyzed artifact tree CID.
    pub tree: BlockId,
    /// CID of the call graph record.
    pub call_graph: BlockId,
    /// CID of the task graph status record.
    pub task_graph: BlockId,
}

/// Produce and index graph records for a pinned artifact tree.
pub trait TaskGraphRunner {
    /// Failure to analyze the tree or publish its graph records.
    type Error;

    /// Publish the canonical CAS records and index their CIDs in ObjectIndex.
    fn run_tree(&self, tree: BlockId) -> Result<TaskGraphStatus, Self::Error>;
}
