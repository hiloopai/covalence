//! Lean export, checking and artifact inspection bindings.
use covalence_cas_client::WalkError;
use covalence_lean_export::{Dag, Export, Limits, StoreError};
use covalence_lib_python::pyo3;
use pyo3::{exceptions::PyKeyError, prelude::*, types::PyBytes};
use std::{collections::BTreeMap, path::PathBuf, time::Duration};

use crate::{PyCid, clients, fail};

/// A structurally validated Lean-NDJSON 3.1.0 export; this does not check proofs.
#[pyclass(frozen, name = "LeanExport", module = "covalence")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct PyExport {
    export: Export,
}
#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyExport {
    /// Decode NDJSON with byte, line and event budgets.
    #[staticmethod]
    #[pyo3(signature=(data, *, max_bytes=268435456, max_line_bytes=16777216, max_events=4000000))]
    fn from_ndjson(
        data: &[u8],
        max_bytes: usize,
        max_line_bytes: usize,
        max_events: usize,
    ) -> PyResult<Self> {
        Ok(Self {
            export: Export::parse(
                data,
                Limits {
                    bytes: max_bytes,
                    line_bytes: max_line_bytes,
                    events: max_events,
                },
            )
            .map_err(fail)?,
        })
    }
    /// Return the export as one compact JSON event per line.
    fn to_ndjson<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, &self.export.to_ndjson())
    }
    /// Return the manifest CID and a dictionary of CID to encoded DRISL blocks.
    fn to_dag<'py>(
        &self,
        py: Python<'py>,
    ) -> PyResult<(String, BTreeMap<String, Bound<'py, PyBytes>>)> {
        let dag = self.export.to_dag().map_err(fail)?;
        let blocks = dag
            .blocks()
            .iter()
            .map(|(cid, v)| Ok((cid.clone(), PyBytes::new(py, &v.encode().map_err(fail)?))))
            .collect::<PyResult<_>>()?;
        Ok((dag.root().into(), blocks))
    }
    /// Verify supplied DAG blocks and reconstruct a validated NDJSON export.
    #[staticmethod]
    #[pyo3(signature=(root, blocks, *, max_bytes=268435456))]
    fn from_dag(
        root: String,
        blocks: BTreeMap<String, Vec<u8>>,
        max_bytes: usize,
    ) -> PyResult<Self> {
        let mut total = 0usize;
        for b in blocks.values() {
            total = total
                .checked_add(b.len())
                .ok_or_else(|| fail("byte overflow"))?;
            if total > max_bytes {
                return Err(fail("DAG exceeds byte budget"));
            }
        }
        let values = blocks
            .into_iter()
            .map(|(k, b)| Ok((k, covalence_lib_dasl::Value::decode(&b).map_err(fail)?)))
            .collect::<PyResult<_>>()?;
        let limits = Limits {
            bytes: max_bytes,
            ..Limits::default()
        };
        let dag = Dag::from_blocks(root, values, limits).map_err(fail)?;
        Ok(Self {
            export: Export::parse(dag.to_ndjson(), limits).map_err(fail)?,
        })
    }
    /// Return declaration dependency names as JSON, preserving name segments.
    #[pyo3(signature=(max_visits=20000000))]
    fn dependencies(&self, max_visits: usize) -> PyResult<String> {
        serde_json::to_string(&self.export.dependencies(max_visits).map_err(fail)?).map_err(fail)
    }
    /// Compute the declaration-closure CID of an axiom in a trusted export.
    fn axiom_closure_digest(&self, py: Python<'_>, name: &str) -> PyResult<String> {
        py.detach(|| covalence_lean_check::AllowedAxiom::from_trusted_export(&self.export, name))
            .map(|entry| entry.closure_digest)
            .map_err(fail)
    }

    /// Run a pinned nanoda executable with an explicit axiom policy and timeout.
    #[pyo3(signature=(executable, digest, allowed_axioms=None, *, timeout=60.0, threads=1, nat_extension=false, string_extension=false))]
    #[allow(clippy::too_many_arguments)]
    fn check_nanoda(
        &self,
        py: Python<'_>,
        executable: PathBuf,
        digest: String,
        allowed_axioms: Option<Vec<(String, String)>>,
        timeout: f64,
        threads: usize,
        nat_extension: bool,
        string_extension: bool,
    ) -> PyResult<String> {
        use covalence_lean_check::{
            AllowedAxiom, BackendIdentity, Checker, Nanoda, Outcome, Policy, Request,
        };
        if !timeout.is_finite() || timeout < 0.0 || timeout > 86400.0 {
            return Err(fail("timeout must be between zero and 86400 seconds"));
        }
        let backend = Nanoda {
            executable,
            identity: BackendIdentity {
                name: "nanoda".into(),
                digest,
            },
            threads,
        };
        let policy = Policy {
            allowed_axioms: allowed_axioms
                .unwrap_or_default()
                .into_iter()
                .map(|(name, closure_digest)| AllowedAxiom {
                    name,
                    closure_digest,
                })
                .collect(),
            nat_extension,
            string_extension,
        };
        let outcome = py.detach(|| {
            backend.check(Request {
                export: &self.export,
                policy: &policy,
                timeout: Duration::from_secs_f64(timeout),
            })
        });
        let (status, message) = match outcome {
            Outcome::Accepted => ("accepted", None),
            Outcome::Rejected(m) => ("rejected", Some(m)),
            Outcome::Declined(m) => ("declined", Some(m)),
            Outcome::Failed(m) => ("failed", Some(m)),
            Outcome::TimedOut => ("timed_out", None),
        };
        Ok(serde_json::json!({"status":status,"message":message}).to_string())
    }
}
/// Decode local-module facts from the explicitly supplied ordered object-file parts.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn lean_olean_facts(py: Python<'_>, module: String, parts: Vec<PathBuf>) -> PyResult<String> {
    py.detach(|| {
        let mut m = covalence_lean_olean::format::Heap::read(&parts)
            .and_then(covalence_lean_olean::Module::from_heap)
            .map_err(fail)?;
        serde_json::to_string(&m.facts(&module).map_err(fail)?).map_err(fail)
    })
}

/// Read local-module facts, including sibling server and private parts.
///
/// Use only trusted compiler artifacts. Semantic decoding has no traversal
/// budget and supports the tested Lean 4.35.0-rc4 layout.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn olean_facts(py: Python<'_>, module: String, path: PathBuf) -> PyResult<Bound<'_, PyAny>> {
    let parts = py.detach(|| covalence_lean_olean::module_parts(&path));
    let facts = lean_olean_facts(py, module, parts)?;
    py.import("json")?.call_method1("loads", (facts,))
}

fn store_error(error: StoreError) -> PyErr {
    match error {
        StoreError::Write { source }
        | StoreError::Walk {
            source: WalkError::Cas { source },
        } => clients::cas_error(source),
        StoreError::Walk {
            source: WalkError::Missing { cid },
        } => PyKeyError::new_err(cid.to_string()),
        error => fail(error),
    }
}

/// Store a linked export's DRISL blocks and return its manifest CID.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn put_export(py: Python<'_>, cas: Bound<'_, PyAny>, export: &PyExport) -> PyResult<PyCid> {
    let store = clients::store(cas);
    py.detach(|| export.export.put(&*store))
        .map(Into::into)
        .map_err(store_error)
}

/// Fetch and verify a linked export within byte and block budgets.
///
/// Missing blocks raise KeyError. A store may fetch a whole block before
/// the byte limit is checked.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3", signature=(cas, root, *, max_bytes=268435456, max_blocks=4000000))]
fn get_export(
    py: Python<'_>,
    cas: Bound<'_, PyAny>,
    root: &PyCid,
    #[pyo3(from_py_with = crate::count)] max_bytes: usize,
    #[pyo3(from_py_with = crate::count)] max_blocks: usize,
) -> PyResult<PyExport> {
    let store = clients::store(cas);
    let root = root.key()?;
    let limits = Limits {
        bytes: max_bytes,
        ..Limits::default()
    };
    py.detach(|| Export::get(&*store, root, limits, max_blocks))
        .map(|export| PyExport { export })
        .map_err(store_error)
}

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyExport>()?;
    for func in [
        wrap_pyfunction!(lean_olean_facts, m)?,
        wrap_pyfunction!(olean_facts, m)?,
        wrap_pyfunction!(put_export, m)?,
        wrap_pyfunction!(get_export, m)?,
    ] {
        func.setattr("__module__", "covalence.lean")?;
        m.add_function(func)?;
    }
    Ok(())
}
