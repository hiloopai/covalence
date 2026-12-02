use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
};

use covalence_cas_prolly::Map;
use covalence_cas_trait::{Cas, GetExt};
use covalence_lib_cid::{Codec, Fact, HashFn};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_sqlite_cas::verify::Manifest;
use covalence_wasm_analyzer::{
    AnalyzerSpec, BlockId, CasAnalyzerRegistry, CasDrislAnalyzerRegistry, Database, ExecOutcome,
    FuelProfile, MemoIndex, TaskGraphRunner, TaskGraphStatus, WasmRuntime,
};

use crate::{
    elf, records, sqlite_db,
    validate::{self, BuiltinSmtVerifier, SmtSolver, Validation, Verdict},
};

/// Failure to read artifacts, validate code or publish formalization records.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A required block is missing.
    #[error("missing block {0}")]
    Missing(BlockId),
    /// The artifact could not be read as ELF.
    #[error("invalid ELF: {0}")]
    InvalidElf(String),
    /// An artifact tree row has an unsupported key or value.
    #[error("invalid artifact tree entry")]
    InvalidTree,
    /// An analyzer runtime or memo operation failed.
    #[error("analyzer failed: {0:?}")]
    Analyzer(ExecOutcome),
    /// The shared pipeline state is unavailable after a panic.
    #[error("pipeline state lock poisoned")]
    Lock,
    /// A value exceeds SQLite's signed integer range.
    #[error("SQLite integer overflow")]
    IntegerOverflow,
    /// A storage operation failed.
    #[error(transparent)]
    Cas(#[from] covalence_cas_trait::Error),
    /// Bytes failed the content identity check.
    #[error(transparent)]
    Cid(#[from] covalence_lib_cid::Error),
    /// A DRISL record failed encoding.
    #[error(transparent)]
    Drisl(#[from] covalence_lib_dasl::Error),
    /// A Prolly operation failed.
    #[error(transparent)]
    Prolly(#[from] covalence_cas_prolly::Error),
    /// An object-index operation failed.
    #[error(transparent)]
    Index(#[from] covalence_cas_object_index::Error),
    /// An assembly record failed verification.
    #[error(transparent)]
    Assembly(#[from] covalence_cas_object_index::assembly::AssemblyError),
    /// SQLite rejected an operation.
    #[error(transparent)]
    Sqlite(#[from] covalence_lib_sqlite::Error),
    /// The chunk record does not bind the requested database to its verification metadata.
    #[error("invalid SQLite chunk record {0}")]
    InvalidManifest(BlockId),
    /// Chunk verification metadata could not be generated.
    #[error(transparent)]
    Manifest(#[from] covalence_sqlite_cas::Error),
    /// Local database file I/O failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The checked-in analyzer failed to parse.
    #[error(transparent)]
    Wat(#[from] wat::Error),
}

/// The number of artifacts, functions and validation results.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SummaryCounts {
    /// ELF artifacts.
    pub artifacts: usize,
    /// Extracted functions.
    pub functions: usize,
    /// Resolved and unresolved static call edges.
    pub call_edges: usize,
    /// Proved validation obligations.
    pub proved: usize,
    /// Refuted validation obligations.
    pub refuted: usize,
    /// Deferred validation obligations.
    pub deferred: usize,
}

/// The immutable outputs of a formalization run.
#[derive(Clone, Debug)]
pub struct FormalizeReport {
    /// Graph record pointers for this tree.
    pub status: TaskGraphStatus,
    /// The raw SQLite database.
    pub database_cid: BlockId,
    /// Digests that authenticate database ranges.
    pub chunk_manifest: Manifest,
    /// The persisted record binding the database to its chunk manifest.
    pub chunk_manifest_cid: BlockId,
    /// The object index snapshot with graph relations.
    pub object_index_cid: BlockId,
    /// The claim binding the assembly, tree and validation summary.
    pub assembly_claim_cid: BlockId,
    /// Counts of emitted rows and validation results.
    pub summary_counts: SummaryCounts,
    /// Runtime invocations performed during this call.
    pub wasm_executions: u64,
}

pub(crate) struct PipelineStore(pub Arc<dyn Cas>);

impl PipelineStore {
    pub fn read(&self, cid: BlockId) -> Result<Bytes, Error> {
        self.0
            .get_fact(&cid.into())?
            .map(|fact| fact.bytes().clone())
            .ok_or(Error::Missing(cid))
    }

    fn put(&self, codec: Codec, bytes: Bytes) -> Result<BlockId, Error> {
        let cid = BlockId::of(codec, HashFn::Blake3, &bytes);
        let key = cid.into();
        let returned = self.0.put_fact(Fact::new(key, bytes)?)?;
        if !returned.same_multihash(&key) {
            return Err(covalence_cas_trait::Error::Mismatch.into());
        }
        Ok(cid)
    }

    pub fn raw(&self, bytes: Bytes) -> Result<BlockId, Error> {
        self.put(Codec::Raw, bytes)
    }

    pub fn encoded_record(&self, bytes: Vec<u8>) -> Result<BlockId, Error> {
        self.put(Codec::Drisl, bytes.into())
    }

    pub fn value(&self, value: &Value) -> Result<BlockId, Error> {
        self.encoded_record(value.encode()?)
    }
}

pub(crate) fn record<const N: usize>(schema: &str, fields: [(&str, Value); N]) -> Value {
    Value::Map(
        fields
            .into_iter()
            .chain([("$type", Value::String(schema.into()))])
            .map(|(key, value)| (key.into(), value))
            .collect(),
    )
}

pub(crate) fn integer(value: u64) -> Value {
    i64::try_from(value).map_or_else(
        |_| Value::Bytes(value.to_be_bytes().to_vec().into()),
        Value::Integer,
    )
}

struct State {
    db: Database,
    validations: HashMap<BlockId, Arc<Validation>>,
    reports: BTreeMap<BlockId, FormalizeReport>,
}

/// Formalize pinned artifact trees using a shared analyzer runtime and memo index.
pub struct FormalizePipeline {
    store: PipelineStore,
    analyzer: AnalyzerSpec,
    solver: Arc<dyn SmtSolver>,
    state: Mutex<State>,
}

impl FormalizePipeline {
    /// Register the extent analyzer and configure the built-in solver.
    pub fn new(
        cas: Arc<dyn Cas>,
        runtime: Arc<WasmRuntime>,
        memo: Arc<MemoIndex>,
    ) -> Result<Self, Error> {
        Self::with_solver(cas, runtime, memo, Arc::new(BuiltinSmtVerifier))
    }

    /// Register the extent analyzer and configure a caller-supplied solver.
    pub fn with_solver(
        cas: Arc<dyn Cas>,
        runtime: Arc<WasmRuntime>,
        memo: Arc<MemoIndex>,
        solver: Arc<dyn SmtSolver>,
    ) -> Result<Self, Error> {
        let store = PipelineStore(cas);
        let module = store.raw(wat::parse_str(include_str!("extent.wat"))?.into())?;
        let registry = CasDrislAnalyzerRegistry::new(store.0.clone());
        let descriptor = registry
            .register(AnalyzerSpec {
                module,
                profile: FuelProfile::default(),
            })
            .map_err(Error::Analyzer)?;
        let analyzer = registry.resolve(descriptor).map_err(Error::Analyzer)?;
        let db = Database::new(runtime, store.0.clone(), memo);
        Ok(Self {
            store,
            analyzer,
            solver,
            state: Mutex::new(State {
                db,
                validations: HashMap::new(),
                reports: BTreeMap::new(),
            }),
        })
    }

    /// Build a deterministic SQLite database and publish graphs and evidence.
    pub fn formalize_tree(&self, tree: BlockId) -> Result<FormalizeReport, Error> {
        let mut state = self.state.lock().map_err(|_| Error::Lock)?;
        if let Some(report) = state.reports.get(&tree) {
            let mut report = report.clone();
            report.wasm_executions = 0;
            return Ok(report);
        }
        let previous = state.db.wasm_exec_count();
        let map = Map::open(self.store.0.clone(), tree);
        let artifacts = map
            .range(..)?
            .map(|row| {
                let (path, value) = row?;
                let path = std::str::from_utf8(&path)
                    .map_err(|_| Error::InvalidTree)?
                    .to_owned();
                let Value::Link(cid) = value else {
                    return Err(Error::InvalidTree);
                };
                elf::extract(&self.store, path, cid)
            })
            .collect::<Result<Vec<_>, Error>>()?;
        let mut counts = SummaryCounts {
            artifacts: artifacts.len(),
            ..SummaryCounts::default()
        };
        let mut tasks = Vec::new();
        for artifact in &artifacts {
            let calls = call_constraints(artifact);
            let mut rows = Vec::new();
            for (function, calls) in artifact.functions.iter().zip(&calls) {
                let key = function.ir;
                let validation = if let Some(cached) = state.validations.get(&key) {
                    cached.clone()
                } else {
                    let validation = Arc::new(validate::validate(
                        &self.store,
                        &state.db,
                        self.analyzer,
                        artifact,
                        function,
                        calls,
                        &*self.solver,
                    )?);
                    state.validations.insert(key, validation.clone());
                    validation
                };
                counts.functions += 1;
                counts.call_edges += function.edges.len();
                match validation.status {
                    Verdict::Proved => counts.proved += 1,
                    Verdict::Refuted => counts.refuted += 1,
                    Verdict::Deferred => counts.deferred += 1,
                }
                rows.push(validation);
            }
            tasks.push(rows);
        }
        let database = sqlite_db::build(&self.store, tree, &artifacts, &tasks)?;
        let graphs = records::publish(&self.store, tree, &database, &artifacts, &tasks, counts)?;
        let report = FormalizeReport {
            status: graphs.status,
            database_cid: database.cid,
            chunk_manifest: database.manifest,
            chunk_manifest_cid: database.manifest_cid,
            object_index_cid: graphs.index,
            assembly_claim_cid: graphs.claim,
            summary_counts: counts,
            wasm_executions: state.db.wasm_exec_count() - previous,
        };
        state.reports.insert(tree, report.clone());
        Ok(report)
    }
}

impl TaskGraphRunner for FormalizePipeline {
    type Error = Error;

    fn run_tree(&self, tree: BlockId) -> Result<TaskGraphStatus, Self::Error> {
        Ok(self.formalize_tree(tree)?.status)
    }
}

pub(crate) struct CallConstraints {
    pub rank: Option<usize>,
    pub local_targets: Vec<Option<usize>>,
}

fn call_constraints(artifact: &elf::Artifact) -> Vec<CallConstraints> {
    let locations = artifact.locations();
    let mut outgoing = vec![0usize; artifact.functions.len()];
    let mut callers = vec![Vec::new(); artifact.functions.len()];
    let links: Vec<Vec<_>> = artifact
        .functions
        .iter()
        .enumerate()
        .map(|(index, function)| {
            function
                .edges
                .iter()
                .filter_map(|edge| {
                    let target = edge.target.local(&locations)?;
                    outgoing[index] += 1;
                    callers[target].push(index);
                    Some(target)
                })
                .collect()
        })
        .collect();
    let mut ranks = vec![0usize; artifact.functions.len()];
    let mut work: Vec<_> = outgoing
        .iter()
        .enumerate()
        .filter_map(|(index, &count)| (count == 0).then_some(index))
        .collect();
    while let Some(index) = work.pop() {
        for &caller in &callers[index] {
            ranks[caller] = ranks[caller].max(ranks[index] + 1);
            outgoing[caller] -= 1;
            if outgoing[caller] == 0 {
                work.push(caller);
            }
        }
    }
    let rank = |index: usize| (outgoing[index] == 0).then_some(ranks[index]);
    links
        .into_iter()
        .enumerate()
        .map(|(index, targets)| CallConstraints {
            rank: rank(index),
            local_targets: targets.into_iter().map(rank).collect(),
        })
        .collect()
}
