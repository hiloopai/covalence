//! Immutable v1 directories over synchronous block clients.

use std::sync::Arc;

use covalence_cas_client::VerifiedCas;
use covalence_cas_fs::{Directory, Entry, EntryKind, LeafMode};
use covalence_cas_trait::{Cas, GetExt, Put};
use covalence_lib_cid::{Bdasl, Cid, Codec, Fact, Format};
use covalence_lib_data::Bytes;
use covalence_lib_python::pyo3::{
    prelude::*,
    pybacked::PyBackedBytes,
    types::{PyBytes, PyTuple},
};

use crate::{PyCid, clients, count, errors::Class, fail, raise_as};

fn integrity(error: impl std::fmt::Display) -> PyErr {
    raise_as(Class::Integrity, error)
}

type Child<'py> = (Bound<'py, PyBytes>, &'static str, PyCid);

fn child<'py>(py: Python<'py>, name: &[u8], entry: &Entry) -> Child<'py> {
    let kind = match entry.kind {
        EntryKind::Leaf => "leaf",
        EntryKind::Directory => "directory",
    };
    (PyBytes::new(py, name), kind, entry.cid.into())
}

// Python block clients can require raw keys even for DRISL records.
fn load(cas: &dyn Cas, cid: Cid<Bdasl>) -> PyResult<Option<Directory>> {
    if cid.format() != Format::DRISL_BLAKE3 {
        return Err(integrity("expected a DRISL BLAKE3 directory CID"));
    }
    cas.get_fact(&cid.with_codec(Codec::Raw).into())
        .map_err(clients::cas_error)?
        .map(|fact| Directory::decode(fact.bytes()).map_err(integrity))
        .transpose()
}

/// One immutable v1 directory of (name, kind, CID) tuples.
///
/// Names are unique byte components. Kind is "leaf" or "directory".
/// Construction sorts by name and checks link formats without fetching
/// children. Invalid names, modes, kinds or links raise ValueError.
#[pyclass(frozen, eq, name = "Tree", module = "covalence")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
#[derive(PartialEq, Eq)]
pub(super) struct PyTree(Arc<Directory>);

impl From<Directory> for PyTree {
    fn from(directory: Directory) -> Self {
        Self(Arc::new(directory))
    }
}

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyTree {
    #[new]
    #[pyo3(signature = (children, *, mode="bytes"))]
    fn new(children: &Bound<'_, PyAny>, mode: &str) -> PyResult<Self> {
        let mode = match mode {
            "bytes" => LeafMode::Bytes,
            "dasl" => LeafMode::Dasl,
            _ => return Err(fail("expected bytes or dasl leaf mode")),
        };
        let mut entries = Vec::new();
        for item in children.try_iter()? {
            let (name, kind, cid) = item?.extract::<(PyBackedBytes, String, PyRef<'_, PyCid>)>()?;
            entries.push(Entry {
                name: Bytes::from_owner(name),
                kind: match kind.as_str() {
                    "leaf" => EntryKind::Leaf,
                    "directory" => EntryKind::Directory,
                    _ => return Err(fail("expected leaf or directory kind")),
                },
                cid: cid.dasl()?,
            });
        }
        children
            .py()
            .detach(|| Directory::new(mode, entries))
            .map(Self::from)
            .map_err(fail)
    }

    /// The leaf mode of this directory, "bytes" for raw blocks or "dasl" for DRISL values.
    #[getter]
    fn mode(&self) -> &'static str {
        match self.0.mode() {
            LeafMode::Bytes => "bytes",
            LeafMode::Dasl => "dasl",
        }
    }

    /// The immediate children in bytewise name order.
    #[getter]
    fn children<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        PyTuple::new(py, self.0.children().iter().map(|e| child(py, &e.name, e)))
    }

    /// Return the child tuple for an exact byte name, or None if absent.
    fn child<'py>(&self, py: Python<'py>, name: &[u8]) -> Option<Child<'py>> {
        self.0.child(name).map(|e| child(py, name, e))
    }

    /// Compute this directory's DRISL BLAKE3 CID without store access.
    fn cid(&self, py: Python<'_>) -> PyResult<PyCid> {
        py.detach(|| self.0.cid()).map(Into::into).map_err(fail)
    }

    /// Encode this directory as one canonical DRISL block.
    fn encode<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        let fact = py.detach(|| self.0.block()).map_err(fail)?;
        Ok(PyBytes::new(py, fact.bytes()))
    }

    /// Decode canonical v1 directory bytes without an expected CID.
    ///
    /// Invalid encodings and unsorted children raise IntegrityError.
    #[staticmethod]
    fn decode(py: Python<'_>, data: &[u8]) -> PyResult<Self> {
        py.detach(|| Directory::decode(data))
            .map(Self::from)
            .map_err(integrity)
    }

    /// Check bytes against a BDASL CID and recognize a v1 directory.
    ///
    /// Raw blocks and DRISL values without the v1 tag return None.
    /// Bad CIDs, invalid DRISL and malformed directories raise IntegrityError.
    #[staticmethod]
    fn from_block(py: Python<'_>, cid: &PyCid, data: PyBackedBytes) -> PyResult<Option<Self>> {
        let cid = cid.dasl().map_err(integrity)?;
        py.detach(|| {
            let block = Fact::new(cid, Bytes::from_owner(data)).map_err(integrity)?;
            Directory::from_block(&block)
                .map(|d| d.map(Self::from))
                .map_err(integrity)
        })
    }

    /// Write one directory and return its DRISL BLAKE3 CID after checked readback.
    ///
    /// A wrong raw receipt or missing or corrupt readback raises IntegrityError.
    /// No children are fetched. Failure can leave a block in the store.
    fn store(&self, py: Python<'_>, client: Bound<'_, PyAny>) -> PyResult<PyCid> {
        let cas = VerifiedCas::new(clients::store(client));
        py.detach(|| {
            let fact = self.0.block().map_err(fail)?;
            let cid = *fact.claim();
            let raw = cas.put_fact(fact.widen()).map_err(clients::cas_error)?;
            if cas.get_fact(&raw).map_err(clients::cas_error)?.is_none() {
                return Err(integrity(format!("missing directory after writing {cid}")));
            }
            Ok(cid.into())
        })
    }

    /// Read and verify one directory by its DRISL BLAKE3 CID, or return None on a miss.
    ///
    /// The client reads the corresponding raw key. A bad CID, corrupt
    /// block or invalid directory raises IntegrityError.
    #[staticmethod]
    fn load(py: Python<'_>, client: Bound<'_, PyAny>, cid: &PyCid) -> PyResult<Option<Self>> {
        let cid = cid.dasl().map_err(integrity)?;
        let cas = clients::store(client);
        py.detach(|| load(cas.as_ref(), cid))
            .map(|d| d.map(Self::from))
    }

    /// Yield (relative byte path, kind, CID) for each descendant in depth-first order.
    ///
    /// Directory blocks are read and verified before yielding their paths.
    /// Leaf blocks are never fetched. Paths use slash separators. Each
    /// path counts toward max_entries, even when links repeat. Exceeding
    /// the limit raises ValueError. A missing directory raises StoreError.
    #[pyo3(signature = (client, *, max_entries))]
    fn walk(
        &self,
        client: Bound<'_, PyAny>,
        #[pyo3(from_py_with = count)] max_entries: usize,
    ) -> Walk {
        Walk {
            cas: clients::store(client),
            remaining: max_entries,
            path: Vec::new(),
            stack: vec![Frame {
                directory: self.0.clone(),
                index: 0,
                prefix_len: 0,
            }],
        }
    }
}

struct Frame {
    directory: Arc<Directory>,
    index: usize,
    prefix_len: usize,
}

#[pyclass(name = "_TreeWalk", module = "covalence")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct Walk {
    cas: Arc<dyn Cas>,
    remaining: usize,
    path: Vec<u8>,
    stack: Vec<Frame>,
}

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Walk {
    fn __iter__(slf: Py<Self>) -> Py<Self> {
        slf
    }

    fn __next__<'py>(&mut self, py: Python<'py>) -> PyResult<Option<Child<'py>>> {
        self.next(py).inspect_err(|_| self.stack.clear())
    }
}

impl Walk {
    fn next<'py>(&mut self, py: Python<'py>) -> PyResult<Option<Child<'py>>> {
        while let Some(frame) = self.stack.last_mut() {
            let Some(entry) = frame.directory.children().get(frame.index) else {
                self.stack.pop();
                continue;
            };
            self.remaining = self
                .remaining
                .checked_sub(1)
                .ok_or_else(|| fail("tree walk exceeds max_entries"))?;
            frame.index += 1;
            self.path.truncate(frame.prefix_len);
            self.path.extend_from_slice(&entry.name);
            let item = child(py, &self.path, entry);
            if entry.kind == EntryKind::Directory {
                let cid = entry.cid;
                let subdir = py
                    .detach(|| load(self.cas.as_ref(), cid))?
                    .ok_or_else(|| raise_as(Class::Store, format!("missing directory {cid}")))?;
                self.path.push(b'/');
                self.stack.push(Frame {
                    directory: Arc::new(subdir),
                    index: 0,
                    prefix_len: self.path.len(),
                });
            }
            return Ok(Some(item));
        }
        Ok(None)
    }
}
