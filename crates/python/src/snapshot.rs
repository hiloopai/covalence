//! Run the shared directory traversal over native stores or Python block clients.

use std::path::PathBuf;

use covalence_cas_fs::{Error, host};
use covalence_lib_python::pyo3::prelude::*;

use crate::{
    PyCid,
    clients::{cas_error, store},
    errors::Class,
    raise_as,
};

fn snapshot_error(error: Error) -> PyErr {
    match error {
        Error::Cas { source } => cas_error(source),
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
