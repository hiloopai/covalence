//! Convert Python tuples and row snapshots at the projection boundary.

use covalence_cas_history::appview::{self, Error, Part, Rows};
use covalence_lib_data::Bytes;
use covalence_lib_python::pyo3::{
    exceptions::{PyOverflowError, PyTypeError},
    prelude::*,
    pybacked::PyBackedBytes,
    types::{PyBytes, PyDict, PyInt, PyString, PyTuple},
};

use crate::{count, fail};

/// Encode an iterable of nulls, signed 64-bit integers and text in key order.
///
/// None sorts first. Booleans encode as integers. Text uses UTF-8 without
/// normalization. Other components raise TypeError and integers outside
/// the signed 64-bit range raise OverflowError.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn encode_key<'py>(py: Python<'py>, key: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyBytes>> {
    let mut out = Vec::new();
    for item in key.try_iter()? {
        let item = item?;
        let part = if item.is_none() {
            Part::Null
        } else if item.is_instance_of::<PyInt>() {
            Part::Integer(item.extract()?)
        } else if let Ok(text) = item.cast::<PyString>() {
            Part::Text(text.to_str()?)
        } else {
            return Err(PyTypeError::new_err(
                "expected None, int or str key component",
            ));
        };
        part.append_to(&mut out);
    }
    Ok(PyBytes::new(py, &out))
}

fn projection_error(error: Error) -> PyErr {
    match error {
        Error::Reducer { source } => *source.downcast::<PyErr>().expect("Python callback error"),
        _ => fail(error),
    }
}

/// Select projections by batch offsets and interned group numbers.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _fold_revisions<'py>(
    rows: Vec<(u64, u64, usize)>,
    extract: &Bound<'py, PyAny>,
) -> PyResult<Vec<Bound<'py, PyAny>>> {
    let rows: Vec<_> = rows
        .into_iter()
        .map(|(position, through, group)| appview::Revision {
            position,
            through,
            group,
        })
        .collect();
    appview::fold_revisions(&rows, |offsets| {
        let results = extract.call1((offsets,))?;
        Ok(results.extract().map_err(|error: PyErr| {
            if error.is_instance_of::<PyOverflowError>(results.py()) {
                fail("origin outside event history")
            } else {
                error
            }
        })?)
    })
    .map_err(projection_error)
}

fn rows(dict: &Bound<'_, PyDict>) -> PyResult<Rows> {
    dict.iter()
        .map(|(key, value)| {
            let value = value
                .extract::<Option<PyBackedBytes>>()?
                .map(Bytes::from_owner);
            Ok((key.extract()?, value))
        })
        .collect()
}

type Change<'py> = (
    String,
    Option<Bound<'py, PyBytes>>,
    Option<Bound<'py, PyBytes>>,
);

/// Plan an ordered fold from pairs of event positions and row names.
///
/// Positions are strictly increasing unsigned 64-bit integers. Gaps are allowed.
#[pyclass(name = "Batch", module = "covalence.appview", frozen)]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct Batch(appview::Batch);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Batch {
    #[new]
    fn new(events: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut plan = Vec::new();
        for event in events.try_iter()? {
            let (position, names) = event?.extract::<(Bound<'_, PyAny>, Vec<String>)>()?;
            plan.push((count(&position)?, names));
        }
        Ok(Self(appview::Batch::new(plan).map_err(fail)?))
    }

    /// All required row names, sorted and deduplicated across events.
    #[getter]
    fn dependencies<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        PyTuple::new(py, self.0.dependencies())
    }

    /// Return changed (name, before, after) triples sorted by name.
    ///
    /// Supply exactly one initial value per dependency, using None for absence.
    /// The reducer receives each position and its declared rows, with earlier
    /// writes applied. Return just the writes, using None for deletion.
    /// Undeclared writes and incomplete or extra initial rows raise ValueError.
    /// Callback errors propagate unchanged.
    fn fold<'py>(
        &self,
        py: Python<'py>,
        initial: &Bound<'py, PyDict>,
        reduce: &Bound<'py, PyAny>,
    ) -> PyResult<Vec<Change<'py>>> {
        let bytes = |b: &Bytes| PyBytes::new(py, b);
        let changes = self
            .0
            .fold(rows(initial)?, |position, visible| {
                let snapshot = PyDict::new(py);
                for (key, value) in visible {
                    snapshot.set_item(key, value.as_ref().map(bytes))?;
                }
                let writes = reduce.call1((position, snapshot))?;
                Ok(rows(writes.cast::<PyDict>().map_err(PyErr::from)?)?)
            })
            .map_err(projection_error)?;
        Ok(changes
            .into_iter()
            .map(|c| {
                (
                    c.key,
                    c.before.as_ref().map(bytes),
                    c.after.as_ref().map(bytes),
                )
            })
            .collect())
    }
}

pub(super) fn add(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<Batch>()?;
    m.setattr("_fold_revisions", wrap_pyfunction!(_fold_revisions, m)?)?;
    let encode = wrap_pyfunction!(encode_key, m)?;
    encode.setattr("__module__", "covalence.appview")?;
    m.add_function(encode)
}
