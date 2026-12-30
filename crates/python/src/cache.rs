//! Bridge hashable Python keys and arbitrary values to the shared cache.

use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use covalence_cas_client::cache_key;
use covalence_cas_trait::Error;
use covalence_lib_cache::{Cache, MemoryLruCache};
use covalence_lib_cid::{Cid, Cid64, Fact};
use covalence_lib_data::Bytes;
use covalence_lib_python::pyo3::{
    PyTraverseError, PyVisit,
    exceptions::PyKeyError,
    prelude::*,
    pybacked::PyBackedBytes,
    types::{PyByteArray, PyBytes, PyMemoryView},
};

use crate::{PyCid, clients::client_error, count, errors::Class, fail, raise_as};

// Python equality can fail, release the GIL or reenter the cache. Resolve
// collisions before taking the LRU lock. Interned handles live only as long
// as the entry or an in-flight operation. CID keys bypass interning entirely.
type Buckets = Arc<Mutex<HashMap<isize, Vec<Weak<Handle>>>>>;

struct Handle {
    key: Py<PyAny>,
    hash: isize,
    buckets: Buckets,
}

impl Hash for Handle {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.hash.hash(state);
    }
}

impl PartialEq for Handle {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Eq for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        let mut buckets = self.buckets.lock().unwrap();
        let bucket = buckets.get_mut(&self.hash).unwrap();
        bucket.retain(|handle| !std::ptr::eq(handle.as_ptr(), self));
        if bucket.is_empty() {
            buckets.remove(&self.hash);
        }
    }
}

#[derive(Clone, Hash, PartialEq, Eq)]
enum Key {
    Cid(Cid64),
    Object(Arc<Handle>),
}

#[derive(Clone)]
enum Entry {
    Block(Arc<Mutex<Block>>),
    Object(Arc<Py<PyAny>>),
}

// Rust-only reads (including chunk ranges) need no Python allocation. On
// first export, let the fact share the immutable Python allocation instead
// of keeping a second payload outside the LRU budget.
struct Block {
    fact: Fact,
    exported: Option<Py<PyBytes>>,
}

impl Block {
    fn export<'py>(block: &Mutex<Self>, py: Python<'py>) -> Bound<'py, PyBytes> {
        let fact = {
            let entry = block.lock().unwrap();
            if let Some(bytes) = &entry.exported {
                return bytes.bind(py).clone();
            }
            entry.fact.clone()
        };
        let bytes = PyBytes::new(py, fact.bytes());
        let owner = Bytes::from_owner(PyBackedBytes::from(bytes.clone()));
        let fact = fact.with_bytes(owner).expect("exact Python copy");
        let old = std::mem::replace(
            &mut *block.lock().unwrap(),
            Self {
                fact,
                exported: Some(bytes.clone().unbind()),
            },
        );
        drop(old);
        bytes
    }
}

impl Entry {
    fn object(self, py: Python<'_>) -> Py<PyAny> {
        match self {
            Self::Block(block) => Block::export(&block, py).into_any().unbind(),
            Self::Object(obj) => obj.clone_ref(py),
        }
    }
}

fn weight(value: &Bound<'_, PyAny>, cost: Option<usize>) -> PyResult<usize> {
    if let Some(cost) = cost {
        Ok(cost)
    } else if let Ok(bytes) = value.cast::<PyBytes>() {
        Ok(bytes.as_bytes().len())
    } else if let Ok(bytes) = value.cast::<PyByteArray>() {
        Ok(bytes.len())
    } else if value.is_instance_of::<PyMemoryView>() {
        value.getattr("nbytes")?.extract()
    } else {
        Ok(1)
    }
}

fn duration(ttl: Option<f64>) -> PyResult<Option<Duration>> {
    ttl.map(Duration::try_from_secs_f64)
        .transpose()
        .map_err(fail)
}

/// A snapshot of cumulative cache counters and current usage.
#[pyclass(frozen, eq, get_all, name = "CacheStats", module = "covalence.cache")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
#[derive(PartialEq)]
pub(crate) struct PyCacheStats {
    /// Number of successful reads.
    hits: u64,
    /// Number of reads with no live entry.
    misses: u64,
    /// Number of entries displaced to make room.
    evictions: u64,
    /// Number of live entries.
    entries: usize,
    /// Total cost of live entries.
    weight: usize,
    /// Maximum total cost.
    budget: usize,
}

impl From<covalence_lib_cache::CacheStats> for PyCacheStats {
    fn from(s: covalence_lib_cache::CacheStats) -> Self {
        PyCacheStats {
            hits: s.hits,
            misses: s.misses,
            evictions: s.evictions,
            entries: s.entries,
            weight: s.weight,
            budget: s.budget,
        }
    }
}

/// A thread-safe, cost-budgeted cache with least-recently-used eviction.
///
/// Keys must be hashable. The optional ttl is a lifetime in seconds from
/// insertion. Reads refresh recency without extending the lifetime.
#[pyclass(
    frozen,
    subclass,
    mapping,
    generic,
    name = "MemoryLruCache",
    module = "covalence.cache"
)]
#[pyo3(crate = "covalence_lib_python::pyo3")]
pub(crate) struct PyMemoryLruCache {
    inner: MemoryLruCache<Key, Entry>,
    buckets: Buckets,
}

impl PyMemoryLruCache {
    fn key(&self, key: &Bound<'_, PyAny>) -> PyResult<Key> {
        if let Ok(cid) = key.cast::<PyCid>() {
            return Ok(Key::Cid(cid.get().inner));
        }
        let hash = key.hash()?;
        loop {
            let candidates: Vec<_> = self
                .buckets
                .lock()
                .unwrap()
                .get(&hash)
                .into_iter()
                .flatten()
                .filter_map(Weak::upgrade)
                .collect();
            for candidate in &candidates {
                let stored = candidate.key.bind(key.py());
                if stored.is(key) || stored.eq(key)? {
                    return Ok(Key::Object(candidate.clone()));
                }
            }
            let mut buckets = self.buckets.lock().unwrap();
            let bucket = buckets.entry(hash).or_default();
            // No candidate could disappear while we held a strong reference.
            // Retry if a racing writer added one during a comparison.
            if bucket.len() != candidates.len() {
                continue;
            }
            let handle = Arc::new(Handle {
                key: key.clone().unbind(),
                hash,
                buckets: self.buckets.clone(),
            });
            bucket.push(Arc::downgrade(&handle));
            return Ok(Key::Object(handle));
        }
    }

    pub(crate) fn get_block(&self, key: &Cid) -> Result<Option<Fact>, Error> {
        match self.inner.get(&Key::Cid((*key).into())) {
            Some(Entry::Block(block)) => Ok(Some(block.lock().unwrap().fact.clone())),
            // Public mapping writes are not evidence, even after a verified hit.
            Some(Entry::Object(obj)) => {
                let data = Python::attach(|py| {
                    let data = obj.bind(py);
                    if !data.is_instance_of::<PyBytes>() {
                        return Err(raise_as(Class::Integrity, "expected cached bytes"));
                    }
                    Ok(data.extract::<PyBackedBytes>()?)
                })
                .map_err(client_error)?;
                Ok(Some(Fact::new(*key, Bytes::from_owner(data))?))
            }
            None => Ok(None),
        }
    }

    pub(crate) fn retained_block(&self, key: &Cid) -> Option<Fact> {
        let Entry::Block(block) = self.inner.get(&Key::Cid((*key).into()))? else {
            return None;
        };
        Some(block.lock().unwrap().fact.clone())
    }

    pub(crate) fn set_block(&self, fact: Fact) {
        let key = Key::Cid((*fact.claim()).into());
        let cost = fact.bytes().len();
        let block = Block {
            fact,
            exported: None,
        };
        self.inner
            .set(key, Entry::Block(Arc::new(Mutex::new(block))), cost, None);
    }

    pub(crate) fn export<'py>(&self, py: Python<'py>, fact: &Fact) -> Option<Bound<'py, PyBytes>> {
        // A racing replacement or eviction must not change a completed read.
        // Only reuse the exact immutable buffer verified by this operation.
        let key = Key::Cid(cache_key(fact.claim()).into());
        let Entry::Block(block) = self.inner.peek(&key)? else {
            return None;
        };
        let same = std::ptr::eq::<[u8]>(
            block.lock().unwrap().fact.bytes().as_ref(),
            fact.bytes().as_ref(),
        );
        same.then(|| Block::export(&block, py))
    }
}

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyMemoryLruCache {
    #[new]
    #[pyo3(signature = (budget, *, ttl=None))]
    fn new(budget: &Bound<'_, PyAny>, ttl: Option<f64>) -> PyResult<Self> {
        Ok(Self {
            inner: MemoryLruCache::new(count(budget)?, duration(ttl)?),
            buckets: Buckets::default(),
        })
    }

    /// Return a hit and mark it most recently used, or return default.
    #[pyo3(signature = (key, /, default=None))]
    fn get(
        &self,
        key: &Bound<'_, PyAny>,
        default: Option<Py<PyAny>>,
    ) -> PyResult<Option<Py<PyAny>>> {
        Ok(self
            .inner
            .get(&self.key(key)?)
            .map(|v| v.object(key.py()))
            .or(default))
    }

    /// Replace an entry, charging at least one unit.
    ///
    /// The default cost is the byte length for bytes, bytearray and memoryview,
    /// or one for other values. An oversized replacement drops only its old
    /// entry. A ttl in seconds overrides the cache default for this write.
    #[pyo3(signature = (key, value, /, *, cost=None, ttl=None))]
    fn set(
        &self,
        key: &Bound<'_, PyAny>,
        value: Bound<'_, PyAny>,
        cost: Option<&Bound<'_, PyAny>>,
        ttl: Option<f64>,
    ) -> PyResult<()> {
        let cost = weight(&value, cost.map(count).transpose()?)?;
        let ttl = duration(ttl)?;
        self.inner.set(
            self.key(key)?,
            Entry::Object(Arc::new(value.unbind())),
            cost,
            ttl,
        );
        Ok(())
    }

    /// Return a hit or call loader() and cache its result.
    ///
    /// The loader runs outside the lock. Racing misses may each call it.
    #[pyo3(signature = (key, loader, /, *, cost=None, ttl=None))]
    fn get_or_set(
        &self,
        key: &Bound<'_, PyAny>,
        loader: &Bound<'_, PyAny>,
        cost: Option<&Bound<'_, PyAny>>,
        ttl: Option<f64>,
    ) -> PyResult<Py<PyAny>> {
        let cost = cost.map(count).transpose()?;
        let entry = self.inner.get_or_try_set(
            self.key(key)?,
            || {
                let value = loader.call0()?;
                let cost = weight(&value, cost)?;
                PyResult::Ok((Entry::Object(Arc::new(value.unbind())), cost))
            },
            duration(ttl)?,
        )?;
        Ok(entry.object(key.py()))
    }

    /// Remove key and return its value, or return default on a miss.
    #[pyo3(signature = (key, /, default=None))]
    fn pop(
        &self,
        key: &Bound<'_, PyAny>,
        default: Option<Py<PyAny>>,
    ) -> PyResult<Option<Py<PyAny>>> {
        Ok(self
            .inner
            .pop(&self.key(key)?)
            .map(|v| v.object(key.py()))
            .or(default))
    }

    /// Remove key and report whether it was live.
    #[pyo3(signature = (key, /))]
    fn delete(&self, key: &Bound<'_, PyAny>) -> PyResult<bool> {
        Ok(self.inner.delete(&self.key(key)?))
    }

    /// Drop all entries and retain cumulative counters.
    fn clear(&self) {
        self.inner.clear();
    }

    /// Return a frozen snapshot of counters, usage and budget.
    fn stats(&self) -> PyCacheStats {
        self.inner.stats().into()
    }

    fn __len__(&self) -> usize {
        self.inner.len()
    }
    fn __contains__(&self, key: &Bound<'_, PyAny>) -> PyResult<bool> {
        Ok(self.inner.contains(&self.key(key)?))
    }
    fn __getitem__(&self, key: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        self.get(key, None)?
            .ok_or_else(|| PyKeyError::new_err((key.clone().unbind(),)))
    }
    fn __setitem__(&self, key: &Bound<'_, PyAny>, value: Bound<'_, PyAny>) -> PyResult<()> {
        self.set(key, value, None, None)
    }
    fn __delitem__(&self, key: &Bound<'_, PyAny>) -> PyResult<()> {
        if self.delete(key)? {
            Ok(())
        } else {
            Err(PyKeyError::new_err((key.clone().unbind(),)))
        }
    }
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        self.inner.try_for_each(|key, value| {
            if let Key::Object(handle) = key {
                visit.call(&handle.key)?;
            }
            if let Entry::Object(obj) = value {
                visit.call(obj.as_ref())?;
            }
            Ok(())
        })
    }
    fn __clear__(&self) {
        self.inner.clear();
    }
}

/// A zero-budget cache that always misses.
#[pyclass(frozen, extends = PyMemoryLruCache, name = "NoopCache", module = "covalence.cache")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
pub(crate) struct PyNoopCache;

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyNoopCache {
    #[new]
    fn new() -> PyClassInitializer<Self> {
        PyClassInitializer::from(PyMemoryLruCache {
            inner: MemoryLruCache::new(0, None),
            buckets: Buckets::default(),
        })
        .add_subclass(Self)
    }
}

pub(super) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyCacheStats>()?;
    m.add_class::<PyMemoryLruCache>()?;
    m.add_class::<PyNoopCache>()
}
