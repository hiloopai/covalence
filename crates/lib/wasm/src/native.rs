use std::{
    hash::{DefaultHasher, Hash, Hasher},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use covalence_lib_cache::{Cache, CacheStats, MemoryLruCache};
use covalence_lib_cid::{Bdasl, Blake3, Cid, Codec, Fact};
use covalence_lib_data::Bytes;
use covalence_lib_telemetry::{Failure, operation};
use wasmtime51::{
    Config, Engine, InstanceAllocationStrategy, InstancePre, Linker, Module,
    PoolingAllocationConfig, ResourceLimiter, Store, UpdateDeadline,
};

use crate::{
    Error, Limits, Profile,
    exchange::{classify, exchange},
};

type Source = Fact<Cid<Bdasl>>;
type Key = (Cid<Bdasl>, u64);

/// Configure Wasmtime 51 for fuel metering and canonical floating-point NaNs.
///
/// Callers select their own allocator, store limits and interruption policy.
pub fn engine_config() -> Config {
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
    config
}

/// Independent limits for a single synchronous invocation.
#[derive(Clone, Debug)]
pub struct Budget {
    /// Wasmtime instruction fuel shared by start, initialization, allocation and evaluation.
    pub fuel: u64,
    /// CPU time on the calling thread, including host transfers.
    pub cpu_time: Option<Duration>,
    /// Absolute monotonic wall deadline.
    pub deadline: Option<Instant>,
    /// Set this flag to true to stop the invocation.
    pub cancellation: Option<Arc<AtomicBool>>,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            fuel: 10_000_000,
            cpu_time: None,
            deadline: None,
            cancellation: None,
        }
    }
}

/// A native compiler and bounded cache for a single admission profile.
pub struct WasmRuntime {
    engine: Engine,
    profile: Profile,
    compatibility: u64,
    cache: MemoryLruCache<Key, CompiledModule>,
}

/// A linked module template that can be called concurrently.
#[derive(Clone)]
pub struct CompiledModule {
    pre: InstancePre<Limits>,
    limits: Limits,
    source_len: usize,
}

/// Native code produced by a trusted compiler for a particular source and profile.
pub struct Artifact(Vec<u8>);

impl Artifact {
    /// Transfer the complete artifact to a trusted parent process.
    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }

    /// Recover an artifact from a trusted compiler subprocess.
    ///
    /// # Safety
    ///
    /// The bytes must be the exact, unmodified output of this build's
    /// `WasmRuntime::precompile`, including its header. The caller must protect
    /// the entire transport and storage path. Never accept guest-supplied bytes.
    #[allow(unsafe_code)]
    pub unsafe fn from_trusted_compiler(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
}

fn failure(error: &Error) -> Failure {
    match error {
        Error::Cancelled => Failure::Cancelled,
        _ => Failure::Error(error.kind().into()),
    }
}

impl WasmRuntime {
    /// Create an on-demand engine and a cache weighted by compiled image bytes.
    ///
    /// A zero cache budget disables retention. Live handles can outlast eviction.
    pub fn new(profile: Profile, cache_bytes: usize) -> Result<Self, Error> {
        Self::build(profile, cache_bytes, engine_config())
    }

    /// Reserve allocation slots for concurrent calls across all modules in this runtime.
    ///
    /// Each call still gets a fresh store and instance. On Linux, Wasmtime can
    /// keep up to 128 KiB of reset linear memory resident per idle slot.
    /// Cache sizing and artifact compatibility are the same as in [`Self::new`].
    ///
    /// - `max_concurrency` outside 1..=1024 returns [`Error::Unsupported`].
    /// - If all slots are busy, [`CompiledModule::run`] returns [`Error::Host`]
    ///   without waiting. Limit concurrent calls at the caller.
    pub fn new_pooled(
        profile: Profile,
        cache_bytes: usize,
        max_concurrency: usize,
    ) -> Result<Self, Error> {
        // Bound the virtual address reservation before narrowing to Wasmtime's u32.
        if !(1..=1024).contains(&max_concurrency) {
            return Err(Error::Unsupported);
        }
        let slots = max_concurrency as u32;
        let limits = profile.limits;
        let mut pool = PoolingAllocationConfig::default();
        // Core v1 has one exported 32-bit memory and at most one table.
        pool.total_core_instances(slots)
            .total_memories(slots)
            .total_tables(slots)
            .max_memories_per_module(1)
            .max_tables_per_module(1)
            .max_memory_size((limits.memory_bytes as u64).min(1 << 32) as usize)
            .table_elements(limits.table_elements as usize)
            .linear_memory_keep_resident(128 * 1024)
            // Wasmtime 51 checks this ceiling without reserving it per slot.
            // Allow for the validator's million globals and million function
            // references even when the binary itself is small.
            .max_core_instance_size(64 << 20);
        let mut config = engine_config();
        config.allocation_strategy(InstanceAllocationStrategy::Pooling(pool));
        Self::build(profile, cache_bytes, config)
    }

    fn build(profile: Profile, cache_bytes: usize, mut config: Config) -> Result<Self, Error> {
        let engine = Engine::new(config.epoch_interruption(true)).map_err(|_| Error::Host)?;
        let mut hasher = DefaultHasher::new();
        "core-v1".hash(&mut hasher);
        engine.precompile_compatibility_hash().hash(&mut hasher);
        profile.hash(&mut hasher);

        // Epochs only prompt checks. Every store measures its own time and
        // checks its own flag. The ticker cannot keep the engine alive.
        let weak = engine.weak();
        thread::Builder::new()
            .name("wasm-epoch".into())
            .spawn(move || {
                loop {
                    thread::sleep(Duration::from_millis(1));
                    let Some(engine) = weak.upgrade() else { break };
                    engine.increment_epoch();
                }
            })
            .map_err(|_| Error::Host)?;

        Ok(Self {
            engine,
            profile,
            compatibility: hasher.finish(),
            cache: MemoryLruCache::new(cache_bytes, None),
        })
    }

    /// Snapshot the compiled image cache counters.
    pub fn cache_stats(&self) -> CacheStats {
        self.cache.stats()
    }

    fn cache_key(&self, cid: Cid<Bdasl>) -> Key {
        (cid, self.compatibility)
    }

    /// Look up a compiled module by its raw CID before reading an artifact.
    ///
    /// A hit refreshes recency and records a successful `wasm.compile` span.
    /// A miss leaves counters and tracing to [`Self::load`] or [`Self::compile`].
    /// Use [`Self::compile_verified`] if you need to verify supplied bytes.
    pub fn get_cached(&self, cid: Cid<Bdasl>) -> Option<CompiledModule> {
        let module = self.cache.probe(&self.cache_key(cid))?;
        let span = operation!("wasm.compile", "wasmtime");
        span.run(
            || Ok(module),
            |span, module| {
                span.bytes(module.source_len as u64);
                span.hit(true);
            },
            failure,
        )
        .ok()
    }

    /// Hash raw bytes once with BLAKE3 and compile under their raw identifier.
    pub fn compile_bytes(&self, bytes: Bytes) -> Result<CompiledModule, Error> {
        self.prepare(bytes.len(), || Ok(Fact::<Blake3>::of(bytes).widen()), None)
    }

    /// Verify an expected raw CID before looking up the compiled module.
    pub fn compile_verified(
        &self,
        expected: Cid<Bdasl>,
        bytes: Bytes,
    ) -> Result<CompiledModule, Error> {
        self.prepare(
            bytes.len(),
            || Fact::new(expected, bytes).map_err(|_| Error::InvalidModule),
            None,
        )
    }

    /// Compile authenticated raw bytes, reusing a linked template on a hit.
    pub fn compile(&self, source: &Fact<Cid<Bdasl>>) -> Result<CompiledModule, Error> {
        self.prepare(source.bytes().len(), || Ok(source.clone()), None)
    }

    fn admit(&self, source: &Source) -> Result<(), Error> {
        if source.claim().codec() != Codec::Raw.code() {
            return Err(Error::InvalidModule);
        }
        self.profile.validate(source.bytes())
    }

    fn header(&self, source: &Source) -> Vec<u8> {
        let mut header = source.claim().to_bytes().to_vec();
        header.extend_from_slice(&self.compatibility.to_le_bytes());
        header
    }

    /// Compile a validated binary in a trusted worker with external process limits.
    ///
    /// Fuel and epoch interruption apply to execution only.
    pub fn precompile(&self, source: &Fact<Cid<Bdasl>>) -> Result<Artifact, Error> {
        let span = operation!("wasm.compile", "wasmtime");
        span.bytes(source.bytes().len() as u64);
        span.hit(false);
        span.run(
            || {
                self.admit(source)?;
                let mut bytes = self.header(source);
                bytes.extend(
                    self.engine
                        .precompile_module(source.bytes())
                        .map_err(|_| Error::Host)?,
                );
                Ok(Artifact(bytes))
            },
            |_, _| {},
            failure,
        )
    }

    /// Check a trusted artifact against its source and this engine before loading it.
    pub fn load(
        &self,
        source: &Fact<Cid<Bdasl>>,
        artifact: &Artifact,
    ) -> Result<CompiledModule, Error> {
        self.prepare(source.bytes().len(), || Ok(source.clone()), Some(artifact))
    }

    fn prepare(
        &self,
        len: usize,
        authenticate: impl FnOnce() -> Result<Source, Error>,
        artifact: Option<&Artifact>,
    ) -> Result<CompiledModule, Error> {
        let span = operation!("wasm.compile", "wasmtime");
        span.bytes(len as u64);
        span.run_with(
            |span| {
                if len > self.profile.limits.module_bytes {
                    span.hit(false);
                    return Err(Error::CompileLimit);
                }
                let source = authenticate().inspect_err(|_| span.hit(false))?;
                let key = self.cache_key(*source.claim());
                let image = artifact
                    .map(|artifact| {
                        artifact
                            .0
                            .strip_prefix(self.header(&source).as_slice())
                            .ok_or(Error::Unsupported)
                    })
                    .transpose()
                    .inspect_err(|_| span.hit(false))?;
                let cached = self.cache.get(&key);
                span.hit(cached.is_some());
                if let Some(compiled) = cached {
                    return Ok(compiled);
                }
                self.admit(&source)?;
                let module = match image {
                    Some(bytes) => {
                        // SAFETY: Artifact has private storage. Safe construction uses
                        // this compiler exclusively. Re-entry from a subprocess requires
                        // the caller to guarantee provenance of the entire envelope.
                        #[allow(unsafe_code)]
                        unsafe { Module::deserialize(&self.engine, bytes) }
                            .map_err(|_| Error::Unsupported)?
                    }
                    None => Module::from_binary(&self.engine, source.bytes())
                        .map_err(|_| Error::Host)?,
                };
                let image = module.image_range();
                let weight = image.end.addr() - image.start.addr();
                let pre = Linker::new(&self.engine)
                    .instantiate_pre(&module)
                    .map_err(|_| Error::Host)?;
                let compiled = CompiledModule {
                    pre,
                    limits: self.profile.limits,
                    source_len: len,
                };
                self.cache.set(key, compiled.clone(), weight, None);
                Ok(compiled)
            },
            |_, _| {},
            failure,
        )
    }
}

fn thread_cpu() -> Result<Duration, Error> {
    #[cfg(unix)]
    {
        use rustix::time::{ClockId, clock_gettime};
        clock_gettime(ClockId::ThreadCPUTime)
            .try_into()
            .map_err(|_| Error::Host)
    }
    #[cfg(not(unix))]
    Err(Error::Unsupported)
}

impl Budget {
    fn check(&self, start: Option<Duration>) -> Result<(), Error> {
        if self
            .cancellation
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
        {
            return Err(Error::Cancelled);
        }
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(Error::DeadlineExceeded);
        }
        if let (Some(start), Some(limit)) = (start, self.cpu_time)
            && thread_cpu()?.saturating_sub(start) >= limit
        {
            return Err(Error::CpuLimit);
        }
        Ok(())
    }
}

impl CompiledModule {
    /// Invoke the guest in a fresh store and return a copy of its answer.
    pub fn run(&self, input: &[u8], budget: &Budget) -> Result<Vec<u8>, Error> {
        let span = operation!("wasm.run", "wasmtime");
        span.bytes(input.len() as u64);
        span.run_with(
            |span| {
                let start = budget.cpu_time.map(|_| thread_cpu()).transpose()?;
                budget.check(start)?;
                if input.len() > self.limits.input_bytes as usize
                    || input.len() > self.limits.memory_bytes
                {
                    return Err(Error::OutOfBounds);
                }
                let mut store = Store::new(self.pre.module().engine(), self.limits);
                store.limiter(|limits| limits);
                store.set_fuel(budget.fuel).map_err(|_| Error::Host)?;
                store.set_epoch_deadline(1);
                let watch = budget.clone();
                store.epoch_deadline_callback(move |_| {
                    watch.check(start).map_err(wasmtime51::Error::new)?;
                    Ok(UpdateDeadline::Continue(1))
                });
                let result = self
                    .pre
                    .instantiate(&mut store)
                    .map_err(classify)
                    .and_then(|instance| exchange(&mut store, instance, input, self.limits));
                if let Ok(left) = store.get_fuel() {
                    span.wasm_fuel(budget.fuel.saturating_sub(left));
                }
                let output = result?;
                budget.check(start)?;
                Ok(output)
            },
            |_, _| {},
            failure,
        )
    }
}

impl ResourceLimiter for Limits {
    fn memory_growing(
        &mut self,
        _: usize,
        desired: usize,
        _: Option<usize>,
    ) -> wasmtime51::Result<bool> {
        if desired > self.memory_bytes {
            return Err(wasmtime51::Error::new(Error::MemoryLimit));
        }
        Ok(true)
    }

    fn table_growing(
        &mut self,
        _: usize,
        desired: usize,
        _: Option<usize>,
    ) -> wasmtime51::Result<bool> {
        if desired > self.table_elements as usize {
            return Err(wasmtime51::Error::new(Error::MemoryLimit));
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pooled_capacity_is_shared_and_released_with_the_store() {
        let profile = Profile::default();
        let runtime = WasmRuntime::new_pooled(profile, 0, 1).unwrap();
        let echo = include_bytes!("../tests/vectors/echo.wasm");
        let table = include_bytes!("../tests/vectors/table.wasm");
        let first = runtime.compile_bytes(echo.as_slice().into()).unwrap();
        let second = runtime.compile_bytes(table.as_slice().into()).unwrap();
        let mut store = Store::new(&runtime.engine, profile.limits);
        let instance = first.pre.instantiate(&mut store).unwrap();
        let memory = instance.get_memory(&mut store, "memory").unwrap();
        memory.grow(&mut store, 2).unwrap();
        memory.data_mut(&mut store).fill(0xff);
        let budget = Budget::default();
        assert_eq!(second.run(b"", &budget), Err(Error::Host));
        drop(store);
        let metrics = runtime.engine.pooling_allocator_metrics().unwrap();
        assert_eq!(metrics.memories(), 0);
        #[cfg(target_os = "linux")]
        assert_eq!(metrics.unused_memory_bytes_resident(), 128 * 1024);
        assert_eq!(second.run(b"", &budget).unwrap(), b"");
    }
}
