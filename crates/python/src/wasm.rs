//! Import-free execution through the native Wasmtime profile.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use covalence_lib_data::Bytes;
use covalence_lib_python::pyo3::{
    create_exception, prelude::*, pybacked::PyBackedBytes, types::PyBytes,
};
use covalence_lib_wasm as wasm;

use crate::{PyCid, cache::PyCacheStats, errors, fail, telemetry::interrupted};

create_exception!(
    covalence.wasm,
    WasmError,
    errors::Error,
    "A WebAssembly failure with a stable string kind."
);

fn checked<T>(py: Python<'_>, result: Result<T, wasm::Error>) -> PyResult<T> {
    interrupted(result.map_err(|e| {
        let err = WasmError::new_err(e.kind());
        match err.value(py).setattr("kind", e.kind()) {
            Ok(()) => err,
            Err(other) => other,
        }
    }))
}

/// Admission, linear memory, table and byte transfer limits.
#[pyclass(frozen, module = "covalence.wasm")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct Limits(wasm::Limits);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Limits {
    #[new]
    #[pyo3(signature = (*, module_bytes=8_388_608, memory_bytes=67_108_864, table_elements=65_536, input_bytes=1_048_576, output_bytes=1_048_576))]
    fn new(
        module_bytes: usize,
        memory_bytes: usize,
        table_elements: u32,
        input_bytes: u32,
        output_bytes: u32,
    ) -> Self {
        Self(wasm::Limits {
            module_bytes,
            memory_bytes,
            table_elements,
            input_bytes,
            output_bytes,
        })
    }
}

/// Per-call fuel, thread CPU time and wall time, with a shared cancellation flag.
///
/// Both times are in milliseconds and start at each run.
#[pyclass(frozen, module = "covalence.wasm")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct Budget {
    fuel: u64,
    cpu_ms: Option<u64>,
    deadline_ms: Option<u64>,
    cancelled: Arc<AtomicBool>,
}

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Budget {
    #[new]
    #[pyo3(signature = (*, fuel=10_000_000, cpu_ms=None, deadline_ms=None))]
    fn new(fuel: u64, cpu_ms: Option<u64>, deadline_ms: Option<u64>) -> Self {
        Self {
            fuel,
            cpu_ms,
            deadline_ms,
            cancelled: Arc::default(),
        }
    }

    /// Stop current and future calls using this budget.
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

impl Budget {
    fn start(&self) -> PyResult<wasm::Budget> {
        Ok(wasm::Budget {
            fuel: self.fuel,
            cpu_time: self.cpu_ms.map(Duration::from_millis),
            deadline: self
                .deadline_ms
                .map(|ms| {
                    Instant::now()
                        .checked_add(Duration::from_millis(ms))
                        .ok_or_else(|| fail("deadline too far in the future"))
                })
                .transpose()?,
            cancellation: Some(self.cancelled.clone()),
        })
    }
}

/// A native WebAssembly engine with a cache weighted by compiled image bytes.
#[pyclass(frozen, module = "covalence.wasm")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct WasmRuntime(wasm::WasmRuntime);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl WasmRuntime {
    #[new]
    #[pyo3(signature = (limits=None, *, cache_bytes=8_388_608))]
    fn new(py: Python<'_>, limits: Option<&Limits>, cache_bytes: usize) -> PyResult<Self> {
        let profile = wasm::Profile {
            limits: limits.map(|l| l.0).unwrap_or_default(),
        };
        checked(
            py,
            py.detach(|| wasm::WasmRuntime::new(profile, cache_bytes)),
        )
        .map(Self)
    }

    /// Compile import-free module bytes, verifying the optional raw CID before cache lookup.
    #[pyo3(signature = (source, *, expected=None))]
    fn compile(
        &self,
        py: Python<'_>,
        source: PyBackedBytes,
        expected: Option<&PyCid>,
    ) -> PyResult<CompiledModule> {
        let expected = expected.map(PyCid::dasl).transpose()?;
        let bytes = Bytes::from_owner(source);
        checked(
            py,
            py.detach(|| match expected {
                Some(cid) => self.0.compile_verified(cid, bytes),
                None => self.0.compile_bytes(bytes),
            }),
        )
        .map(CompiledModule)
    }

    /// Return a snapshot of compiled module cache usage and counters.
    fn cache_stats(&self) -> PyCacheStats {
        self.0.cache_stats().into()
    }
}

/// A reusable module that creates a fresh instance for every call.
#[pyclass(frozen, module = "covalence.wasm")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct CompiledModule(wasm::CompiledModule);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl CompiledModule {
    /// Run with the given bytes and return an owned copy of the guest answer.
    #[pyo3(signature = (input, budget=None))]
    fn run<'py>(
        &self,
        py: Python<'py>,
        input: PyBackedBytes,
        budget: Option<&Budget>,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let budget = budget.map(Budget::start).transpose()?.unwrap_or_default();
        let answer = checked(py, py.detach(|| self.0.run(&input, &budget)))?;
        Ok(PyBytes::new(py, &answer))
    }
}

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("WasmError", m.py().get_type::<WasmError>())?;
    m.add_class::<Limits>()?;
    m.add_class::<Budget>()?;
    m.add_class::<WasmRuntime>()?;
    m.add_class::<CompiledModule>()
}
