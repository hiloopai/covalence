//! Checked Prolly maps and streaming iterators over immutable roots.

use std::ops::Bound::{Excluded, Included, Unbounded};

use covalence_cas_prolly::{Diff, Edit, Error, Map, Range, prefix_end};
use covalence_lib_cid::{Bdasl, Cid, Format};
use covalence_lib_data::Bytes;
use covalence_lib_python::pyo3::{prelude::*, pybacked::PyBackedBytes, types::PyBytes};

use crate::{PyCas, PyCid, PyValue, errors::Class, fail, raise, raise_as};

pub(super) fn error(e: Error) -> PyErr {
    match e {
        Error::Cas { source } => raise(source),
        Error::Missing { .. } => raise_as(Class::Store, e),
        Error::Unsorted { .. } | Error::TooLarge | Error::Encode { .. } => fail(e),
        _ => raise_as(Class::Integrity, e),
    }
}

fn root_cid(root: &PyCid) -> PyResult<Cid<Bdasl>> {
    let cid = root.dasl()?;
    if cid.format() != Format::DRISL_BLAKE3 {
        return Err(fail("expected a DRISL BLAKE3 root CID"));
    }
    Ok(cid)
}

pub(super) fn get(py: Python<'_>, map: &Map, key: &[u8]) -> PyResult<Option<PyValue>> {
    py.detach(|| map.get(key))
        .map(|value| value.map(|inner| PyValue { inner }))
        .map_err(error)
}

/// A Prolly map of ordered byte keys and DASL values on a Cas.
///
/// Omit root to store an empty map. Opening a DRISL BLAKE3 root does no I/O.
/// Successful edits advance this handle. Earlier roots and iterators keep
/// their original entries. Missing nodes raise StoreError and invalid nodes
/// raise IntegrityError, including during iteration.
#[pyclass(name = "ProllyMap", module = "covalence")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
pub(super) struct PyProllyMap(Map);

impl PyProllyMap {
    fn update(
        &mut self,
        py: Python<'_>,
        edits: impl IntoIterator<Item = Edit> + Send,
    ) -> PyResult<PyCid> {
        self.0 = py.detach(|| self.0.apply(edits)).map_err(error)?;
        Ok(self.root())
    }
}

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyProllyMap {
    #[new]
    #[pyo3(signature = (cas, root=None))]
    fn new(py: Python<'_>, cas: &PyCas, root: Option<&PyCid>) -> PyResult<Self> {
        let root = match root {
            Some(root) => root_cid(root)?,
            None => py
                .detach(|| Map::empty(cas.inner.clone()))
                .map_err(error)?
                .root(),
        };
        Ok(Self(Map::open_read_through(cas.inner.clone(), root)))
    }

    /// The CID of the current map root.
    #[getter]
    fn root(&self) -> PyCid {
        self.0.root().into()
    }

    /// Insert or replace a value and return the resulting root CID.
    fn put(&mut self, py: Python<'_>, key: PyBackedBytes, value: &PyValue) -> PyResult<PyCid> {
        self.update(
            py,
            [Edit::Insert(Bytes::from_owner(key), value.inner.clone())],
        )
    }

    /// Remove a key if present and return the resulting root CID.
    fn delete(&mut self, py: Python<'_>, key: PyBackedBytes) -> PyResult<PyCid> {
        self.update(py, [Edit::Remove(Bytes::from_owner(key))])
    }

    /// Apply (key, value) edits and return the resulting root CID.
    ///
    /// Keys must strictly increase or ValueError is raised. None removes a
    /// key. Value(None) stores null. A failed batch leaves root unchanged.
    fn apply(
        &mut self,
        py: Python<'_>,
        edits: Vec<(PyBackedBytes, Option<PyRef<'_, PyValue>>)>,
    ) -> PyResult<PyCid> {
        let edits: Vec<_> = edits
            .into_iter()
            .map(|(key, value)| {
                let key = Bytes::from_owner(key);
                match value {
                    Some(v) => Edit::Insert(key, v.inner.clone()),
                    None => Edit::Remove(key),
                }
            })
            .collect();
        self.update(py, edits)
    }

    /// Return the value at key, or None if absent.
    fn get(&self, py: Python<'_>, key: &[u8]) -> PyResult<Option<PyValue>> {
        get(py, &self.0, key)
    }

    /// Yield (key, value) in byte order from start inclusive to end exclusive.
    ///
    /// Omit either bound to leave that side open.
    #[pyo3(signature = (start=None, end=None))]
    fn range(&self, py: Python<'_>, start: Option<&[u8]>, end: Option<&[u8]>) -> PyResult<Entries> {
        let bounds = (
            start.map_or(Unbounded, Included),
            end.map_or(Unbounded, Excluded),
        );
        py.detach(|| self.0.range(bounds))
            .map(Entries)
            .map_err(error)
    }

    /// Yield (key, value) in byte order for keys beginning with prefix.
    fn prefix(&self, py: Python<'_>, prefix: &[u8]) -> PyResult<Entries> {
        self.range(py, Some(prefix), prefix_end(prefix).as_deref())
    }

    /// Yield changed (key, old, new) triples in byte order on this store.
    ///
    /// new_root defaults to the current root. None marks absence on either
    /// side. Equal subtrees are skipped without reading their blocks.
    #[pyo3(signature = (old_root, new_root=None))]
    fn diff(
        &self,
        py: Python<'_>,
        old_root: &PyCid,
        new_root: Option<&PyCid>,
    ) -> PyResult<Changes> {
        let old = self.0.at(root_cid(old_root)?);
        let new = self
            .0
            .at(new_root.map(root_cid).transpose()?.unwrap_or(self.0.root()));
        py.detach(|| old.diff_iter(&new))
            .map(Changes)
            .map_err(error)
    }

    /// Reread every map node and check its CID and canonical tree structure.
    ///
    /// Links inside values are preserved. Use covalence.cas.walk_blocks to
    /// also check the blocks they name.
    fn verify(&self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| self.0.verify()).map_err(error)
    }
}

#[pyclass(name = "_MapEntries", module = "covalence")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct Entries(Range);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Entries {
    fn __iter__(slf: Py<Self>) -> Py<Self> {
        slf
    }

    fn __next__<'py>(
        &mut self,
        py: Python<'py>,
    ) -> PyResult<Option<(Bound<'py, PyBytes>, PyValue)>> {
        let row = py.detach(|| self.0.next()).transpose().map_err(error)?;
        Ok(row.map(|(key, inner)| (PyBytes::new(py, &key), PyValue { inner })))
    }
}

type Change<'py> = (Bound<'py, PyBytes>, Option<PyValue>, Option<PyValue>);

#[pyclass(name = "_MapChanges", module = "covalence")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct Changes(Diff);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Changes {
    fn __iter__(slf: Py<Self>) -> Py<Self> {
        slf
    }

    fn __next__<'py>(&mut self, py: Python<'py>) -> PyResult<Option<Change<'py>>> {
        let change = py.detach(|| self.0.next()).transpose().map_err(error)?;
        Ok(change.map(|c| {
            (
                PyBytes::new(py, &c.key),
                c.old.map(|inner| PyValue { inner }),
                c.new.map(|inner| PyValue { inner }),
            )
        }))
    }
}

#[cfg(test)]
mod tests {
    use covalence_lib_cid::Sha256;
    use covalence_lib_dasl::Value;

    use super::*;

    #[test]
    fn python_edits_rust_roots_without_changing_link_types() {
        Python::initialize();
        Python::attach(|py| {
            let cas = PyCas::memory();
            let rust = Map::build(cas.inner.clone(), [("first".into(), Value::Null)]).unwrap();
            let before = PyCid::from(rust.root());
            let mut map = PyProllyMap::new(py, &cas, Some(&before)).unwrap();
            let event = Value::Link(Sha256::of(b"event").into());
            let value = PyValue {
                inner: event.clone(),
            };
            let key = PyBytes::new(py, b"next").extract().unwrap();
            let root = map.put(py, key, &value).unwrap().dasl().unwrap();
            assert_eq!(
                root,
                rust.insert("next".into(), event.clone()).unwrap().root()
            );

            let reopened = Map::open(cas.inner.clone(), root);
            reopened.verify().unwrap();
            assert_eq!(reopened.get(b"next").unwrap(), Some(event.clone()));
            let removed = reopened.remove("first".into()).unwrap();
            let mut diff = map.diff(py, &before, Some(&removed.root().into())).unwrap();
            let (key, old, new) = diff.__next__(py).unwrap().unwrap();
            assert_eq!(key.as_bytes(), b"first");
            assert_eq!(old.unwrap().inner, Value::Null);
            assert!(new.is_none());
            let (key, old, new) = diff.__next__(py).unwrap().unwrap();
            assert_eq!(key.as_bytes(), b"next");
            assert!(old.is_none());
            assert_eq!(new.unwrap().inner, event);
            assert!(diff.__next__(py).unwrap().is_none());
        });
    }
}
