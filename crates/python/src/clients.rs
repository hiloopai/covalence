//! Bind the shared block clients, including synchronous Python providers.

use std::sync::Arc;

use covalence_cas_client::{BlockCache, BlockWalk, StoreCache, VerifiedCas, WalkError};
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error, Get, Put, ready};
use covalence_lib_cid::{Bdasl, Cid, Codec, Dasl};
use covalence_lib_dasl::DecodeProfile;
use covalence_lib_data::Bytes;
use covalence_lib_python::pyo3::{
    prelude::*,
    pybacked::PyBackedBytes,
    types::{PyBytes, PyDict, PyString},
};

use crate::{
    PyCas, PyCid, PyValue,
    cache::{PyMemoryLruCache, PyNoopCache},
    errors::Class,
    fail, raise, raise_as,
};

fn client_error(source: PyErr) -> Error {
    Error::Backend {
        source: Box::new(source),
    }
}

pub(crate) fn cas_error(error: Error) -> PyErr {
    match error {
        Error::Backend { source } => match source.downcast::<PyErr>() {
            Ok(original) => *original,
            Err(source) => raise(Error::Backend { source }),
        },
        Error::InvalidDrisl { source } => {
            let err = raise_as(Class::Integrity, "invalid DRISL block for this profile");
            Python::attach(|py| err.set_cause(py, Some(fail(source))));
            err
        }
        Error::Check { source } if matches!(*source, covalence_lib_cid::Error::Mismatch) => {
            raise_as(Class::Integrity, "block does not match the requested CID")
        }
        error => raise(error),
    }
}

fn cid(key: Cid) -> PyCid {
    PyCid { inner: key.into() }
}

struct PythonClient(Py<PyAny>);

impl Get for PythonClient {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        Python::attach(|py| {
            let value = self.0.bind(py).call_method1("get", (cid(*key),))?;
            if value.is_none() {
                return Ok(None);
            }
            if !value.is_instance_of::<PyBytes>() {
                return Err(raise_as(Class::Integrity, "expected an immutable block"));
            }
            Ok(Some(Bytes::from_owner(value.extract::<PyBackedBytes>()?)))
        })
        .map_err(client_error)
    }
}

impl Put for PythonClient {
    fn put(&self, data: Bytes) -> Result<Cid, Error> {
        Python::attach(|py| {
            let receipt = self
                .0
                .bind(py)
                .call_method1("put", (PyBytes::new(py, &data),))?;
            receipt
                .cast::<PyCid>()
                .ok()
                .and_then(|cid| cid.get().key().ok())
                .ok_or_else(|| raise_as(Class::Integrity, "invalid CAS write receipt"))
        })
        .map_err(client_error)
    }
}

impl AsyncGet for PythonClient {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl AsyncPut for PythonClient {
    fn aput(&self, data: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(data))
    }
}

impl Cas for PythonClient {}

/// Use native handles directly. Honor overrides on Python subclasses.
pub(crate) fn store(client: Bound<'_, PyAny>) -> Arc<dyn Cas> {
    if let Ok(cas) = client.cast::<PyCas>() {
        cas.get().inner.clone()
    } else if client.is_exact_instance_of::<PyVerifiedCas>()
        || client.is_exact_instance_of::<PyCachedCas>()
    {
        client
            .cast::<PyVerifiedCas>()
            .expect("native client")
            .get()
            .0
            .clone()
    } else {
        Arc::new(PythonClient(client.unbind()))
    }
}

impl BlockCache for PythonClient {
    fn lookup(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        self.get_unchecked(key)
    }

    fn fill(&self, key: &Cid, bytes: Bytes) -> Result<(), Error> {
        Python::attach(|py| {
            let options = PyDict::new(py);
            options.set_item("cost", bytes.len().max(1))?;
            self.0.bind(py).call_method(
                "set",
                (cid(*key), PyBytes::new(py, &bytes)),
                Some(&options),
            )?;
            Ok(())
        })
        .map_err(client_error)
    }
}

struct MemoryCache(Py<PyMemoryLruCache>);

impl BlockCache for MemoryCache {
    fn lookup(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        self.0.get().get_block((*key).into()).map_err(client_error)
    }

    fn fill(&self, key: &Cid, bytes: Bytes) -> Result<(), Error> {
        self.0.get().set_block((*key).into(), bytes);
        Ok(())
    }
}

/// Check a client's write receipts and the bytes of every read.
#[pyclass(frozen, subclass, name = "VerifiedCas", module = "covalence.cas")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct PyVerifiedCas(Arc<dyn Cas>);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyVerifiedCas {
    #[new]
    fn new(client: Bound<'_, PyAny>) -> Self {
        Self(VerifiedCas::new(store(client)).into_dyn())
    }

    /// Store data and require its exact raw BLAKE3 write receipt.
    #[pyo3(signature=(data, /))]
    fn put(&self, py: Python<'_>, data: PyBackedBytes) -> PyResult<PyCid> {
        py.detach(|| self.0.put(Bytes::from_owner(data)))
            .map(cid)
            .map_err(cas_error)
    }

    /// Verify returned bytes against the requested CID, or return None.
    #[pyo3(signature=(cid, /))]
    fn get<'py>(&self, py: Python<'py>, cid: &PyCid) -> PyResult<Option<Bound<'py, PyBytes>>> {
        let key = cid.key()?;
        let data = py.detach(|| self.0.get(&key)).map_err(cas_error)?;
        Ok(data.map(|bytes| PyBytes::new(py, &bytes)))
    }
}

/// Cache verified reads and writes for one upstream authority.
///
/// Use a key-value cache or a writable CAS. Only a miss falls through.
/// Hits bypass upstream access and availability checks. Cache errors
/// propagate even after a successful upstream write.
#[pyclass(frozen, subclass, extends=PyVerifiedCas, name="CachedCas", module="covalence.cas")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct PyCachedCas;

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyCachedCas {
    #[new]
    fn new(
        cache: Bound<'_, PyAny>,
        upstream: Bound<'_, PyAny>,
    ) -> PyResult<PyClassInitializer<Self>> {
        let client = VerifiedCas::new(store(upstream));
        let cached = if cache.is_exact_instance_of::<PyMemoryLruCache>()
            || cache.is_exact_instance_of::<PyNoopCache>()
        {
            client
                .with_cache(MemoryCache(cache.cast_into()?.unbind()))
                .into_dyn()
        } else if cache.hasattr("set")? {
            client.with_cache(PythonClient(cache.unbind())).into_dyn()
        } else {
            client.with_cache(StoreCache(store(cache))).into_dyn()
        };
        Ok(PyClassInitializer::from(PyVerifiedCas(cached)).add_subclass(Self))
    }
}

pub(super) fn profile_for(name: &str) -> PyResult<DecodeProfile> {
    match name {
        "bdasl" => Ok(DecodeProfile::Bdasl),
        "strict" => Ok(DecodeProfile::Strict),
        _ => Err(fail("expected strict or bdasl")),
    }
}

/// Accept a raw or DRISL CID or its canonical text.
///
/// "strict" requires SHA-256. "bdasl" also allows BLAKE3.
/// Invalid links or profiles raise ValueError.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3", signature=(value, *, profile="bdasl"))]
fn link<'py>(value: Bound<'py, PyAny>, profile: &str) -> PyResult<Bound<'py, PyCid>> {
    let profile = profile_for(profile)?;
    let cid = if let Ok(text) = value.cast::<PyString>() {
        Bound::new(value.py(), PyCid::from_text(text.to_str()?)?)?
    } else {
        value
            .cast_into::<PyCid>()
            .map_err(|_| fail("expected a CID or its text"))?
    };
    cid.get().dasl()?;
    if profile == DecodeProfile::Strict {
        cid.get()
            .inner
            .cast::<Dasl>()
            .map_err(|_| fail("strict links require SHA-256"))?;
    }
    Ok(cid)
}

fn key(obj: &Bound<'_, PyAny>) -> PyResult<Cid> {
    obj.cast::<PyCid>()
        .ok()
        .and_then(|cid| cid.get().key().ok())
        .ok_or_else(|| {
            raise_as(
                Class::Integrity,
                "expected a CID with a digest of at most 32 bytes",
            )
        })
}

#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _put_record(
    py: Python<'_>,
    client: Bound<'_, PyAny>,
    value: &PyValue,
    validated: &PyValue,
    profile: &str,
) -> PyResult<PyCid> {
    let profile = profile_for(profile)?;
    let store = store(client);
    py.detach(|| {
        if value.inner != validated.inner {
            return Err(raise_as(
                Class::Schema,
                "record does not round-trip canonically through the schema",
            ));
        }
        let encoded = value
            .inner
            .encode_with_profile(profile)
            .map_err(|error| raise_as(Class::Schema, error))?;
        let raw = covalence_cas_client::put_verified(&store, encoded.into()).map_err(cas_error)?;
        Ok(Cid::<Bdasl>::from(raw).with_codec(Codec::Drisl).into())
    })
}

#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _get_record(
    py: Python<'_>,
    client: Bound<'_, PyAny>,
    cid: &Bound<'_, PyAny>,
    profile: &str,
) -> PyResult<Option<PyValue>> {
    let profile = profile_for(profile)?;
    let key = key(cid)?;
    let store = store(client);
    let record = py
        .detach(|| covalence_cas_client::get_drisl(&store, key, profile))
        .map_err(cas_error)?;
    Ok(record.map(|inner| PyValue { inner }))
}

#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _decode_record(
    py: Python<'_>,
    cid: &Bound<'_, PyAny>,
    data: PyBackedBytes,
    profile: &str,
) -> PyResult<PyValue> {
    let profile = profile_for(profile)?;
    let key = key(cid)?;
    let inner = py
        .detach(|| covalence_cas_client::decode_drisl(key, Bytes::from_owner(data), profile))
        .map_err(cas_error)?;
    Ok(PyValue { inner })
}

fn walk_error(error: WalkError) -> PyErr {
    match error {
        WalkError::Cas { source } => cas_error(source),
        WalkError::Missing { .. } => raise_as(Class::Store, error),
        WalkError::ByteLimit | WalkError::BlockLimit => fail(error),
        _ => raise_as(Class::Integrity, error),
    }
}

#[pyclass(name = "_Blocks", module = "covalence.cas")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct Blocks {
    walk: BlockWalk,
    store: Arc<dyn Cas>,
}

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Blocks {
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__<'py>(&mut self, py: Python<'py>) -> PyResult<Option<(PyCid, Bound<'py, PyBytes>)>> {
        let block = py
            .detach(|| self.walk.next_block(&self.store))
            .map_err(walk_error)?;
        Ok(block.map(|(key, bytes)| (cid(key), PyBytes::new(py, &bytes))))
    }
}

/// Yield each reachable CID and its verified bytes once, in breadth-first order.
///
/// Only DRISL blocks are decoded for links. Distinct codecs count separately.
/// The count includes pending links. The byte limit applies after a whole read.
/// Invalid or exceeded limits raise ValueError. Missing blocks raise StoreError.
/// Corrupt blocks or malformed links raise IntegrityError. Earlier blocks
/// may already have been yielded.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3", signature=(client, roots, *, max_blocks, max_bytes))]
fn walk_blocks(
    client: Bound<'_, PyAny>,
    roots: &Bound<'_, PyAny>,
    #[pyo3(from_py_with = crate::count)] max_blocks: usize,
    #[pyo3(from_py_with = crate::count)] max_bytes: u64,
) -> PyResult<Blocks> {
    let mut walk = BlockWalk::new(max_blocks, max_bytes);
    for root in roots.try_iter()? {
        walk.add_root(key(&root?)?).map_err(walk_error)?;
    }
    Ok(Blocks {
        walk,
        store: store(client),
    })
}

pub(super) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyVerifiedCas>()?;
    m.add_class::<PyCachedCas>()?;
    for f in [
        wrap_pyfunction!(link, m)?,
        wrap_pyfunction!(walk_blocks, m)?,
    ] {
        f.setattr("__module__", "covalence.cas")?;
        m.add_function(f)?;
    }
    m.setattr("_put_record", wrap_pyfunction!(_put_record, m)?)?;
    m.setattr("_get_record", wrap_pyfunction!(_get_record, m)?)?;
    m.setattr("_decode_record", wrap_pyfunction!(_decode_record, m)?)
}
