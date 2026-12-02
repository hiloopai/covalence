use std::{
    collections::{BTreeMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use covalence_cas_prolly::Map;
use salsa::Setter;

use crate::*;

/// A successful or failed analysis returned by the memoized query.
pub type MemoizedOutcome = ExecOutcome;

/// A CAS-backed index from canonical query keys to memo records.
///
/// Keep the root CID in trusted job state to reopen the index in another
/// process. Share one index among writers in a process.
pub struct MemoIndex(Mutex<Map>);

impl MemoIndex {
    /// Store an empty index in CAS.
    pub fn new(cas: Arc<dyn Cas>) -> Result<Self, covalence_cas_prolly::Error> {
        let root = Map::empty(cas.clone())?.root();
        Ok(Self::open(cas, root))
    }

    /// Open a previously published root from trusted job state.
    pub fn open(cas: Arc<dyn Cas>, root: BlockId) -> Self {
        Self(Mutex::new(Map::open_read_through(cas, root)))
    }

    /// Get the current immutable index root for checkpointing.
    pub fn root(&self) -> BlockId {
        self.0.lock().unwrap().root()
    }

    fn get(&self, key: BlockId) -> Result<Option<BlockId>, ExecOutcome> {
        let map = self.0.lock().unwrap().clone();
        match map
            .get(&key.to_bytes())
            .map_err(|error| map_failure(error, map.root()))?
        {
            None => Ok(None),
            Some(Value::Link(cid)) if cid.format() == covalence_lib_cid::Format::DRISL_BLAKE3 => {
                Ok(Some(cid))
            }
            _ => Err(ExecOutcome::CorruptBlob { cid: map.root() }),
        }
    }

    fn insert(&self, key: BlockId, record: BlockId) -> Result<(), ExecOutcome> {
        let mut map = self.0.lock().unwrap();
        *map = map
            .insert(key.to_bytes().to_vec().into(), Value::Link(record))
            .map_err(|error| map_failure(error, map.root()))?;
        Ok(())
    }
}

fn map_failure(error: covalence_cas_prolly::Error, root: BlockId) -> ExecOutcome {
    use covalence_cas_prolly::Error;
    match error {
        Error::Malformed { cid } => ExecOutcome::CorruptBlob { cid },
        Error::Missing { cid } => ExecOutcome::MissingBlob { cid },
        Error::Cas {
            source: covalence_cas_trait::Error::Mismatch | covalence_cas_trait::Error::Check { .. },
        } => ExecOutcome::CorruptBlob { cid: root },
        _ => trapped(error),
    }
}

/// Inputs and services read by the tracked analysis queries.
#[salsa::db]
trait AnalysisDb: salsa::Database {
    /// Return the engine and linked template cache.
    fn runtime(&self) -> &WasmRuntime;
    /// Return the backing CAS.
    fn cas(&self) -> &Arc<dyn Cas>;
    /// Return the durable memo index.
    fn memo(&self) -> &MemoIndex;
    /// Count calls that reach the runtime.
    fn count_execution(&self);
}

// Only queries that saw a CAS failure depend on this input.
#[salsa::input(singleton)]
struct CasRefresh {
    epoch: u64,
}

/// A Salsa database with a pooled runtime and CAS-backed success memos.
#[salsa::db]
#[derive(Clone)]
pub struct Database {
    storage: salsa::Storage<Self>,
    runtime: Arc<WasmRuntime>,
    cas: Arc<dyn Cas>,
    memo: Arc<MemoIndex>,
    executions: Arc<AtomicU64>,
}

impl Database {
    /// Start with an empty Salsa cache over the supplied CAS and memo index.
    ///
    /// The memo index must address the supplied store.
    pub fn new(runtime: Arc<WasmRuntime>, cas: Arc<dyn Cas>, memo: Arc<MemoIndex>) -> Self {
        let database = Self {
            storage: salsa::Storage::default(),
            runtime,
            cas,
            memo,
            executions: Arc::default(),
        };
        CasRefresh::new(&database, 0);
        database
    }

    /// Recheck failed queries after the backing CAS becomes available or is repaired.
    ///
    /// Call this after restoring missing blocks or recovering from backend errors.
    /// Successful memos remain reusable for their pinned inputs.
    pub fn refresh_cas(&mut self) {
        let refresh = CasRefresh::get(self);
        let next = refresh.epoch(self).wrapping_add(1);
        refresh.set_epoch(self).to(next);
    }

    /// Count runtime invocations across clones of this database.
    pub fn wasm_exec_count(&self) -> u64 {
        self.executions.load(Ordering::Relaxed)
    }
}

#[salsa::db]
impl salsa::Database for Database {}

#[salsa::db]
impl AnalysisDb for Database {
    fn runtime(&self) -> &WasmRuntime {
        &self.runtime
    }
    fn cas(&self) -> &Arc<dyn Cas> {
        &self.cas
    }
    fn memo(&self) -> &MemoIndex {
        &self.memo
    }
    fn count_execution(&self) {
        self.executions.fetch_add(1, Ordering::Relaxed);
    }
}

/// Stable Salsa handle for one artifact's analysis inputs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct AnalysisInput(AnalysisFields);

#[salsa::input]
struct AnalysisFields {
    #[returns(copy)]
    module_cid: BlockId,
    #[returns(copy)]
    input_cid: BlockId,
    #[returns(copy)]
    profile: FuelProfile,
}

impl AnalysisInput {
    /// Register an artifact with the supplied module, input and budgets.
    pub fn new(db: &Database, module: BlockId, input: BlockId, profile: FuelProfile) -> Self {
        Self(AnalysisFields::new(db, module, input, profile))
    }

    /// Change the pinned input while retaining the artifact's Salsa identity.
    pub fn set_input_cid(self, db: &mut Database, input: BlockId) {
        self.0.set_input_cid(db).to(input);
    }
}

/// Stable Salsa handle for a Prolly-indexed collection of artifacts.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ArtifactTree(TreeFields);

#[salsa::input]
struct TreeFields {
    #[returns(copy)]
    root_cid: BlockId,
    #[returns(ref)]
    entries: BTreeMap<Bytes, AnalysisInput>,
}

impl ArtifactTree {
    /// Register a Prolly root with a matching set of stable analysis handles.
    pub fn new(db: &Database, root: BlockId, entries: BTreeMap<Bytes, AnalysisInput>) -> Self {
        Self(TreeFields::new(db, root, entries))
    }

    /// Change the root after editing a pinned artifact.
    pub fn set_root_cid(self, db: &mut Database, root: BlockId) {
        self.0.set_root_cid(db).to(root);
    }
}

#[derive(Clone, Copy)]
struct Request {
    module: BlockId,
    input: BlockId,
    profile: FuelProfile,
}

impl Request {
    fn key_value(self) -> Value {
        Value::List(vec![
            Value::Link(self.module),
            Value::Link(self.input),
            self.profile.value(),
        ])
    }

    fn decode_witness(self, bytes: &[u8]) -> Option<ExecWitness> {
        let Value::Map(mut fields) = Value::decode(bytes).ok()? else {
            return None;
        };
        let Value::List(reads) = fields.remove("reads")? else {
            return None;
        };
        let Value::Link(output_cid) = fields.remove("output")? else {
            return None;
        };
        if output_cid.format() != covalence_lib_cid::Format::BLAKE3 {
            return None;
        }
        let Value::Bytes(fuel) = fields.remove("fuel")? else {
            return None;
        };
        let fuel_consumed = u64::from_be_bytes((&*fuel).try_into().ok()?);
        if fuel_consumed > self.profile.fuel_limit {
            return None;
        }
        let mut seen = HashSet::new();
        let read_blobs = reads
            .into_iter()
            .map(|value| match value {
                Value::Link(cid) if seen.insert(cid) => Some(cid),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        let witness = ExecWitness {
            module_cid: self.module,
            input_cid: self.input,
            read_blobs,
            fuel_profile: self.profile,
            fuel_consumed,
            output_cid,
        };
        (witness.encode().ok()?.as_slice() == bytes).then_some(witness)
    }
}

fn memo_record(key: BlockId, witness: BlockId) -> Value {
    record(
        "vc.cov.wasm.memo.v1",
        [("key", Value::Link(key)), ("witness", Value::Link(witness))],
    )
}

fn lookup(
    cas: &dyn Cas,
    request: Request,
    key: BlockId,
    memo: BlockId,
) -> Result<ExecOutcome, ExecOutcome> {
    let corrupt = || ExecOutcome::CorruptBlob { cid: memo };
    let bytes = read(cas, memo)?;
    let Value::Map(fields) = Value::decode(&bytes).map_err(|_| corrupt())? else {
        return Err(corrupt());
    };
    let Some(Value::Link(witness_cid)) = fields.get("witness") else {
        return Err(corrupt());
    };
    if witness_cid.format() != covalence_lib_cid::Format::DRISL_BLAKE3
        || memo_record(key, *witness_cid)
            .encode()
            .map_err(trapped)?
            .as_slice()
            != &*bytes
    {
        return Err(corrupt());
    }
    let key_bytes = read(cas, key)?;
    if request.key_value().encode().map_err(trapped)?.as_slice() != key_bytes.as_ref() {
        return Err(ExecOutcome::CorruptBlob { cid: key });
    }
    let witness = request
        .decode_witness(&read(cas, *witness_cid)?)
        .ok_or(ExecOutcome::CorruptBlob { cid: *witness_cid })?;
    let output_cid = witness.output_cid;
    let output_bytes = read(cas, output_cid)?;
    if output_bytes.len() > request.profile.max_output_bytes {
        return Err(ExecOutcome::CorruptBlob { cid: *witness_cid });
    }
    for cid in [request.module, request.input]
        .into_iter()
        .chain(witness.read_blobs.iter().copied())
    {
        read(cas, cid)?;
    }
    Ok(ExecOutcome::Success {
        output_cid,
        output_bytes,
        witness: Box::new(witness),
    })
}

fn analyze(db: &dyn AnalysisDb, request: Request) -> Result<ExecOutcome, ExecOutcome> {
    let key_value = request.key_value();
    let key = key_value.cid().map_err(trapped)?;
    let cas = db.cas();
    if let Some(cid) = db.memo().get(key)? {
        return lookup(&**cas, request, key, cid);
    }
    db.count_execution();
    let outcome = db
        .runtime()
        .execute(cas.clone(), request.module, request.input, request.profile);
    if let ExecOutcome::Success {
        output_bytes,
        witness,
        ..
    } = &outcome
    {
        store(&**cas, Codec::Raw, output_bytes.clone())?;
        let witness_cid = store_record(&**cas, &witness.value())?;
        store_record(&**cas, &key_value)?;
        let memo = store_record(&**cas, &memo_record(key, witness_cid))?;
        db.memo().insert(key, memo)?;
    }
    Ok(outcome)
}

/// Analyze one artifact, consulting Salsa and the verified CAS memo index.
pub fn run_analyzer(db: &Database, input: AnalysisInput) -> &MemoizedOutcome {
    run_tracked(db, input.0)
}

#[salsa::tracked]
fn run_tracked(db: &dyn AnalysisDb, input: AnalysisFields) -> MemoizedOutcome {
    let request = Request {
        module: input.module_cid(db),
        input: input.input_cid(db),
        profile: input.profile(db),
    };
    let result = analyze(db, request).unwrap_or_else(|outcome| outcome);
    if retry_after_refresh(&result) {
        CasRefresh::get(db).epoch(db);
    }
    result
}

fn retry_after_refresh(outcome: &ExecOutcome) -> bool {
    matches!(
        outcome,
        ExecOutcome::MissingBlob { .. }
            | ExecOutcome::CorruptBlob { .. }
            | ExecOutcome::Trapped { .. }
    )
}

/// Content-addressed summary of a complete, ordered tree analysis.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeAnalysisSummary {
    /// Canonical `vc.cov.wasm.tree.v1` summary block.
    pub cid: BlockId,
    /// Number of successfully analyzed artifacts.
    pub succeeded: usize,
    /// Number of artifacts with failed analysis.
    pub failed: usize,
}

fn status(outcome: &ExecOutcome) -> Value {
    let (label, detail) = match outcome {
        ExecOutcome::Success { output_cid, .. } => ("success", Value::Link(*output_cid)),
        ExecOutcome::MissingBlob { cid } => ("missing", Value::Link(*cid)),
        ExecOutcome::CorruptBlob { cid } => ("corrupt", Value::Link(*cid)),
        ExecOutcome::OutOfFuel { .. } => ("out-of-fuel", Value::Null),
        ExecOutcome::MemoryLimitExceeded { .. } => ("memory-limit", Value::Null),
        ExecOutcome::Trapped { .. } => ("trapped", Value::Null),
    };
    Value::List(vec![Value::String(label.into()), detail])
}

/// Analyze the artifacts in Prolly key order, reusing unchanged Salsa inputs.
pub fn analyze_tree(
    db: &Database,
    tree: ArtifactTree,
) -> &Result<TreeAnalysisSummary, ExecOutcome> {
    analyze_tree_tracked(db, tree.0)
}

#[salsa::tracked]
fn analyze_tree_tracked(
    db: &dyn AnalysisDb,
    tree: TreeFields,
) -> Result<TreeAnalysisSummary, ExecOutcome> {
    let result = analyze_tree_inner(db, tree);
    if result.as_ref().is_err_and(retry_after_refresh) {
        CasRefresh::get(db).epoch(db);
    }
    result
}

fn analyze_tree_inner(
    db: &dyn AnalysisDb,
    tree: TreeFields,
) -> Result<TreeAnalysisSummary, ExecOutcome> {
    let root = tree.root_cid(db);
    let map = Map::open_read_through(db.cas().clone(), root);
    let rows = map.range(..).map_err(|error| map_failure(error, root))?;
    let entries = tree.entries(db);
    let mut results = Vec::new();
    let mut succeeded = 0;
    for row in rows {
        let (key, value) = row.map_err(|error| map_failure(error, root))?;
        let handle = entries
            .get(&key)
            .ok_or_else(|| trapped("tree row has no analysis handle"))?;
        let input = handle.0.input_cid(db);
        if value != Value::Link(input) {
            return Err(trapped(
                "tree row and analysis handle have different input CIDs",
            ));
        }
        let outcome = run_tracked(db, handle.0);
        succeeded += usize::from(matches!(outcome, ExecOutcome::Success { .. }));
        results.push(Value::List(vec![
            Value::Bytes(key),
            Value::Link(handle.0.module_cid(db)),
            Value::Link(input),
            handle.0.profile(db).value(),
            status(outcome),
        ]));
    }
    if results.len() != entries.len() {
        return Err(trapped("analysis handle has no tree row"));
    }
    let failed = results.len() - succeeded;
    let summary = record(
        "vc.cov.wasm.tree.v1",
        [
            ("root", Value::Link(root)),
            ("entries", Value::List(results)),
        ],
    );
    Ok(TreeAnalysisSummary {
        cid: store_record(&**db.cas(), &summary)?,
        succeeded,
        failed,
    })
}

/// Stores immutable analyzer registrations as canonical DRISL records.
pub struct CasDrislAnalyzerRegistry {
    cas: Arc<dyn Cas>,
}

impl CasDrislAnalyzerRegistry {
    /// Bind the registry to a store.
    pub fn new(cas: Arc<dyn Cas>) -> Self {
        Self { cas }
    }

    /// Verify and register a pinned module and its execution budgets.
    pub fn register(&self, spec: AnalyzerSpec) -> Result<BlockId, ExecOutcome> {
        read(&*self.cas, spec.module)?;
        store_record(&*self.cas, &analyzer_record(spec))
    }
}

fn analyzer_record(spec: AnalyzerSpec) -> Value {
    record(
        "vc.cov.wasm.analyzer.v1",
        [
            ("module", Value::Link(spec.module)),
            ("profile", spec.profile.value()),
        ],
    )
}

impl CasAnalyzerRegistry for CasDrislAnalyzerRegistry {
    type Error = ExecOutcome;

    fn resolve(&self, descriptor: BlockId) -> Result<AnalyzerSpec, Self::Error> {
        let bytes = read(&*self.cas, descriptor)?;
        let corrupt = || ExecOutcome::CorruptBlob { cid: descriptor };
        let spec = decode_analyzer(&bytes).ok_or_else(corrupt)?;
        if descriptor.format() != covalence_lib_cid::Format::DRISL_BLAKE3
            || analyzer_record(spec).encode().map_err(trapped)?.as_slice() != &*bytes
        {
            return Err(corrupt());
        }
        read(&*self.cas, spec.module)?;
        Ok(spec)
    }
}

fn decode_analyzer(bytes: &[u8]) -> Option<AnalyzerSpec> {
    let Value::Map(fields) = Value::decode(bytes).ok()? else {
        return None;
    };
    let Value::Link(module) = fields.get("module")? else {
        return None;
    };
    let Value::List(profile) = fields.get("profile")? else {
        return None;
    };
    let [
        Value::Bytes(fuel),
        Value::Bytes(memory),
        Value::Integer(tables),
        Value::Bytes(output),
    ] = profile.as_slice()
    else {
        return None;
    };
    Some(AnalyzerSpec {
        module: *module,
        profile: FuelProfile {
            fuel_limit: u64::from_be_bytes(fuel.as_ref().try_into().ok()?),
            max_memory_bytes: u64::from_be_bytes(memory.as_ref().try_into().ok()?)
                .try_into()
                .ok()?,
            max_table_elements: (*tables).try_into().ok()?,
            max_output_bytes: u64::from_be_bytes(output.as_ref().try_into().ok()?)
                .try_into()
                .ok()?,
        },
    })
}

/// Keeps analyzer registrations in process memory.
#[derive(Default)]
pub struct InMemoryAnalyzerRegistry(
    std::sync::RwLock<std::collections::HashMap<BlockId, AnalyzerSpec>>,
);

impl InMemoryAnalyzerRegistry {
    /// Register an analyzer under the CID of its canonical descriptor.
    pub fn register(&self, spec: AnalyzerSpec) -> Result<BlockId, ExecOutcome> {
        let cid = analyzer_record(spec).cid().map_err(trapped)?;
        self.0.write().unwrap().insert(cid, spec);
        Ok(cid)
    }
}

impl CasAnalyzerRegistry for InMemoryAnalyzerRegistry {
    type Error = ExecOutcome;

    fn resolve(&self, descriptor: BlockId) -> Result<AnalyzerSpec, Self::Error> {
        self.0
            .read()
            .unwrap()
            .get(&descriptor)
            .copied()
            .ok_or(ExecOutcome::MissingBlob { cid: descriptor })
    }
}
