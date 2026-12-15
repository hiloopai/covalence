//! Convert Python history records and callbacks for the shared adapters.

mod commoncrawl;
mod osm;
mod wikipedia;
use std::ops::Bound as RangeBound;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use covalence_cas_prolly::Map;
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error, Get, Put};
use covalence_lib_cid::{Cid, Fact};
use covalence_lib_data::Bytes;
use covalence_lib_python::pyo3::{self, prelude::*, types::PyBytes, wrap_pyfunction};

use crate::{PyCas, PyCid, PyValue, clients, count, fail, maps};
use covalence_cas_history::{self as history, Adapter, Manifest, Projection, Source, Store};
use pyo3::{
    exceptions::{PyIndexError, PyKeyError},
    types::{PyDict, PyInt, PyString},
};
use serde_json::Value as Json;

type Rows = Vec<(Bytes, covalence_lib_dasl::Value)>;

impl super::PyCas {
    pub(super) fn history_rows(&self, py: Python<'_>, root: &PyCid) -> PyResult<Rows> {
        let map = Map::open(self.inner.clone(), root.dasl()?);
        py.detach(|| {
            map.range((RangeBound::<&[u8]>::Unbounded, RangeBound::Unbounded))?
                .collect::<Result<Rows, _>>()
        })
        .map_err(maps::error)
    }

    pub(super) fn history_lookup(
        &self,
        py: Python<'_>,
        root: &PyCid,
        key: &[u8],
    ) -> PyResult<(Option<PyValue>, u64, u64)> {
        let meter = Arc::new(ReadMeter {
            store: self.inner.clone(),
            blocks: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
        });
        let map = Map::open(meter.clone(), root.dasl()?);
        let value = py
            .detach(|| map.get(key))
            .map_err(maps::error)?
            .map(|inner| PyValue { inner });
        Ok((
            value,
            meter.blocks.load(Ordering::Relaxed),
            meter.bytes.load(Ordering::Relaxed),
        ))
    }
}

struct ReadMeter {
    store: Arc<dyn Cas>,
    blocks: AtomicU64,
    bytes: AtomicU64,
}

impl Get for ReadMeter {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        self.store.get_unchecked(key)
    }

    fn get_fact_unchecked(&self, key: &Cid) -> Result<Option<Fact>, Error> {
        let fact = self.store.get_fact_unchecked(key)?;
        if let Some(fact) = &fact {
            self.blocks.fetch_add(1, Ordering::Relaxed);
            self.bytes
                .fetch_add(fact.bytes().len() as u64, Ordering::Relaxed);
        }
        Ok(fact)
    }
}

impl AsyncGet for ReadMeter {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        covalence_cas_trait::ready(self.get_unchecked(key))
    }
}

impl Put for ReadMeter {
    fn put(&self, data: Bytes) -> Result<Cid, Error> {
        self.store.put(data)
    }
}

impl AsyncPut for ReadMeter {
    fn aput(&self, data: Bytes) -> CasFuture<'_, Cid> {
        self.store.aput(data)
    }
}

impl Cas for ReadMeter {}

fn error(e: history::Error) -> PyErr {
    use history::Error as E;
    match e {
        E::Cas { source }
        | E::Map {
            source: covalence_cas_prolly::Error::Cas { source },
        } => clients::cas_error(source),
        E::Map { source } => maps::error(source),
        E::Key { key } => PyKeyError::new_err(key),
        E::Index { index } => PyIndexError::new_err(index),
        E::Sequence {
            reason,
            expected,
            received,
        } => osm::sequence_error(reason, expected, received),
        E::Io { source } => source.into(),
        E::Process { code, command } => Python::attach(|py| {
            py.import("subprocess")
                .and_then(|m| m.getattr("CalledProcessError"))
                .and_then(|exc| exc.call1((code, command)))
                .map_or_else(|e| e, PyErr::from_value)
        }),
        other => fail(other),
    }
}

fn source(s: &Bound<'_, PyAny>) -> PyResult<Source> {
    if !s
        .get_type()
        .is(&s.py().import("covalence.history")?.getattr("Source")?)
    {
        return Err(fail("expected a source pin"));
    }
    Ok(Source {
        upstream: s.getattr("upstream")?.extract().map_err(fail)?,
        version: s.getattr("version")?.extract().map_err(fail)?,
        size: count(&s.getattr("size")?)?,
        sha256: s.getattr("sha256")?.extract().map_err(fail)?,
        attribution: s.getattr("attribution")?.extract().map_err(fail)?,
    })
}

fn projection(p: &Bound<'_, PyAny>) -> PyResult<Projection> {
    if !p
        .get_type()
        .is(&p.py().import("covalence.history")?.getattr("Projection")?)
    {
        return Err(fail("expected a history projection"));
    }
    let mut cursor = serde_json::Map::new();
    let d = p.getattr("cursor")?;
    for (k, v) in d.cast_exact::<PyDict>().map_err(fail)? {
        let key = k.extract::<String>().map_err(fail)?;
        let value = if v.is_exact_instance_of::<PyString>() {
            Json::from(v.extract::<String>()?)
        } else if v.is_exact_instance_of::<PyInt>() {
            v.extract::<u64>()
                .map(Json::from)
                .or_else(|_| v.extract::<i64>().map(Json::from))
                .map_err(fail)?
        } else {
            return Err(fail("expected a string or integer cursor value"));
        };
        cursor.insert(key, value);
    }
    Ok(Projection {
        roots: p
            .getattr("roots")?
            .cast_exact::<PyDict>()
            .map_err(fail)?
            .extract()
            .map_err(fail)?,
        cursor: Json::Object(cursor),
    })
}

fn manifest(m: &Bound<'_, PyAny>) -> PyResult<Manifest> {
    Ok(Manifest {
        schema: m.getattr("schema")?.extract().map_err(fail)?,
        source: source(&m.getattr("source")?)?,
        input_schema: m.getattr("input_schema")?.extract().map_err(fail)?,
        translation: m.getattr("translation")?.extract().map_err(fail)?,
        raw_root: m.getattr("raw_root")?.extract().map_err(fail)?,
        derived: projection(&m.getattr("derived")?)?,
    })
}

fn manifests(ms: &Bound<'_, PyAny>) -> PyResult<Vec<Manifest>> {
    ms.try_iter()?.map(|m| manifest(&m?)).collect()
}

fn source_to_py(py: Python<'_>, s: Source) -> PyResult<Py<PyAny>> {
    Ok(py
        .import("covalence.history")?
        .getattr("Source")?
        .call1((s.upstream, s.version, s.size, s.sha256, s.attribution))?
        .unbind())
}

fn projection_to_py(py: Python<'_>, p: Projection) -> PyResult<Py<PyAny>> {
    let cursor = PyDict::new(py);
    for (k, v) in p
        .cursor
        .as_object()
        .ok_or_else(|| fail("expected a cursor object"))?
    {
        if let Some(n) = v.as_u64() {
            cursor.set_item(k, n)?;
        } else if let Some(n) = v.as_i64() {
            cursor.set_item(k, n)?;
        } else {
            cursor.set_item(
                k,
                v.as_str()
                    .ok_or_else(|| fail("expected string or integer cursor fields"))?,
            )?;
        }
    }
    Ok(py
        .import("covalence.history")?
        .getattr("Projection")?
        .call1((p.roots, cursor))?
        .unbind())
}

// Preserve the supplied Python client on load. During replay use the isolated
// scratch CAS supplied by Rust, including for user-defined Adapter callbacks.
struct PyAdapter {
    schema: String,
    translation: String,
    derive: Py<PyAny>,
    input: Option<(Py<PyAny>, Py<PyBytes>)>,
}

impl PyAdapter {
    fn new(a: &Bound<'_, PyAny>) -> PyResult<Self> {
        Ok(Self {
            schema: a.getattr("input_schema")?.extract().map_err(fail)?,
            translation: a.getattr("translation")?.extract().map_err(fail)?,
            derive: a.getattr("derive")?.unbind(),
            input: None,
        })
    }
}

impl Adapter for PyAdapter {
    fn input_schema(&self) -> &str {
        &self.schema
    }
    fn translation(&self) -> &str {
        &self.translation
    }

    fn derive(&self, store: &Store, data: &[u8]) -> history::Result<Projection> {
        Python::attach(|py| {
            let derive = self.derive.bind(py);
            let p = if let Some((cas, bytes)) = &self.input {
                derive.call1((cas, bytes))?
            } else {
                let scratch = PyCas {
                    inner: store.clone(),
                    #[cfg(unix)]
                    sqlite_path: None,
                };
                derive.call1((scratch, PyBytes::new(py, data)))?
            };
            projection(&p)
        })
        .map_err(|e| {
            Error::Backend {
                source: Box::new(e),
            }
            .into()
        })
    }
}

/// Check a pinned source length and digest.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _history_check(py: Python<'_>, pin: &Bound<'_, PyAny>, data: &[u8]) -> PyResult<()> {
    let pin = source(pin)?;
    py.detach(|| pin.check(data)).map_err(error)
}

/// Check a v1 history manifest and its completed-part cursor.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _history_validate(record: &Bound<'_, PyAny>) -> PyResult<()> {
    manifest(record)?.validate().map_err(error)
}

/// Retain a pinned part and derive its indexes.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _history_load(
    py: Python<'_>,
    cas: Bound<'_, PyAny>,
    pin: &Bound<'_, PyAny>,
    adapter: &Bound<'_, PyAny>,
    data: Bound<'_, PyBytes>,
) -> PyResult<Py<PyAny>> {
    let source = source(pin)?;
    let store = clients::store(cas.clone());
    let mut adapter = PyAdapter::new(adapter)?;
    adapter.input = Some((cas.unbind(), data.clone().unbind()));
    let bytes = data.as_bytes();
    let m = py
        .detach(|| history::load(&store, &source, &adapter, bytes))
        .map_err(error)?;
    let cls = py.import("covalence.history")?.getattr("Manifest")?;
    let derived = projection_to_py(py, m.derived)?;
    Ok(cls
        .call1((
            m.schema,
            pin,
            m.input_schema,
            m.translation,
            m.raw_root,
            derived,
        ))?
        .unbind())
}

/// Replay the pinned part in scratch and check the derived graph in the supplied store.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _history_verify(
    py: Python<'_>,
    cas: Bound<'_, PyAny>,
    pin: &Bound<'_, PyAny>,
    adapter: &Bound<'_, PyAny>,
    record: &Bound<'_, PyAny>,
) -> PyResult<()> {
    let source = source(pin)?;
    let manifest = manifest(record)?;
    let store = clients::store(cas);
    let adapter = PyAdapter::new(adapter)?;
    py.detach(|| history::verify(&store, &source, &adapter, &manifest))
        .map_err(error)
}

pub(super) fn add(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.setattr("_history_check", wrap_pyfunction!(_history_check, module)?)?;
    module.setattr(
        "_history_validate",
        wrap_pyfunction!(_history_validate, module)?,
    )?;
    module.setattr("_history_load", wrap_pyfunction!(_history_load, module)?)?;
    module.setattr(
        "_history_verify",
        wrap_pyfunction!(_history_verify, module)?,
    )?;
    commoncrawl::add(module)?;
    osm::add(module)?;
    wikipedia::add(module)?;
    Ok(())
}
