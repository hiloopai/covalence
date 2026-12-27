//! Bind the pinned event index and adapt Python iterators and projections.

use covalence_cas_history::{
    Link,
    events::{self, Change, Error, EventIndex, ProllyEventIndex, Scan},
};
use covalence_lib_dasl::Value;
use covalence_lib_python::pyo3::{
    prelude::*,
    sync::PyOnceLock,
    types::{PyBytes, PyMapping, PyTuple, PyType},
};

use crate::{Class, PyCas, PyCid, PyValue, clients, count, errors, fail, mapping, maps, raise_as};

fn missing_event(py: Python<'_>) -> PyResult<Bound<'_, PyType>> {
    static CLASS: PyOnceLock<Py<PyType>> = PyOnceLock::new();
    let class = CLASS.get_or_try_init(py, || {
        PyErr::new_type(
            py,
            c"covalence.events.MissingEventError",
            Some(c"The store returned no block for an event link."),
            Some(&errors::store_error(py)?),
            None,
        )
    })?;
    Ok(class.bind(py).clone())
}

pub(super) fn error(e: Error) -> PyErr {
    match e {
        Error::Record { source } => clients::cas_error(source),
        Error::Map { source } => maps::error(source),
        Error::ReservedPosition => fail(e),
        Error::MissingEvent { .. } => Python::attach(|py| match missing_event(py) {
            Ok(cls) => PyErr::from_type(cls, e.to_string()),
            Err(err) => err,
        }),
        Error::Callback { source } => match source.downcast::<PyErr>() {
            Ok(err) => *err,
            Err(err) => fail(err),
        },
        _ => raise_as(Class::Integrity, e),
    }
}

fn callback(err: PyErr) -> Error {
    Error::Callback {
        source: Box::new(err),
    }
}

fn row(obj: &Bound<'_, PyAny>) -> PyResult<(u64, Link)> {
    let (n, cid) = obj.extract::<(Bound<'_, PyAny>, PyRef<'_, PyCid>)>()?;
    let n =
        count(&n).map_err(|_| raise_as(Class::Integrity, "invalid event or anchor position"))?;
    Ok((n, cid.dasl()?))
}

fn project_record(
    project: &Py<PyAny>,
    n: u64,
    cid: Link,
    inner: Value,
) -> Result<(String, Py<PyAny>), Error> {
    Python::attach(|py| {
        project
            .bind(py)
            .call1((n, PyCid::from(cid), PyValue { inner }))?
            .extract()
    })
    .map_err(callback)
}

/// Encode an unsigned 64-bit position as e/ and eight big-endian bytes.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn event_key(py: Python<'_>, #[pyo3(from_py_with = count)] position: u64) -> Bound<'_, PyBytes> {
    PyBytes::new(py, &events::event_key(position))
}

/// Encode a subject or subject prefix as s/ and its exact UTF-8 bytes.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn subject_key<'py>(py: Python<'py>, subject: &str) -> Bound<'py, PyBytes> {
    PyBytes::new(py, &events::subject_key(subject))
}

/// Read a pinned event index or create an empty one on a native Cas.
///
/// Supply metadata when opening a root to require an exact match.
/// Only "position" is reserved. Positions increase strictly from zero and may have gaps.
///
/// Append and replay raise MissingEventError on an absent event block.
/// Corrupt records or inconsistent subject heads raise IntegrityError.
/// Callback exceptions propagate unchanged.
#[pyclass(name = "EventIndex", module = "covalence.events", frozen)]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct PyEventIndex(Box<dyn EventIndex + Send + Sync>);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyEventIndex {
    #[new]
    #[pyo3(signature = (cas, root=None, *, metadata=None))]
    fn new(
        py: Python<'_>,
        cas: &PyCas,
        root: Option<&PyCid>,
        metadata: Option<&Bound<'_, PyMapping>>,
    ) -> PyResult<Self> {
        let root = root.map(PyCid::dasl).transpose()?;
        let metadata = metadata
            .map(|m| mapping(Some(m), |v| Ok(PyValue::new(v)?.inner)))
            .transpose()?;
        let index = py
            .detach(|| ProllyEventIndex::open(cas.inner.clone(), root, metadata))
            .map_err(error)?;
        Ok(Self(Box::new(index)))
    }

    /// The immutable Prolly map root.
    #[getter]
    fn root(&self) -> PyCid {
        self.0.root().into()
    }

    /// The last indexed position, or zero for an empty history.
    #[getter]
    fn position(&self) -> u64 {
        self.0.position()
    }

    /// The cursor fields other than position, as a DASL map.
    #[getter]
    fn metadata(&self) -> PyValue {
        PyValue {
            inner: Value::Map(self.0.metadata().clone()),
        }
    }

    /// Require a matching last (position, CID), or None for an empty history.
    fn check_anchor(&self, py: Python<'_>, anchor: Option<&Bound<'_, PyAny>>) -> PyResult<()> {
        let anchor = anchor.map(row).transpose()?;
        py.detach(|| self.0.check_anchor(anchor)).map_err(error)
    }

    /// Check a page of new events and return a root, leaving this one pinned.
    ///
    /// For each verified record, project(position, cid, value) returns
    /// (subject, result). Only the subject is indexed. The last link for
    /// each subject wins. Earlier history is trusted. Supply new event CIDs.
    fn append(
        &self,
        py: Python<'_>,
        rows: &Bound<'_, PyAny>,
        project: Py<PyAny>,
    ) -> PyResult<PyCid> {
        let iter = rows.try_iter()?.unbind();
        py.detach(|| {
            let mut rows = std::iter::from_fn(|| {
                Python::attach(|py| {
                    iter.bind(py)
                        .clone()
                        .next()
                        .map(|obj| obj.and_then(|v| row(&v)).map_err(callback))
                })
            });
            self.0.append(&mut rows, &mut |n, cid, value| {
                project_record(&project, n, cid, value).map(|(subject, _)| subject)
            })
        })
        .map(PyCid::from)
        .map_err(error)
    }

    /// Yield event links in [start, end) in append order.
    #[pyo3(signature = (start=1, end=None))]
    fn range(
        &self,
        py: Python<'_>,
        #[pyo3(from_py_with = count)] start: u64,
        end: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Rows> {
        let end = end.map(count).transpose()?;
        let scan = py.detach(|| self.0.range(start, end)).map_err(error)?;
        Ok(Rows(Entries::Events(scan)))
    }

    /// Yield the latest links for matching subjects in UTF-8 byte order.
    #[pyo3(signature = (subject=""))]
    fn prefix(&self, py: Python<'_>, subject: &str) -> PyResult<Rows> {
        let scan = py.detach(|| self.0.prefix(subject)).map_err(error)?;
        Ok(Rows(Entries::Subjects(scan)))
    }

    /// Stream changes from a root with the same metadata, skipping equal subtrees.
    fn diff(&self, py: Python<'_>, previous: &PyCid) -> PyResult<Rows> {
        let previous = previous.dasl()?;
        let scan = py.detach(|| self.0.diff(previous)).map_err(error)?;
        Ok(Rows(Entries::Changes(scan)))
    }

    /// Check the entire index and return projected results in append order.
    ///
    /// Checks map nodes, event blocks, positions, event count and subject heads.
    /// Duplicate event CIDs are rejected. Use project to check the event
    /// schema, application identities and any required linked payloads.
    /// Keep callback effects local until replay succeeds.
    fn replay(&self, py: Python<'_>, project: Py<PyAny>) -> PyResult<Vec<Py<PyAny>>> {
        let mut results = Vec::new();
        py.detach(|| {
            self.0.replay(&mut |n, cid, value| {
                let (subject, result) = project_record(&project, n, cid, value)?;
                results.push(result);
                Ok(subject)
            })
        })
        .map_err(error)?;
        Ok(results)
    }
}

enum Entries {
    Events(Scan<(u64, Link)>),
    Subjects(Scan<(String, Link)>),
    Changes(Scan<Change>),
}

#[pyclass(name = "_EventRows", module = "covalence.events")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct Rows(Entries);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Rows {
    fn __iter__(slf: Py<Self>) -> Py<Self> {
        slf
    }

    fn __next__<'py>(&mut self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyTuple>>> {
        match &mut self.0 {
            Entries::Events(rows) => py
                .detach(|| rows.next())
                .transpose()
                .map_err(error)?
                .map(|(n, cid)| (n, PyCid::from(cid)).into_pyobject(py)),
            Entries::Subjects(rows) => py
                .detach(|| rows.next())
                .transpose()
                .map_err(error)?
                .map(|(s, cid)| (s, PyCid::from(cid)).into_pyobject(py)),
            Entries::Changes(rows) => {
                py.detach(|| rows.next())
                    .transpose()
                    .map_err(error)?
                    .map(|(key, old, new)| {
                        (
                            PyBytes::new(py, &key),
                            old.map(|inner| PyValue { inner }),
                            new.map(|inner| PyValue { inner }),
                        )
                            .into_pyobject(py)
                    })
            }
        }
        .transpose()
    }
}

pub(super) fn add(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyEventIndex>()?;
    m.add("MissingEventError", missing_event(m.py())?)?;
    for f in [
        wrap_pyfunction!(event_key, m)?,
        wrap_pyfunction!(subject_key, m)?,
    ] {
        f.setattr("__module__", "covalence.events")?;
        m.add_function(f)?;
    }
    Ok(())
}
