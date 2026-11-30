//! Python access to the candidate filesystem profile.

use std::path::PathBuf;

use covalence_cas_vfs::{Entry, Error, Path, Profile, Tree, changes};
use covalence_lib_python::pyo3;
use pyo3::{
    exceptions::{PyFileNotFoundError, PyNotADirectoryError},
    prelude::*,
    types::PyBytes,
};

use crate::{PyCas, PyCid, PyValue, errors::Class, fail, raise, raise_as};

fn fs_error(error: Error) -> PyErr {
    if error.missing_block().is_some() {
        return raise_as(Class::Store, error);
    }
    match error {
        Error::Cas { source }
        | Error::Map {
            source: covalence_cas_prolly::Error::Cas { source },
        } => raise(source),
        Error::NotFound { .. } => PyFileNotFoundError::new_err(error.to_string()),
        Error::NotADirectory { .. } => PyNotADirectoryError::new_err(error.to_string()),
        Error::Name { .. } | Error::Entry { .. } | Error::NotAFile { .. } => fail(error),
        Error::Unsupported { .. } => raise_as(Class::Unsupported, error),
        _ => raise_as(Class::Integrity, error),
    }
}

fn tree_path(bytes: &[u8]) -> PyResult<Path> {
    if bytes.is_empty() {
        Ok(Path::root())
    } else {
        Path::parse(bytes).map_err(fs_error)
    }
}

fn entry_value(entry: Entry) -> PyValue {
    PyValue {
        inner: entry.to_value(),
    }
}

/// An immutable filesystem tree in a Cas, using the candidate filesystem profile.
///
/// Paths are slash-separated bytes relative to the root. Use b"" for the root.
/// Entry values contain [0, cid, size] for a file, [1, cid, size] for an
/// executable, [2, target_bytes] for a symbolic link, or [3, cid] for a directory.
#[pyclass(frozen, name = "Vfs", module = "covalence")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
pub(super) struct PyVfs {
    pub(super) tree: Tree,
}

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyVfs {
    #[new]
    fn new(cas: &PyCas, root: &PyCid) -> PyResult<Self> {
        Ok(Self {
            tree: Tree::open(cas.inner.clone(), Profile::CANDIDATE, root.dasl()?),
        })
    }

    /// Import a stable local directory into the store on Unix.
    ///
    /// Preserves raw names, empty directories, symbolic link targets and the
    /// owner execute bit on regular files. Special files raise UnsupportedError.
    #[staticmethod]
    fn import_dir(py: Python<'_>, cas: &PyCas, directory: PathBuf) -> PyResult<Self> {
        #[cfg(unix)]
        {
            let tree = py
                .detach(|| covalence_cas_vfs::host::import_dir(&cas.inner, &directory))
                .map_err(host_error)?;
            Ok(Self { tree })
        }
        #[cfg(not(unix))]
        {
            let _ = (py, cas, directory);
            Err(raise_as(
                Class::Unsupported,
                "directory import requires Unix",
            ))
        }
    }

    /// The CID of the root directory.
    #[getter]
    fn root(&self) -> PyCid {
        self.tree.root().into()
    }

    /// Return the entry at path, or None when a name is absent.
    fn lookup(&self, py: Python<'_>, path: &[u8]) -> PyResult<Option<PyValue>> {
        let path = tree_path(path)?;
        let entry = py.detach(|| self.tree.lookup(&path)).map_err(fs_error)?;
        Ok(entry.map(entry_value))
    }

    /// Read a whole regular or executable file without following symbolic links.
    fn read<'py>(&self, py: Python<'py>, path: &[u8]) -> PyResult<Bound<'py, PyBytes>> {
        let path = tree_path(path)?;
        let bytes = py.detach(|| self.tree.read(&path)).map_err(fs_error)?;
        Ok(PyBytes::new(py, &bytes))
    }

    /// List up to limit (name, entry) pairs in byte order, starting after the given name.
    #[pyo3(signature = (path, *, after=None, limit=256))]
    fn list(
        &self,
        py: Python<'_>,
        path: &[u8],
        after: Option<&[u8]>,
        limit: usize,
    ) -> PyResult<Vec<(Vec<u8>, PyValue)>> {
        let path = tree_path(path)?;
        let page = py
            .detach(|| self.tree.list(&path, after, limit))
            .map_err(fs_error)?;
        Ok(page
            .into_iter()
            .map(|(name, entry)| (name.to_vec(), entry_value(entry)))
            .collect())
    }

    /// Return ordered (path, new_entry) edits from this tree to other.
    ///
    /// A removed path has new_entry None. A directory added or removed as a
    /// whole contributes one edit.
    fn diff(&self, py: Python<'_>, other: &PyVfs) -> PyResult<Vec<(Vec<u8>, Option<PyValue>)>> {
        py.detach(|| {
            changes(&self.tree, &other.tree)?
                .map(|item| {
                    let (path, edit) = item?;
                    Ok((path.to_slash(), edit.into_entry().map(entry_value)))
                })
                .collect::<Result<_, Error>>()
        })
        .map_err(fs_error)
    }
}

#[cfg(unix)]
pub(super) fn host_error(error: covalence_cas_vfs::host::Error) -> PyErr {
    use covalence_cas_vfs::host::Error::*;
    match error {
        Io { source } => source.into(),
        Tree { source } => fs_error(source),
        Store { source } => raise(source),
        Unsupported { .. } => raise_as(Class::Unsupported, error),
        Journal { .. } => raise_as(Class::Store, error),
        Receipt => raise_as(Class::Integrity, error),
        Request => fail(error),
    }
}

/// A captured directory with its original consistency and readable tree.
#[pyclass(frozen, name = "TreeSnapshot", module = "covalence")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
pub(super) struct PyTreeSnapshot {
    #[cfg(unix)]
    pub(super) inner: covalence_cas_vfs::host::Snapshot,
}

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyTreeSnapshot {
    /// The CID of the captured directory.
    #[getter]
    fn root(&self) -> PyResult<PyCid> {
        #[cfg(unix)]
        {
            Ok(self.inner.tree().root().into())
        }
        #[cfg(not(unix))]
        {
            Err(raise_as(Class::Unsupported, "tree capture requires Unix"))
        }
    }

    /// The original capture guarantee, not strengthened by later reads.
    #[getter]
    fn consistency(&self) -> PyResult<String> {
        #[cfg(unix)]
        {
            Ok(self.inner.consistency().to_string())
        }
        #[cfg(not(unix))]
        {
            Err(raise_as(Class::Unsupported, "tree capture requires Unix"))
        }
    }
}
