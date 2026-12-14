//! Run the shared directory traversal over native stores or Python block clients.

use std::path::PathBuf;

use covalence_cas_fs::{Error, host};
use covalence_cas_trait::{Error as CasError, Get, Put};
use covalence_lib_cid::Cid;
use covalence_lib_data::Bytes;
use covalence_lib_python::pyo3::{prelude::*, pybacked::PyBackedBytes, types::PyBytes};

use crate::{PyCas, PyCid, errors::Class, raise, raise_as};

struct PythonClient(Py<PyAny>);

fn client_error(source: PyErr) -> CasError {
    CasError::Backend {
        source: Box::new(source),
    }
}

impl Get for PythonClient {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, CasError> {
        Python::attach(|py| {
            let cid = PyCid {
                inner: (*key).into(),
            };
            let value = self.0.bind(py).call_method1("get", (cid,))?;
            Ok(value
                .extract::<Option<PyBackedBytes>>()?
                .map(Bytes::from_owner))
        })
        .map_err(client_error)
    }
}

impl Put for PythonClient {
    fn put(&self, data: Bytes) -> Result<Cid, CasError> {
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

trait Client: Get + Put + Sync {}
impl<T: Get + Put + Sync> Client for T {}

fn store(client: Bound<'_, PyAny>) -> Box<dyn Client> {
    if let Ok(cas) = client.cast::<PyCas>() {
        Box::new(cas.get().inner.clone())
    } else {
        Box::new(PythonClient(client.unbind()))
    }
}

fn snapshot_error(error: Error) -> PyErr {
    match error {
        Error::Cas {
            source: CasError::Backend { source },
        } => match source.downcast::<PyErr>() {
            Ok(original) => *original,
            Err(source) => raise(CasError::Backend { source }),
        },
        Error::Cas { source } => raise(source),
        Error::Io { source } => source.into(),
        Error::InvalidInput { .. } | Error::Limit { .. } => raise_as(Class::Value, error),
        Error::Missing { .. } => raise_as(Class::Store, error),
        _ => raise_as(Class::Integrity, error),
    }
}

type Bounds = (usize, usize, u64, u64);

fn limits((max_files, max_entries, max_file_bytes, max_bytes): Bounds) -> host::Limits {
    host::Limits {
        max_files,
        max_entries,
        max_file_bytes,
        max_bytes,
    }
}

#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _import_snapshot(
    py: Python<'_>,
    client: Bound<'_, PyAny>,
    directory: PathBuf,
    exclude: Vec<String>,
    bounds: Bounds,
) -> PyResult<PyCid> {
    let cas = store(client);
    let paths: Vec<_> = exclude.iter().map(String::as_str).collect();
    py.detach(|| host::import_snapshot(cas.as_ref(), &directory, &paths, limits(bounds)))
        .map(Into::into)
        .map_err(snapshot_error)
}

#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _export_snapshot(
    py: Python<'_>,
    client: Bound<'_, PyAny>,
    root: &PyCid,
    directory: PathBuf,
    bounds: Bounds,
) -> PyResult<()> {
    let root = root
        .dasl()
        .map_err(|_| raise_as(Class::Integrity, "expected a DRISL BLAKE3 directory CID"))?;
    let cas = store(client);
    py.detach(|| host::export_snapshot(cas.as_ref(), root, &directory, limits(bounds)))
        .map_err(snapshot_error)
}

pub(super) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.setattr("_import_snapshot", wrap_pyfunction!(_import_snapshot, m)?)?;
    m.setattr("_export_snapshot", wrap_pyfunction!(_export_snapshot, m)?)
}
