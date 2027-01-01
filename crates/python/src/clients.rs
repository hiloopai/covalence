//! Bind the shared block clients, including synchronous Python providers.

use std::{collections::HashMap, sync::Arc};

use covalence_cas_client::{
    BlockCache, BlockRead, BlockWalk, StoreCache, VerifiedCas, WalkError, WriteBatch,
};
use covalence_cas_trait::{
    AsyncGet, AsyncPut, Cas, CasExt, CasFuture, Error, Get, GetExt, Put, ready,
};
use covalence_lib_cid::{Bdasl, Cid, Cid64, Codec, Dasl, Fact, Packed64};
use covalence_lib_dasl::DecodeProfile;
use covalence_lib_data::Bytes;
use covalence_lib_python::pyo3::{
    prelude::*,
    pybacked::PyBackedBytes,
    types::{PyBytes, PyDict, PyList, PyString},
};
use covalence_lib_telemetry::{Operation, operation};

use crate::{
    PyCas, PyCid, PyValue,
    cache::{PyMemoryLruCache, PyNoopCache},
    errors::Class,
    fail, raise, raise_as,
    telemetry::{provider, run},
};

pub(super) fn client_error(source: PyErr) -> Error {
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

pub(super) fn cid(key: impl Into<Cid64>) -> PyCid {
    PyCid { inner: key.into() }
}

struct PythonClient(Py<PyAny>);

fn block(value: Bound<'_, PyAny>) -> PyResult<Option<Bytes>> {
    if value.is_none() {
        return Ok(None);
    }
    if !value.is_instance_of::<PyBytes>() {
        return Err(raise_as(Class::Integrity, "expected an immutable block"));
    }
    Ok(Some(Bytes::from_owner(value.extract::<PyBackedBytes>()?)))
}

fn batch_ids(response: Bound<'_, PyAny>, max: usize) -> PyResult<Vec<Cid>> {
    let ids = response
        .cast::<PyList>()
        .map_err(|_| raise_as(Class::Integrity, "expected a list of CIDs"))?;
    if ids.len() > max {
        return Err(raise_as(
            Class::Integrity,
            "too many CIDs in batch response",
        ));
    }
    ids.iter().map(|id| key(&id)).collect()
}

impl Get for PythonClient {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        self.fetch((*key).into())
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

    fn put_many(&self, values: Vec<Bytes>) -> Result<Vec<Cid>, Error> {
        Python::attach(|py| {
            let client = self.0.bind(py);
            if !client.hasattr("put_many").map_err(client_error)? {
                return values.into_iter().map(|data| self.put(data)).collect();
            }
            let blocks: Vec<_> = values.iter().map(|data| PyBytes::new(py, data)).collect();
            let response = client
                .call_method1("put_many", (blocks,))
                .map_err(client_error)?;
            batch_ids(response, values.len()).map_err(client_error)
        })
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

impl PythonClient {
    fn fetch(&self, key: Cid64) -> Result<Option<Bytes>, Error> {
        Python::attach(|py| block(self.0.bind(py).call_method1("get", (cid(key),))?))
            .map_err(client_error)
    }

    fn batch(
        &self,
        keys: &[impl Copy + Into<Cid64>],
        max_bytes: u64,
    ) -> Result<Option<Vec<Option<Bytes>>>, Error> {
        Python::attach(|py| -> PyResult<_> {
            let client = self.0.bind(py);
            if !client.hasattr("get_many")? {
                return Ok(None);
            }
            let options = PyDict::new(py);
            options.set_item("max_bytes", max_bytes)?;
            let cids = keys.iter().copied().map(cid).collect::<Vec<_>>();
            let response = client.call_method("get_many", (cids,), Some(&options))?;
            let list = response
                .cast::<PyList>()
                .map_err(|_| raise_as(Class::Integrity, "expected a list of blocks"))?;
            if list.len() != keys.len() {
                return Err(raise_as(Class::Integrity, "incorrect CAS batch length"));
            }
            list.iter()
                .map(block)
                .collect::<PyResult<Vec<_>>>()
                .map(Some)
        })
        .map_err(client_error)
    }

    fn singles(&self, keys: &[Cid], mut remaining: u64) -> Result<Vec<Option<Fact>>, Error> {
        keys.iter()
            .map(|key| {
                let fact = self.get_fact(key)?;
                if let Some(f) = &fact {
                    remaining = remaining
                        .checked_sub(f.bytes().len() as u64)
                        .ok_or(Error::ByteLimit)?;
                }
                Ok(fact)
            })
            .collect()
    }
}

impl Cas for PythonClient {
    fn missing(&self, keys: &[Cid]) -> Result<Vec<Cid>, Error> {
        Python::attach(|py| {
            let client = self.0.bind(py);
            if !client.hasattr("missing").map_err(client_error)? {
                let mut missing = Vec::new();
                for key in keys {
                    if !self.has(key)? {
                        missing.push(*key);
                    }
                }
                return Ok(missing);
            }
            let ids: Vec<_> = keys.iter().copied().map(cid).collect();
            let response = client
                .call_method1("missing", (ids,))
                .map_err(client_error)?;
            batch_ids(response, keys.len()).map_err(client_error)
        })
    }

    fn get_facts_unchecked(
        &self,
        keys: &[Cid],
        max_bytes: u64,
    ) -> Result<Vec<Option<Fact>>, Error> {
        let blocks = self.batch(keys, max_bytes)?;
        let Some(blocks) = blocks else {
            return self.singles(keys, max_bytes);
        };
        keys.iter()
            .zip(blocks)
            .map(|(key, data)| {
                data.map(|data| Fact::new(*key, data).map_err(Error::from))
                    .transpose()
            })
            .collect()
    }
}

/// The result for one CID in a verified batch.
#[pyclass(frozen, name = "BlockRead", module = "covalence.cas")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct PyBlockRead(BlockRead<Packed64>);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyBlockRead {
    /// The requested CID, including its codec.
    #[getter]
    fn cid(&self) -> PyCid {
        cid(self.0.cid())
    }

    /// One of "verified", "missing" or "corrupt".
    #[getter]
    fn status(&self) -> &'static str {
        match self.0 {
            BlockRead::Verified(_) => "verified",
            BlockRead::Missing(_) => "missing",
            BlockRead::Corrupt(_) => "corrupt",
        }
    }

    /// The verified bytes, or None for a missing or corrupt block.
    #[getter]
    fn data<'py>(&self, py: Python<'py>) -> Option<Bound<'py, PyBytes>> {
        match &self.0 {
            BlockRead::Verified(fact) => Some(PyBytes::new(py, fact.bytes())),
            _ => None,
        }
    }
}

/// Check supplied bytes in CID order, including duplicates, without store access.
///
/// Supply None for a missing block. A wrong count raises IntegrityError.
/// Every occurrence, even corrupt data, counts toward max_bytes. Exceeding
/// it raises OverflowError and returns no partial result.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3", signature = (cids, blocks, *, max_bytes))]
fn verify_blocks(
    py: Python<'_>,
    cids: Vec<PyRef<'_, PyCid>>,
    blocks: Vec<Option<PyBackedBytes>>,
    #[pyo3(from_py_with = crate::count)] max_bytes: u64,
) -> PyResult<Vec<PyBlockRead>> {
    let keys: Vec<_> = cids.iter().map(|cid| cid.inner).collect();
    let blocks = blocks
        .into_iter()
        .map(|block| Ok(block.map(Bytes::from_owner)));
    py.detach(|| covalence_cas_client::verify_blocks(&keys, blocks, max_bytes))
        .map(|reads| reads.into_iter().map(PyBlockRead).collect())
        .map_err(cas_error)
}

/// Fetch blocks and report each result in request order as verify_blocks does.
///
/// Fetch each distinct CID once in first-occurrence order, using get_many
/// with max_bytes when available, otherwise get. Each occurrence counts
/// toward max_bytes, including corrupt bytes. Pass the source directly.
/// Provider errors, including failures raised by a verifying client, abort
/// the batch. Only returned bytes can be classified as corrupt.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3", signature = (client, cids, *, max_bytes))]
fn read_many(
    py: Python<'_>,
    client: Bound<'_, PyAny>,
    cids: Vec<PyRef<'_, PyCid>>,
    #[pyo3(from_py_with = crate::count)] max_bytes: u64,
) -> PyResult<Vec<PyBlockRead>> {
    if cids.is_empty() {
        return Ok(Vec::new());
    }
    let keys: Vec<_> = cids.iter().map(|cid| cid.inner).collect();
    let client = PythonClient(client.unbind());
    py.detach(|| {
        let mut indices = HashMap::new();
        let mut distinct = Vec::new();
        let mut counts = Vec::new();
        for &key in &keys {
            let index = indices.entry(key).or_insert_with(|| {
                distinct.push(key);
                counts.push(0_u64);
                distinct.len() - 1
            });
            counts[*index] += 1;
        }

        let mut batch = client.batch(&distinct, max_bytes)?.map(Vec::into_iter);
        let mut remaining = max_bytes;
        let mut reads = Vec::with_capacity(distinct.len());
        for (key, count) in distinct.into_iter().zip(counts) {
            let data = match &mut batch {
                Some(blocks) => blocks.next().ok_or(Error::Mismatch)?,
                None => client.fetch(key)?,
            };
            if let Some(bytes) = &data {
                let charge = (bytes.len() as u64)
                    .checked_mul(count)
                    .ok_or(Error::ByteLimit)?;
                remaining = remaining.checked_sub(charge).ok_or(Error::ByteLimit)?;
            }
            reads.push(BlockRead::verify(key, data)?);
        }
        Ok(keys
            .iter()
            .map(|key| PyBlockRead(reads[indices[key]].clone()))
            .collect())
    })
    .map_err(cas_error)
}

fn keys(cids: &[PyRef<'_, PyCid>]) -> PyResult<Vec<Cid>> {
    cids.iter().map(|cid| cid.key()).collect()
}

/// The size of each block of a batch, or None if missing.
fn sizes(facts: &[Option<Fact>]) -> impl Iterator<Item = Option<u64>> {
    let size = |fact: &Fact| fact.bytes().len() as u64;
    facts.iter().map(move |fact| fact.as_ref().map(size))
}

pub(crate) fn get_many<'py>(
    py: Python<'py>,
    span: impl FnOnce() -> Operation,
    cids: Vec<PyRef<'_, PyCid>>,
    memory: Option<&PyMemoryLruCache>,
    read: impl FnOnce(&[Cid]) -> Result<Vec<Option<Fact>>, Error> + Send,
) -> PyResult<Vec<Option<Bound<'py, PyBytes>>>> {
    let keys = keys(&cids)?;
    let span = span();
    span.batch(keys.len());
    let facts = run(
        py,
        span,
        || py.detach(|| read(&keys)).map_err(cas_error),
        |span, facts| span.blocks(sizes(facts)),
    )?;
    Ok(facts
        .into_iter()
        .map(|fact| fact.map(|f| export(py, memory, &f)))
        .collect())
}

fn export<'py>(
    py: Python<'py>,
    memory: Option<&PyMemoryLruCache>,
    fact: &Fact,
) -> Bound<'py, PyBytes> {
    memory
        .and_then(|cache| cache.export(py, fact))
        .unwrap_or_else(|| PyBytes::new(py, fact.bytes()))
}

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
            .store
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

struct MemoryCache(Arc<Py<PyMemoryLruCache>>);

impl BlockCache for MemoryCache {
    fn lookup(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        Ok(self.lookup_fact(key)?.map(|f| f.bytes().clone()))
    }

    fn lookup_fact(&self, key: &Cid) -> Result<Option<Fact>, Error> {
        self.0.get().get_block(key)
    }

    fn retained_fact(&self, key: &Cid) -> Result<Option<Fact>, Error> {
        Ok(self.0.get().retained_block(key))
    }

    fn fill(&self, key: &Cid, bytes: Bytes) -> Result<(), Error> {
        self.fill_fact(Fact::new(*key, bytes)?)
    }

    fn fill_fact(&self, fact: Fact) -> Result<(), Error> {
        self.0.get().set_block(fact);
        Ok(())
    }
}

/// Check a client's write receipts and the bytes of every read.
#[pyclass(frozen, subclass, name = "VerifiedCas", module = "covalence.cas")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct PyVerifiedCas {
    store: Arc<dyn Cas>,
    memory: Option<Arc<Py<PyMemoryLruCache>>>,
}

impl PyVerifiedCas {
    fn memory(&self) -> Option<&PyMemoryLruCache> {
        self.memory.as_ref().map(|cache| cache.get())
    }
}

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyVerifiedCas {
    #[new]
    fn new(client: Bound<'_, PyAny>) -> Self {
        Self {
            store: VerifiedCas::new(store(client)).into_dyn(),
            memory: None,
        }
    }

    /// Store data and require its exact raw BLAKE3 write receipt.
    #[pyo3(signature=(data, /))]
    fn put(slf: &Bound<'_, Self>, data: PyBackedBytes) -> PyResult<PyCid> {
        let (py, store) = (slf.py(), &slf.get().store);
        let span = operation!("cas.put", provider(slf));
        span.bytes(data.len() as u64);
        let put = || {
            py.detach(|| store.put(Bytes::from_owner(data)))
                .map(cid)
                .map_err(cas_error)
        };
        run(py, span, put, |_, _| {})
    }

    /// Verify returned bytes against the requested CID, or return None.
    #[pyo3(signature=(cid, /))]
    fn get<'py>(slf: &Bound<'py, Self>, cid: &PyCid) -> PyResult<Option<Bound<'py, PyBytes>>> {
        let (py, store) = (slf.py(), &slf.get().store);
        let key = cid.key()?;
        let data = run(
            py,
            operation!("cas.get", provider(slf)),
            || py.detach(|| store.get_fact(&key)).map_err(cas_error),
            |span, data| span.block(data.as_ref().map(|data| data.bytes().len() as u64)),
        )?;
        Ok(data.map(|fact| export(py, slf.get().memory(), &fact)))
    }
    /// Read verified blocks in order, returning None for missing entries.
    ///
    /// Send distinct misses together when the upstream supports get_many.
    /// Each occurrence, including a cache hit, counts against `max_bytes`.
    /// OverflowError means the batch exceeds that limit. No partial result is
    /// returned. A client with only get can read a whole block before the check.
    #[pyo3(signature=(cids, *, max_bytes))]
    fn get_many<'py>(
        slf: &Bound<'py, Self>,
        cids: Vec<PyRef<'_, PyCid>>,
        #[pyo3(from_py_with = crate::count)] max_bytes: u64,
    ) -> PyResult<Vec<Option<Bound<'py, PyBytes>>>> {
        let span = || operation!("cas.get_many", provider(slf));
        if !slf.is_exact_instance_of::<Self>() && !slf.is_exact_instance_of::<PyCachedCas>() {
            // An inherited batch method must respect a subclass's get implementation.
            let client = PythonClient(slf.clone().into_any().unbind());
            return get_many(slf.py(), span, cids, None, |keys| {
                client.singles(keys, max_bytes)
            });
        }
        let store = &slf.get().store;
        get_many(slf.py(), span, cids, slf.get().memory(), |keys| {
            store.get_facts(keys, max_bytes)
        })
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
        let mut memory = None;
        let cached = if cache.is_exact_instance_of::<PyMemoryLruCache>()
            || cache.is_exact_instance_of::<PyNoopCache>()
        {
            let handle = Arc::new(cache.cast_into()?.unbind());
            memory = Some(handle.clone());
            client.with_cache(MemoryCache(handle)).into_dyn()
        } else if cache.hasattr("set")? {
            client.with_cache(PythonClient(cache.unbind())).into_dyn()
        } else {
            client.with_cache(StoreCache(store(cache))).into_dyn()
        };
        Ok(PyClassInitializer::from(PyVerifiedCas {
            store: cached,
            memory,
        })
        .add_subclass(Self))
    }
}

/// Buffer writes privately while building a graph of content-addressed blocks.
///
/// Use one batch per publication. The store sees its own writes and reads
/// other blocks through upstream. Put a shared cache on upstream so it only
/// retains acknowledged writes. Publish links only after flush succeeds.
///
/// Each distinct pending block costs its length plus 32 bytes. Writes
/// that do not fit go straight to upstream. Dropping a batch discards any
/// unflushed blocks. Failed operations may leave unreferenced blocks upstream.
#[pyclass(frozen, name = "WriteBatch", module = "covalence.cas")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct PyWriteBatch(Arc<WriteBatch>);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyWriteBatch {
    #[new]
    #[pyo3(signature = (upstream, *, max_bytes))]
    fn new(
        upstream: Bound<'_, PyAny>,
        #[pyo3(from_py_with = crate::count)] max_bytes: usize,
    ) -> Self {
        Self(Arc::new(WriteBatch::new(store(upstream), max_bytes)))
    }

    /// A native store whose buffered write receipts are provisional until flush.
    #[getter]
    fn store(&self) -> PyCas {
        PyCas {
            inner: self.0.clone(),
            #[cfg(unix)]
            sqlite_path: None,
        }
    }

    /// Store pending blocks, check every receipt and return the number flushed.
    ///
    /// Finish writing before calling flush. A failed flush retains the pending
    /// blocks and does not authorize publication.
    fn flush(&self, py: Python<'_>) -> PyResult<usize> {
        run(
            py,
            operation!("cas.flush", "writebatch"),
            || py.detach(|| self.0.flush()).map_err(cas_error),
            |span, blocks| span.batch(*blocks),
        )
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

pub(super) fn key(obj: &Bound<'_, PyAny>) -> PyResult<Cid> {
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
    let span = operation!("cas.put_typed", provider(&client));
    let store = store(client);
    let put = || {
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
        let size = encoded.len() as u64;
        let raw = covalence_cas_client::put_verified(&store, encoded.into()).map_err(cas_error)?;
        Ok((Cid::<Bdasl>::from(raw).with_codec(Codec::Drisl), size))
    };
    let (cid, _) = run(
        py,
        span,
        || py.detach(put),
        |span, (_, size)| span.bytes(*size),
    )?;
    Ok(cid.into())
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
    let span = operation!("cas.get_typed", provider(&client));
    let store = store(client);
    let get = || covalence_cas_client::get_drisl(&store, key, profile);
    let record = run(
        py,
        span,
        || py.detach(get).map_err(cas_error),
        |span, record| span.hit(record.is_some()),
    )?;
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

pub(super) fn walk_error(error: WalkError) -> PyErr {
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
    window: std::num::NonZeroUsize,
    ready: std::vec::IntoIter<(Cid, Bytes)>,
    store: Arc<dyn Cas>,
}

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Blocks {
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__<'py>(&mut self, py: Python<'py>) -> PyResult<Option<(PyCid, Bound<'py, PyBytes>)>> {
        let block = if self.window.get() == 1 {
            py.detach(|| self.walk.next_block(&self.store))
                .map_err(walk_error)?
        } else {
            if self.ready.len() == 0 {
                self.ready = py
                    .detach(|| self.walk.next_batch(&self.store, self.window))
                    .map_err(walk_error)?
                    .into_iter();
            }
            self.ready.next()
        };
        Ok(block.map(|(key, bytes)| (cid(key), PyBytes::new(py, &bytes))))
    }
}

/// Yield each reachable CID and its verified bytes once, in breadth-first order.
///
/// Only DRISL blocks are decoded for links. Distinct codecs count separately.
/// The count includes pending links. A positive window above one batches up to
/// that many pending reads within the remaining byte budget. The default reads
/// one block at a time and checks the budget after each read.
/// Invalid or exceeded limits raise ValueError. Missing blocks raise StoreError.
/// Corrupt blocks or malformed links raise IntegrityError. Earlier blocks
/// may already have been yielded. Python provider exceptions propagate unchanged.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3", signature=(client, roots, *, max_blocks, max_bytes, window=1))]
fn walk_blocks(
    client: Bound<'_, PyAny>,
    roots: &Bound<'_, PyAny>,
    #[pyo3(from_py_with = crate::count)] max_blocks: usize,
    #[pyo3(from_py_with = crate::count)] max_bytes: u64,
    #[pyo3(from_py_with = crate::count)] window: usize,
) -> PyResult<Blocks> {
    let window =
        std::num::NonZeroUsize::new(window).ok_or_else(|| fail("window must be positive"))?;
    let mut walk = BlockWalk::new(max_blocks, max_bytes);
    for root in roots.try_iter()? {
        walk.add_root(key(&root?)?).map_err(walk_error)?;
    }
    Ok(Blocks {
        walk,
        window,
        ready: Default::default(),
        store: store(client),
    })
}

pub(super) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyBlockRead>()?;
    m.add_class::<PyVerifiedCas>()?;
    m.add_class::<PyCachedCas>()?;
    m.add_class::<PyWriteBatch>()?;
    for f in [
        wrap_pyfunction!(link, m)?,
        wrap_pyfunction!(verify_blocks, m)?,
        wrap_pyfunction!(read_many, m)?,
        wrap_pyfunction!(walk_blocks, m)?,
    ] {
        f.setattr("__module__", "covalence.cas")?;
        m.add_function(f)?;
    }
    m.setattr("_put_record", wrap_pyfunction!(_put_record, m)?)?;
    m.setattr("_get_record", wrap_pyfunction!(_get_record, m)?)?;
    m.setattr("_decode_record", wrap_pyfunction!(_decode_record, m)?)
}
