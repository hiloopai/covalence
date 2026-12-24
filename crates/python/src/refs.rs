//! Bind the shared contract for refs and its native stores.

use std::{num::NonZeroUsize, path::PathBuf, sync::Arc};

use covalence_cas_refs::{self as refs, MemoryRefs, Refs, Version, s3::S3Refs, sqlite::SqliteRefs};
use covalence_lib_python::pyo3::{IntoPyObjectExt, create_exception, prelude::*};

use crate::{
    PyCid, count,
    errors::{self, raise},
    fail, s3_store,
};

/// How many refs `S3Refs.list` reads at once.
const LIST_READS: usize = 64;

create_exception!(
    covalence.refs,
    RefConflictError,
    errors::Error,
    "The name was not in the state that the write expects. Nothing changed.\n\ncurrent is the Head that the write found, or None if the name had none."
);

pub(super) fn failed(error: refs::Error) -> PyErr {
    let refs::Error::Conflict { current } = error else {
        return raise(error);
    };
    let raised = RefConflictError::new_err(error.to_string());
    Python::attach(|py| {
        let current = current.map(PyHead).into_bound_py_any(py);
        let set = current.and_then(|current| raised.value(py).setattr("current", current));
        set.err().unwrap_or(raised)
    })
}

fn version(text: &str) -> PyResult<Version> {
    text.parse().map_err(fail)
}

/// What a name points at, and the version to expect when moving it.
///
/// Heads are equal when their roots and versions are.
///
/// - root is a raw or DRISL CID with a SHA-256 or BLAKE3 digest.
/// - version is a short text. Compare it only for equality, and only with
///   versions of the same name.
#[pyclass(
    frozen,
    eq,
    hash,
    skip_from_py_object,
    name = "Head",
    module = "covalence.refs"
)]
#[pyo3(crate = "covalence_lib_python::pyo3")]
#[derive(Clone, PartialEq, Eq, Hash)]
struct PyHead(refs::Head);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyHead {
    #[new]
    fn new(root: &PyCid, version: &str) -> PyResult<Self> {
        Ok(Self(refs::Head {
            root: root.dasl()?,
            version: self::version(version)?,
        }))
    }

    /// The current root.
    #[getter]
    fn root(&self) -> PyCid {
        self.0.root.into()
    }

    /// The version that the write of this root gave the name.
    #[getter]
    fn version(&self) -> String {
        self.0.version.to_string()
    }

    fn __repr__(&self) -> String {
        format!("Head({}, '{}')", self.root().__repr__(), self.0.version)
    }
}

/// A store of refs built into Covalence, such as SqliteRefs.
///
/// Calls block and release the GIL. Threads can share a store. A name that is
/// empty or over 256 bytes of UTF-8 raises ValueError.
#[pyclass(frozen, subclass, module = "covalence.refs")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
pub(super) struct NativeRefs(pub(super) Arc<dyn Refs>);

impl NativeRefs {
    fn new(inner: impl Refs + 'static) -> Self {
        Self(Arc::new(inner))
    }
}

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl NativeRefs {
    /// Return the head of a name, or None if it was never created or is deleted.
    fn get(&self, py: Python<'_>, name: &str) -> PyResult<Option<PyHead>> {
        let head = py.detach(|| self.0.get(name)).map_err(failed)?;
        Ok(head.map(PyHead))
    }

    /// Point a name at root if it has no head, and return the new head.
    ///
    /// Otherwise raise RefConflictError.
    fn create(&self, py: Python<'_>, name: &str, root: &PyCid) -> PyResult<PyHead> {
        let root = root.dasl()?;
        let head = py.detach(|| self.0.create(name, root)).map_err(failed)?;
        Ok(PyHead(head))
    }

    /// Point a name at root if it is at version expected, and return the new head.
    ///
    /// Otherwise raise RefConflictError. The version changes even if the root
    /// does not.
    fn compare_and_swap(
        &self,
        py: Python<'_>,
        name: &str,
        expected: &str,
        root: &PyCid,
    ) -> PyResult<PyHead> {
        let (expected, root) = (version(expected)?, root.dasl()?);
        let head = py
            .detach(|| self.0.compare_and_swap(name, expected, root))
            .map_err(failed)?;
        Ok(PyHead(head))
    }

    /// Remove the head of a name if it is at version expected.
    ///
    /// Otherwise raise RefConflictError.
    fn delete(&self, py: Python<'_>, name: &str, expected: &str) -> PyResult<()> {
        let expected = version(expected)?;
        py.detach(|| self.0.delete(name, expected)).map_err(failed)
    }

    /// Return the first heads under a prefix, in byte order of their names.
    ///
    /// Pass the last name as after to continue. Fewer heads than limit means
    /// that there are no more. Pages are not a snapshot of concurrent writes.
    #[pyo3(signature = (prefix="", *, after="", limit=1000))]
    fn list(
        &self,
        py: Python<'_>,
        prefix: &str,
        after: &str,
        #[pyo3(from_py_with = count)] limit: usize,
    ) -> PyResult<Vec<(String, PyHead)>> {
        let limit = NonZeroUsize::new(limit).ok_or_else(|| fail("limit must be positive"))?;
        let heads = py.detach(|| self.0.list(prefix, after, limit));
        let heads = heads.map_err(failed)?.into_iter();
        Ok(heads.map(|(name, head)| (name, PyHead(head))).collect())
    }
}

/// Keep refs in memory, until this is dropped.
///
/// >>> from covalence import Cid
/// >>> from covalence.refs import MemoryRefs
/// >>> refs = MemoryRefs()
/// >>> head = refs.create('main', Cid.of(b'one'))
/// >>> refs.get('main') == head
/// True
#[pyclass(frozen, extends = NativeRefs, name = "MemoryRefs", module = "covalence.refs")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct PyMemoryRefs;

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyMemoryRefs {
    #[new]
    fn new() -> PyClassInitializer<Self> {
        PyClassInitializer::from(NativeRefs::new(MemoryRefs::default())).add_subclass(Self)
    }
}

/// Keep refs in a SQLite file, which threads and processes can share.
///
/// A write that returned survives a power failure. The file can also hold the
/// blocks of Cas.sqlite. A ref then never survives a power failure without the
/// blocks stored before it. Open the block store first, since it chooses the
/// layout of a new file.
///
/// Do not put the file on a network filesystem. A call that waits more than
/// five seconds for another writer raises StoreError.
#[pyclass(frozen, extends = NativeRefs, name = "SqliteRefs", module = "covalence.refs")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct PySqliteRefs;

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PySqliteRefs {
    #[new]
    fn new(py: Python<'_>, path: PathBuf) -> PyResult<PyClassInitializer<Self>> {
        let store = py.detach(|| SqliteRefs::open(path)).map_err(failed)?;
        Ok(PyClassInitializer::from(NativeRefs::new(store)).add_subclass(Self))
    }
}

/// Keep refs in an S3 bucket, one small object each.
///
/// location, prefix, region and profile are those of Kv.s3. Give the store a
/// prefix that nothing else writes to. The bucket needs conditional writes, as
/// Amazon S3 has. Directory buckets do not work.
///
/// A deleted ref keeps its object, so that no version is used twice. Do not
/// remove these objects while anyone can hold a version of the ref. list sends
/// one request for each ref, also for deleted ones.
#[pyclass(frozen, extends = NativeRefs, name = "S3Refs", module = "covalence.refs")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct PyS3Refs;

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyS3Refs {
    #[new]
    #[pyo3(signature = (location, prefix=None, *, region=None, profile=None))]
    fn new(
        py: Python<'_>,
        location: &str,
        prefix: Option<&str>,
        region: Option<String>,
        profile: Option<String>,
    ) -> PyResult<PyClassInitializer<Self>> {
        // Listing reads one small object for each ref, so many at once fit.
        let store = s3_store(py, location, prefix, region, profile)?
            .concurrency(LIST_READS)
            .max_idle_connections(LIST_READS);
        let store = S3Refs::new(store);
        Ok(PyClassInitializer::from(NativeRefs::new(store)).add_subclass(Self))
    }
}

pub(super) fn add(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let conflict = m.py().get_type::<RefConflictError>();
    conflict.setattr("current", m.py().None())?;
    m.add("RefConflictError", conflict)?;
    m.add_class::<PyHead>()?;
    m.add_class::<NativeRefs>()?;
    m.add_class::<PyMemoryRefs>()?;
    m.add_class::<PySqliteRefs>()?;
    m.add_class::<PyS3Refs>()
}
