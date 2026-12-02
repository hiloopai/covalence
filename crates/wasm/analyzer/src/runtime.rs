use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    sync::{Arc, Mutex, RwLock},
};

use wasmtime::{
    Caller, Config, Engine, InstanceAllocationStrategy, InstancePre, Linker, Module,
    PoolingAllocationConfig, ResourceLimiter, Store, StoreLimits, StoreLimitsBuilder, Trap,
};

use crate::wit::{CasBlobHandle, CasRangeBlobSource, RangeVerifiedBlobSource, WitCasBlobHandle};
use crate::*;

const ENGINE_VERSION: &str = "wasmtime-51.0.0";
const ABI: &str = "covalence_cas";
const INVALID: i32 = -1;
const MISSING: i32 = -2;
const CORRUPT: i32 = -3;
const BACKEND: i32 = -4;

type PreCache = HashMap<(BlockId, FuelProfile), InstancePre<HostState>>;

/// Completes the identity of one native, engine-specific compiled artifact.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AotCacheKey {
    /// Pinned guest module.
    pub wasm_cid: BlockId,
    /// Wasmtime version.
    pub engine_version: String,
    /// Architecture and engine compatibility fingerprint, including CPU features.
    pub target_cpu: String,
    /// Canonical DRISL CID of the budget tuple.
    pub fuel_profile_id: BlockId,
}

impl AotCacheKey {
    /// Hash the canonical DRISL encoding of this key.
    pub fn cid(&self) -> Result<BlockId, covalence_lib_dasl::Error> {
        record(
            "vc.cov.wasm.aot.v1",
            [
                ("module", Value::Link(self.wasm_cid)),
                ("engine", Value::String(self.engine_version.clone())),
                ("target", Value::String(self.target_cpu.clone())),
                ("profile", Value::Link(self.fuel_profile_id)),
            ],
        )
        .cid()
    }
}

/// Process-local authority mapping AOT keys to artifacts produced by this runtime.
///
/// Share it with a new runtime to reload native code from CAS. There is no
/// public insertion API because a content hash alone cannot establish native-code provenance.
#[derive(Default)]
pub struct AotCache(Mutex<HashMap<BlockId, BlockId>>);

/// The capacity of the core WebAssembly allocator.
#[derive(Clone, Copy, Debug)]
pub struct PoolConfig {
    /// Number of instance, memory and table slots.
    pub capacity: u32,
    /// Maximum linear memory bytes per module.
    pub max_memory_bytes: usize,
    /// Maximum table elements per module.
    pub max_table_elements: u32,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            capacity: 16,
            max_memory_bytes: 1 << 20,
            max_table_elements: 1024,
        }
    }
}

/// Runs a fresh guest store on each call, sharing an engine and linked templates.
pub struct WasmRuntime {
    engine: Engine,
    pool: PoolConfig,
    target: String,
    aot: Arc<AotCache>,
    pre: RwLock<PreCache>,
}

impl WasmRuntime {
    /// Create an engine using preallocated pooled slots.
    pub fn pooled(pool: PoolConfig, aot: Arc<AotCache>) -> wasmtime::Result<Self> {
        Self::new(pool, aot, true)
    }

    /// Create an on-demand engine with the same guest budgets.
    pub fn on_demand(pool: PoolConfig, aot: Arc<AotCache>) -> wasmtime::Result<Self> {
        Self::new(pool, aot, false)
    }

    fn new(pool: PoolConfig, aot: Arc<AotCache>, pooled: bool) -> wasmtime::Result<Self> {
        let mut config = Config::new();
        config
            .consume_fuel(true)
            .cranelift_nan_canonicalization(true)
            .wasm_relaxed_simd(false)
            .wasm_threads(false)
            .wasm_shared_everything_threads(false)
            .wasm_multi_memory(false)
            .wasm_memory64(false)
            .wasm_custom_page_sizes(false);
        if pooled {
            let mut slots = PoolingAllocationConfig::new();
            slots
                .total_core_instances(pool.capacity)
                .total_memories(pool.capacity)
                .total_tables(pool.capacity)
                .max_memories_per_module(1)
                .max_tables_per_module(1)
                .max_memory_size(pool.max_memory_bytes)
                .table_elements(pool.max_table_elements as usize);
            config
                .memory_reservation(pool.max_memory_bytes as u64)
                .memory_reservation_for_growth(0)
                .allocation_strategy(InstanceAllocationStrategy::Pooling(slots));
        }
        let engine = Engine::new(&config)?;
        let mut fingerprint = DefaultHasher::new();
        engine
            .precompile_compatibility_hash()
            .hash(&mut fingerprint);
        let target = format!(
            "{}-{}-{:016x}",
            std::env::consts::ARCH,
            std::env::consts::OS,
            fingerprint.finish()
        );
        Ok(Self {
            engine,
            pool,
            target,
            aot,
            pre: RwLock::default(),
        })
    }

    /// Return the engine used by the runtime.
    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// Load the module through the native code cache without linking it.
    ///
    /// Persisting the serialized artifact is best-effort, so a read-only CAS
    /// can still supply modules for fresh compilation and execution.
    pub fn load_module(
        &self,
        cas: &dyn Cas,
        module: BlockId,
        profile: FuelProfile,
    ) -> Result<Module, ExecOutcome> {
        let profile_cid = profile.value().cid().map_err(trapped)?;
        let key = AotCacheKey {
            wasm_cid: module,
            engine_version: ENGINE_VERSION.into(),
            target_cpu: self.target.clone(),
            fuel_profile_id: profile_cid,
        }
        .cid()
        .map_err(trapped)?;
        let cached = self.aot.0.lock().unwrap().get(&key).copied();
        if let Some(cid) = cached {
            match read(cas, cid) {
                Ok(bytes) => return deserialize_local(&self.engine, &bytes).map_err(trapped),
                Err(ExecOutcome::MissingBlob { .. }) => {}
                Err(error) => return Err(error),
            }
        }

        let wasm = read(cas, module)?;
        let compiled = Module::new(&self.engine, &*wasm).map_err(trapped)?;
        let artifact = compiled.serialize().map_err(trapped)?;
        if let Ok(cid) = store(cas, Codec::Raw, artifact.into()) {
            self.aot.0.lock().unwrap().insert(key, cid);
        }
        Ok(compiled)
    }

    fn prepare(
        &self,
        cas: &dyn Cas,
        module: BlockId,
        profile: FuelProfile,
    ) -> Result<InstancePre<HostState>, ExecOutcome> {
        let key = (module, profile);
        if let Some(pre) = self.pre.read().unwrap().get(&key).cloned() {
            return Ok(pre);
        }
        let compiled = self.load_module(cas, module, profile)?;
        let pre = linker(&self.engine)
            .and_then(|linker| linker.instantiate_pre(&compiled))
            .map_err(trapped)?;
        self.pre.write().unwrap().insert(key, pre.clone());
        Ok(pre)
    }

    /// Execute the pinned module's `run: () -> ()` export.
    ///
    /// The guest must emit a result. Traps discard output and return the slot to the pool.
    pub fn execute(
        &self,
        cas: Arc<dyn Cas>,
        module_cid: BlockId,
        input_cid: BlockId,
        profile: FuelProfile,
    ) -> ExecOutcome {
        let source = BlobSource::Cas(CasRangeBlobSource::new(cas.clone()));
        self.execute_inner(cas, source, module_cid, input_cid, profile)
            .unwrap_or_else(|outcome| outcome)
    }

    /// Execute a module using an explicit verified source for additional blobs.
    pub fn execute_with_source(
        &self,
        cas: Arc<dyn Cas>,
        source: impl RangeVerifiedBlobSource<Handle = CasBlobHandle, Error = ExecOutcome>
        + Send
        + Sync
        + 'static,
        module_cid: BlockId,
        input_cid: BlockId,
        profile: FuelProfile,
    ) -> ExecOutcome {
        self.execute_inner(
            cas,
            BlobSource::Custom(Box::new(source)),
            module_cid,
            input_cid,
            profile,
        )
        .unwrap_or_else(|outcome| outcome)
    }

    fn execute_inner(
        &self,
        cas: Arc<dyn Cas>,
        source: BlobSource,
        module_cid: BlockId,
        input_cid: BlockId,
        profile: FuelProfile,
    ) -> Result<ExecOutcome, ExecOutcome> {
        if profile.max_memory_bytes > self.pool.max_memory_bytes
            || profile.max_table_elements > self.pool.max_table_elements
        {
            return Err(trapped("execution profile exceeds engine slot limits"));
        }
        let input = read(&*cas, input_cid)?;
        i32::try_from(input.len()).map_err(trapped)?;
        let pre = self.prepare(&*cas, module_cid, profile)?;
        let limits = StoreLimitsBuilder::new()
            .memory_size(profile.max_memory_bytes)
            .table_elements(profile.max_table_elements as usize)
            .memories(1)
            .tables(1)
            .instances(1)
            .trap_on_grow_failure(true)
            .build();
        let mut store = Store::new(
            &self.engine,
            HostState {
                source,
                input,
                blobs: Vec::new(),
                output: None,
                failure: None,
                max_output: profile.max_output_bytes,
                limits: Limits {
                    inner: limits,
                    memory_denied: false,
                    max_memory: profile.max_memory_bytes,
                },
            },
        );
        store.limiter(|state| &mut state.limits);
        store.set_fuel(profile.fuel_limit).map_err(trapped)?;
        let result = pre.instantiate(&mut store).and_then(|instance| {
            instance
                .get_typed_func::<(), ()>(&mut store, "run")?
                .call(&mut store, ())
        });
        let fuel_consumed = profile.fuel_limit - store.get_fuel().map_err(trapped)?;
        let state = store.into_data();

        if let Some(failure) = state.failure {
            return Err(failure);
        }
        if state.limits.memory_denied {
            return Err(ExecOutcome::MemoryLimitExceeded {
                max_memory_bytes: profile.max_memory_bytes,
            });
        }
        if let Err(error) = result {
            return Err(if error.downcast_ref::<Trap>() == Some(&Trap::OutOfFuel) {
                ExecOutcome::OutOfFuel {
                    fuel_limit: profile.fuel_limit,
                }
            } else {
                trapped(format_args!("{error:#}"))
            });
        }
        let output_bytes = state
            .output
            .ok_or_else(|| trapped("guest did not emit output"))?;
        let output_cid = BlockId::of(Codec::Raw, HashFn::Blake3, &output_bytes);
        let witness = ExecWitness {
            module_cid,
            input_cid,
            read_blobs: state.blobs.into_iter().map(|blob| blob.cid()).collect(),
            fuel_profile: profile,
            fuel_consumed,
            output_cid,
        };
        Ok(ExecOutcome::Success {
            output_cid,
            output_bytes,
            witness: Box::new(witness),
        })
    }
}

#[allow(unsafe_code)]
fn deserialize_local(engine: &Engine, bytes: &[u8]) -> wasmtime::Result<Module> {
    // SAFETY: The sole caller retrieves bytes by a checked BLAKE3 CID from the
    // private, process-local AotCache. Its sole writer obtains bytes directly
    // from Module::serialize on a locally compiled core Wasm module, hashes
    // them, and records that address under the same engine/target/profile key.
    // Untrusted CAS data cannot add entries to this index or substitute other
    // bytes at the verified digest. Wasmtime also checks artifact compatibility
    // against this engine, independently of our key fingerprint.
    unsafe { Module::deserialize(engine, bytes) }
}

struct Limits {
    inner: StoreLimits,
    memory_denied: bool,
    max_memory: usize,
}

impl ResourceLimiter for Limits {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        self.memory_denied = desired > self.max_memory;
        self.inner.memory_growing(current, desired, maximum)
    }

    fn memory_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        self.inner.memory_grow_failed(error)
    }

    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        self.inner.table_growing(current, desired, maximum)
    }

    fn table_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        self.inner.table_grow_failed(error)
    }

    fn instances(&self) -> usize {
        self.inner.instances()
    }
    fn memories(&self) -> usize {
        self.inner.memories()
    }
    fn tables(&self) -> usize {
        self.inner.tables()
    }
}

type CustomBlobSource =
    dyn RangeVerifiedBlobSource<Handle = CasBlobHandle, Error = ExecOutcome> + Send + Sync;

enum BlobSource {
    Cas(CasRangeBlobSource),
    Custom(Box<CustomBlobSource>),
}

impl BlobSource {
    fn open(&self, cid: BlockId) -> Result<CasBlobHandle, ExecOutcome> {
        match self {
            Self::Cas(source) => source.open(cid),
            Self::Custom(source) => source.open(cid),
        }
    }
}

struct HostState {
    source: BlobSource,
    input: Bytes,
    blobs: Vec<CasBlobHandle>,
    output: Option<Bytes>,
    failure: Option<ExecOutcome>,
    max_output: usize,
    limits: Limits,
}

fn span(offset: i32, len: i32) -> Option<std::ops::Range<usize>> {
    let offset = usize::try_from(offset).ok()?;
    let len = usize::try_from(len).ok()?;
    Some(offset..offset.checked_add(len)?)
}

fn memory(caller: &mut Caller<'_, HostState>) -> Option<wasmtime::Memory> {
    caller.get_export("memory")?.into_memory()
}

fn handle_index(handle: i32) -> Option<usize> {
    usize::try_from(handle).ok()?.checked_sub(1)
}

fn copy_to_guest(
    mut caller: Caller<'_, HostState>,
    handle: Option<usize>,
    offset: i32,
    dst: i32,
    len: i32,
) -> Option<i32> {
    let memory = memory(&mut caller)?;
    let (guest, state) = memory.data_and_store_mut(&mut caller);
    let destination = guest.get_mut(span(dst, len)?)?;
    match handle {
        None => destination.copy_from_slice(state.input.get(span(offset, len)?)?),
        Some(index) => {
            let bytes = state
                .blobs
                .get(index)?
                .read(u64::try_from(offset).ok()?, u32::try_from(len).ok()?);
            match bytes {
                Ok(bytes) => destination.copy_from_slice(&bytes),
                Err(error) => return Some(blob_error(state, error)),
            }
        }
    }
    Some(len)
}

fn open_blob(mut caller: Caller<'_, HostState>, ptr: i32, len: i32) -> Option<i32> {
    if !(1..=128).contains(&len) {
        return None;
    }
    let memory = memory(&mut caller)?;
    let cid_bytes = memory.data(&caller).get(span(ptr, len)?)?;
    let cid = BlockId::from_bytes(cid_bytes)
        .ok()
        .or_else(|| std::str::from_utf8(cid_bytes).ok()?.parse().ok())?;
    let state = caller.data_mut();
    if let Some(index) = state.blobs.iter().position(|blob| blob.cid() == cid) {
        return i32::try_from(index + 1).ok();
    }
    match state.source.open(cid) {
        Ok(blob) if blob.cid() == cid => {
            i32::try_from(blob.len()).ok()?;
            let handle = i32::try_from(state.blobs.len() + 1).ok()?;
            state.blobs.push(blob);
            Some(handle)
        }
        Ok(_) => Some(blob_error(state, ExecOutcome::CorruptBlob { cid })),
        Err(error) => Some(blob_error(state, error)),
    }
}

fn blob_error(state: &mut HostState, error: ExecOutcome) -> i32 {
    let status = match error {
        ExecOutcome::MissingBlob { .. } => MISSING,
        ExecOutcome::CorruptBlob { .. } => CORRUPT,
        _ => BACKEND,
    };
    state.failure.get_or_insert(error);
    status
}

fn emit(mut caller: Caller<'_, HostState>, ptr: i32, len: i32) -> Option<i32> {
    if usize::try_from(len).ok()? > caller.data().max_output {
        caller
            .data_mut()
            .failure
            .get_or_insert_with(|| trapped("guest output exceeds byte limit"));
        return None;
    }
    let memory = memory(&mut caller)?;
    let bytes = memory.data(&caller).get(span(ptr, len)?)?.to_vec();
    caller.data_mut().output = Some(bytes.into());
    Some(len)
}

fn linker(engine: &Engine) -> wasmtime::Result<Linker<HostState>> {
    let mut linker = Linker::new(engine);
    linker.func_wrap(ABI, "input_len", |caller: Caller<'_, HostState>| {
        caller.data().input.len() as i32
    })?;
    linker.func_wrap(
        ABI,
        "input_read",
        |caller: Caller<'_, HostState>, offset: i32, dst: i32, len: i32| {
            copy_to_guest(caller, None, offset, dst, len).unwrap_or(INVALID)
        },
    )?;
    linker.func_wrap(
        ABI,
        "blob_open",
        |caller: Caller<'_, HostState>, ptr: i32, len: i32| {
            open_blob(caller, ptr, len).unwrap_or(INVALID)
        },
    )?;
    linker.func_wrap(
        ABI,
        "blob_len",
        |caller: Caller<'_, HostState>, handle: i32| {
            handle_index(handle)
                .and_then(|index| caller.data().blobs.get(index))
                .map_or(INVALID, |blob| blob.len() as i32)
        },
    )?;
    linker.func_wrap(
        ABI,
        "blob_read",
        |caller: Caller<'_, HostState>, handle: i32, offset: i32, dst: i32, len: i32| {
            handle_index(handle)
                .and_then(|index| copy_to_guest(caller, Some(index), offset, dst, len))
                .unwrap_or(INVALID)
        },
    )?;
    linker.func_wrap(
        ABI,
        "emit_output",
        |caller: Caller<'_, HostState>, ptr: i32, len: i32| {
            emit(caller, ptr, len).unwrap_or(INVALID)
        },
    )?;
    Ok(linker)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aot_key_binds_all_fields() {
        let key = AotCacheKey {
            wasm_cid: BlockId::of(Codec::Raw, HashFn::Blake3, b"wasm"),
            engine_version: ENGINE_VERSION.into(),
            target_cpu: "test-host".into(),
            fuel_profile_id: FuelProfile::default().value().cid().unwrap(),
        };
        let expected = key.cid().unwrap();
        assert_eq!(expected.format(), covalence_lib_cid::Format::DRISL_BLAKE3);
        assert_eq!(key.clone().cid().unwrap(), expected);
        for changed in [
            AotCacheKey {
                wasm_cid: BlockId::of(Codec::Raw, HashFn::Blake3, b"changed"),
                ..key.clone()
            },
            AotCacheKey {
                engine_version: "other".into(),
                ..key.clone()
            },
            AotCacheKey {
                target_cpu: "other".into(),
                ..key.clone()
            },
            AotCacheKey {
                fuel_profile_id: FuelProfile {
                    fuel_limit: 7,
                    ..FuelProfile::default()
                }
                .value()
                .cid()
                .unwrap(),
                ..key
            },
        ] {
            assert_ne!(changed.cid().unwrap(), expected);
        }
    }
}
