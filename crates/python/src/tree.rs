use std::path::PathBuf;

use covalence_cas_vfs::host::{self, Require, Source};
use covalence_lib_python::pyo3;
use pyo3::prelude::*;

use crate::{
    PyCas, PyCid,
    errors::Class,
    fail, raise_as,
    vfs::{PyTreeSnapshot, PyVfs, host_error},
};

#[derive(FromPyObject)]
#[pyo3(crate = "covalence_lib_python::pyo3")]
enum PySource {
    Immutable(Py<PyVfs>),
    Captured(Py<PyTreeSnapshot>),
    Host(PathBuf),
}

enum Owned {
    Immutable(covalence_cas_vfs::Tree),
    Captured(host::Snapshot),
    Host(PathBuf),
}

impl Owned {
    fn extract(source: PySource) -> Self {
        match source {
            PySource::Immutable(vfs) => Self::Immutable(vfs.get().tree.clone()),
            PySource::Captured(snapshot) => Self::Captured(snapshot.get().inner.clone()),
            PySource::Host(path) => Self::Host(path),
        }
    }

    fn source(&self) -> Source<'_> {
        match self {
            Self::Immutable(tree) => Source::Immutable(tree),
            Self::Captured(cut) => Source::Captured(cut),
            Self::Host(path) => Source::Host(path),
        }
    }
}

fn requirement(value: &str) -> PyResult<Require> {
    match value {
        "point-in-time" => Ok(Require::PointInTime),
        "scan" => Ok(Require::Scan),
        _ => Err(fail("require must be 'point-in-time' or 'scan'")),
    }
}

#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _tree_capabilities(source: PySource, quiescent: bool) -> String {
    host::capabilities(Owned::extract(source).source(), quiescent).to_string()
}

#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _tree_snapshot(
    py: Python<'_>,
    source: PySource,
    require: &str,
    quiescent: bool,
) -> PyResult<PyTreeSnapshot> {
    let owned = Owned::extract(source);
    let require = requirement(require)?;
    py.detach(|| host::snapshot(owned.source(), require, quiescent))
        .map(|inner| PyTreeSnapshot { inner })
        .map_err(host_error)
}

#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _tree_hash(
    py: Python<'_>,
    path: PathBuf,
    require: &str,
    quiescent: bool,
    layout: bool,
) -> PyResult<(&'static str, PyCid, String)> {
    let require = requirement(require)?;
    let identity = py
        .detach(|| host::hash(&path, require, quiescent, layout))
        .map_err(host_error)?;
    let kind = match identity.kind {
        host::Kind::FileBytes => "file-bytes",
        host::Kind::TreeRoot => "tree-root",
        host::Kind::LayoutManifest => "layout-manifest",
    };
    Ok((kind, identity.cid.into(), identity.consistency.to_string()))
}

#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _tree_copy(
    py: Python<'_>,
    cas: &PyCas,
    source: PySource,
    request_id: &str,
    require: &str,
    quiescent: bool,
) -> PyResult<(PyCid, String, u64, u64)> {
    let dst = cas.sqlite_path.as_ref().ok_or_else(|| {
        raise_as(
            Class::Unsupported,
            "copy requires a writable file-backed Cas.sqlite",
        )
    })?;
    let owned = Owned::extract(source);
    let require = requirement(require)?;
    let receipt = py
        .detach(|| host::copy_to(dst, owned.source(), request_id, require, quiescent))
        .map_err(host_error)?;
    Ok((
        receipt.root.into(),
        receipt.consistency.to_string(),
        receipt.copied.blocks,
        receipt.copied.bytes,
    ))
}

#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _tree_restore(py: Python<'_>, source: PySource, path: PathBuf) -> PyResult<()> {
    let owned = Owned::extract(source);
    let tree = match &owned {
        Owned::Immutable(tree) => tree,
        Owned::Captured(cut) => cut.tree(),
        Owned::Host(_) => return Err(fail("restore takes a Vfs or TreeSnapshot")),
    };
    py.detach(|| host::restore(tree, &path)).map_err(host_error)
}

pub(super) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    // These helpers are imported by covalence.tree, not exported by _native.
    m.setattr(
        "_tree_capabilities",
        wrap_pyfunction!(_tree_capabilities, m)?,
    )?;
    m.setattr("_tree_snapshot", wrap_pyfunction!(_tree_snapshot, m)?)?;
    m.setattr("_tree_hash", wrap_pyfunction!(_tree_hash, m)?)?;
    m.setattr("_tree_copy", wrap_pyfunction!(_tree_copy, m)?)?;
    m.setattr("_tree_restore", wrap_pyfunction!(_tree_restore, m)?)?;
    Ok(())
}
