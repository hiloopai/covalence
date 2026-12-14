//! Python views of the Rust checker records and their typed CAS interface.

use std::collections::BTreeMap;

use covalence_cas_checker as checker;
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_python::pyo3::{
    prelude::*,
    sync::PyOnceLock,
    types::{PyDict, PyInt, PyMapping, PyMappingProxy, PyTuple, PyType},
};

use crate::{PyCid, PyValue, fail, to_native};

type Links = BTreeMap<String, Cid<Bdasl>>;

// Python's bool subclasses int. Keep it distinct, as in Value.
fn integer(obj: &Bound<'_, PyAny>) -> PyResult<i64> {
    obj.cast_exact::<PyInt>().map_err(fail)?;
    obj.extract().map_err(fail)
}

fn link(obj: &Bound<'_, PyAny>) -> PyResult<Cid<Bdasl>> {
    obj.extract::<PyRef<'_, PyCid>>()?.dasl()
}

fn mapping<'py, T>(
    items: Option<&Bound<'py, PyMapping>>,
    extract: impl Fn(&Bound<'py, PyAny>) -> PyResult<T>,
) -> PyResult<BTreeMap<String, T>> {
    let Some(items) = items else {
        return Ok(BTreeMap::new());
    };
    items
        .items()?
        .iter()
        .map(|pair| {
            let (name, value) = pair.extract::<(String, Bound<'py, PyAny>)>()?;
            Ok((name, extract(&value)?))
        })
        .collect()
}

fn links<'py>(py: Python<'py>, items: &Links) -> PyResult<Bound<'py, PyMappingProxy>> {
    let dict = PyDict::new(py);
    for (key, cid) in items {
        dict.set_item(key, PyCid::from(*cid))?;
    }
    Ok(PyMappingProxy::new(py, dict.as_mapping()))
}

// Construct a real StrEnum from the Rust variants, preserving Python enum identity.
fn verdict_type(py: Python<'_>) -> PyResult<Bound<'_, PyType>> {
    static CLASS: PyOnceLock<Py<PyType>> = PyOnceLock::new();
    let class = CLASS.get_or_try_init(py, || {
        let names = PyDict::new(py);
        for verdict in checker::Verdict::ALL {
            let value = verdict.as_str();
            names.set_item(value.to_ascii_uppercase(), value)?;
        }
        let cls = py
            .import("enum")?
            .getattr("StrEnum")?
            .call1(("Verdict", names))?;
        cls.setattr("__module__", "covalence.checker")?;
        cls.setattr(
            "__doc__",
            "The outcome of a check. Only PASS establishes acceptance.",
        )?;
        PyResult::Ok(cls.cast_into::<PyType>()?.unbind())
    })?;
    Ok(class.bind(py).clone())
}

// Each wrapper only converts Python arguments and exposes read-only fields.
// Both DrislModel methods use the same Rust schema as native callers.
macro_rules! record {
    ($(#[$doc:meta])* $name:ident { $($method:item)* }) => {
        $(#[$doc])*
        #[pyclass(frozen, eq, hash, module = "covalence.checker")]
        #[pyo3(crate = "covalence_lib_python::pyo3")]
        #[derive(PartialEq, Eq, Hash)]
        struct $name(checker::$name);

        impl $name {
            fn checked(record: checker::$name) -> PyResult<Self> {
                record.validate().map_err(fail)?;
                Ok(Self(record))
            }
        }

        #[pymethods]
        #[pyo3(crate = "covalence_lib_python::pyo3")]
        impl $name {
            /// Return the complete v1 DRISL map with native CID links.
            #[pyo3(signature = (*, mode="python"))]
            fn model_dump(&self, py: Python<'_>, mode: &str) -> PyResult<Py<PyAny>> {
                if mode != "python" {
                    return Err(fail("expected python mode"));
                }
                to_native(py, &self.0.to_value().map_err(fail)?)
            }

            /// Validate all fields of a v1 DRISL map, including explicit defaults.
            #[classmethod]
            #[pyo3(signature = (obj, /, *, strict=true))]
            fn model_validate(_cls: &Bound<'_, PyType>, obj: &Bound<'_, PyAny>, strict: bool) -> PyResult<Self> {
                if !strict {
                    return Err(fail("checker records require strict validation"));
                }
                checker::$name::from_value(PyValue::new(obj)?.inner).map(Self).map_err(fail)
            }

            $($method)*
        }
    };
}

record! {
    /// Describe a checker pinned to an OCI manifest digest and resource bounds.
    ///
    /// Defaults allow 30 seconds, one CPU, 512 MiB of memory, 64 processes
    /// and 8 MiB of output. The runner is responsible for enforcement.
    OciChecker {
        #[new]
        #[allow(clippy::too_many_arguments)]
        #[pyo3(signature = (
            image, entrypoint=None, command=None, env=None,
            timeout_ms=checker::OciChecker::DEFAULT_TIMEOUT_MS,
            cpu_millicores=checker::OciChecker::DEFAULT_CPU_MILLICORES,
            memory_bytes=checker::OciChecker::DEFAULT_MEMORY_BYTES,
            pids=checker::OciChecker::DEFAULT_PIDS,
            output_bytes=checker::OciChecker::DEFAULT_OUTPUT_BYTES
        ))]
        fn new(
            image: String,
            entrypoint: Option<Vec<String>>,
            command: Option<Vec<String>>,
            env: Option<&Bound<'_, PyMapping>>,
            #[pyo3(from_py_with = integer)] timeout_ms: i64,
            #[pyo3(from_py_with = integer)] cpu_millicores: i64,
            #[pyo3(from_py_with = integer)] memory_bytes: i64,
            #[pyo3(from_py_with = integer)] pids: i64,
            #[pyo3(from_py_with = integer)] output_bytes: i64,
        ) -> PyResult<Self> {
            Self::checked(checker::OciChecker {
                image, entrypoint, command, env: mapping(env, |v| v.extract())?,
                timeout_ms, cpu_millicores, memory_bytes, pids, output_bytes,
            })
        }

        /// SHA-256 manifest digest, independent of its registry.
        #[getter]
        fn image(&self) -> &str { &self.0.image }

        /// Entrypoint override, or None to keep the image default.
        #[getter]
        fn entrypoint<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyTuple>>> {
            self.0.entrypoint.as_ref().map(|args| PyTuple::new(py, args)).transpose()
        }

        /// Command override, or None to keep the image default.
        #[getter]
        fn command<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyTuple>>> {
            self.0.command.as_ref().map(|args| PyTuple::new(py, args)).transpose()
        }

        /// Permitted environment overrides with fixed values.
        #[getter]
        fn env<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyMappingProxy>> {
            Ok(PyMappingProxy::new(py, (&self.0.env).into_pyobject(py)?.as_mapping()))
        }

        /// Wall-clock time limit in milliseconds.
        #[getter]
        fn timeout_ms(&self) -> i64 { self.0.timeout_ms }

        /// CPU limit in thousandths of one core.
        #[getter]
        fn cpu_millicores(&self) -> i64 { self.0.cpu_millicores }

        /// Memory limit in bytes.
        #[getter]
        fn memory_bytes(&self) -> i64 { self.0.memory_bytes }

        /// Limit on the number of processes.
        #[getter]
        fn pids(&self) -> i64 { self.0.pids }

        /// Output limit in bytes.
        #[getter]
        fn output_bytes(&self) -> i64 { self.0.output_bytes }
    }
}

record! {
    /// Link a checker specification to named raw blocks, DRISL values or snapshots.
    CheckRequest {
        #[new]
        fn new(checker: &PyCid, inputs: &Bound<'_, PyMapping>) -> PyResult<Self> {
            Self::checked(checker::CheckRequest {
                checker: checker.dasl()?,
                inputs: mapping(Some(inputs), link)?,
            })
        }

        /// Build a named request, omitting absent solution and proof links.
        #[classmethod]
        #[pyo3(signature = (checker, problem, *, solution=None, proof=None))]
        fn theorem(
            _cls: &Bound<'_, PyType>,
            checker: &PyCid,
            problem: &PyCid,
            solution: Option<&PyCid>,
            proof: Option<&PyCid>,
        ) -> PyResult<Self> {
            Self::checked(checker::CheckRequest::theorem(
                checker.dasl()?,
                problem.dasl()?,
                solution.map(PyCid::dasl).transpose()?,
                proof.map(PyCid::dasl).transpose()?,
            ))
        }

        /// DRISL link to the checker specification.
        #[getter]
        fn checker(&self) -> PyCid { self.0.checker.into() }

        /// Named input links.
        #[getter]
        fn inputs<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyMappingProxy>> {
            links(py, &self.0.inputs)
        }
    }
}

record! {
    /// Record the reproducible answer to a check request.
    CheckResult {
        #[new]
        #[pyo3(signature = (request, verdict, output=None, diagnostics=None, metrics=None))]
        fn new(
            request: &PyCid,
            verdict: &str,
            output: Option<&PyCid>,
            diagnostics: Option<String>,
            metrics: Option<&Bound<'_, PyMapping>>,
        ) -> PyResult<Self> {
            Self::checked(checker::CheckResult {
                request: request.dasl()?,
                verdict: verdict.parse().map_err(fail)?,
                output: output.map(PyCid::dasl).transpose()?,
                diagnostics,
                metrics: mapping(metrics, integer)?,
            })
        }

        /// DRISL link to the request.
        #[getter]
        fn request(&self) -> PyCid { self.0.request.into() }

        /// The checker's outcome.
        #[getter]
        fn verdict<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
            verdict_type(py)?.call1((self.0.verdict.as_str(),))
        }

        /// Optional DRISL link to structured output.
        #[getter]
        fn output(&self) -> Option<PyCid> { self.0.output.map(Into::into) }

        /// Optional explanation of the answer.
        #[getter]
        fn diagnostics(&self) -> Option<&str> { self.0.diagnostics.as_deref() }

        /// Named integer measurements that contribute to the answer's identity.
        #[getter]
        fn metrics<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyMappingProxy>> {
            Ok(PyMappingProxy::new(py, (&self.0.metrics).into_pyobject(py)?.as_mapping()))
        }
    }
}

record! {
    /// Describe one execution with an unsigned receipt.
    CheckRun {
        #[new]
        #[pyo3(signature = (result, exit_code, elapsed_ms, log=None, artifacts=None))]
        fn new(
            result: &PyCid,
            #[pyo3(from_py_with = integer)] exit_code: i64,
            #[pyo3(from_py_with = integer)] elapsed_ms: i64,
            log: Option<&PyCid>,
            artifacts: Option<&Bound<'_, PyMapping>>,
        ) -> PyResult<Self> {
            Self::checked(checker::CheckRun {
                result: result.dasl()?,
                exit_code,
                elapsed_ms,
                log: log.map(PyCid::dasl).transpose()?,
                artifacts: mapping(artifacts, link)?,
            })
        }

        /// DRISL link to the result.
        #[getter]
        fn result(&self) -> PyCid { self.0.result.into() }

        /// Exit code reported by the runner.
        #[getter]
        fn exit_code(&self) -> i64 { self.0.exit_code }

        /// Elapsed time in milliseconds.
        #[getter]
        fn elapsed_ms(&self) -> i64 { self.0.elapsed_ms }

        /// Optional link to the raw log bytes.
        #[getter]
        fn log(&self) -> Option<PyCid> { self.0.log.map(Into::into) }

        /// Named artifact links, including directory snapshots.
        #[getter]
        fn artifacts<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyMappingProxy>> {
            links(py, &self.0.artifacts)
        }
    }
}

pub(super) fn add(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("Verdict", verdict_type(m.py())?)?;
    m.add_class::<OciChecker>()?;
    m.add_class::<CheckRequest>()?;
    m.add_class::<CheckResult>()?;
    m.add_class::<CheckRun>()
}
