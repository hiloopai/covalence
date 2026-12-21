//! Block exchange and graph verification over synchronous clients.

use covalence_cas_client::exchange::{self, BlockTransfer, Error, Limits};
use covalence_lib_cid::Cid;
use covalence_lib_data::Bytes;
use covalence_lib_python::pyo3::{
    prelude::*,
    pybacked::PyBackedBytes,
    types::{PyBytes, PyList},
};

use crate::{Class, PyCid, clients, count, raise_as};

fn error(e: Error) -> PyErr {
    match e {
        Error::Cas { source } => clients::cas_error(source),
        Error::Walk { source } => clients::walk_error(source),
        Error::OfferLimit
        | Error::BlockLimit
        | Error::ByteLimit
        | Error::BlockByteLimit
        | Error::BatchByteLimit
        | Error::DepthLimit => raise_as(Class::Overflow, e),
        _ => raise_as(Class::Integrity, e),
    }
}

fn keys(items: &Bound<'_, PyAny>, max: usize, exceeded: Error) -> PyResult<Vec<Cid>> {
    let mut keys = Vec::new();
    for item in items.try_iter()? {
        let item = item?;
        if keys.len() == max {
            return Err(error(exceeded));
        }
        keys.push(clients::key(&item)?);
    }
    Ok(keys)
}

fn cids(keys: Vec<Cid>) -> Vec<PyCid> {
    keys.into_iter().map(clients::cid).collect()
}

/// Exchange missing blocks with a cumulative count and byte limit.
///
/// Keep one instance per endpoint across batches. Bounds are inclusive and
/// count payload bytes only. Exceeded limits raise OverflowError. Invalid
/// selections, blocks or receipts raise IntegrityError. Missing source
/// blocks raise StoreError. Providers receive full CIDs on reads.
#[pyclass(name = "BlockTransfer", module = "covalence.cas")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct PyTransfer(BlockTransfer);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyTransfer {
    #[new]
    #[pyo3(signature = (*, max_offer, max_batch_bytes, max_blocks, max_bytes, max_block_bytes))]
    fn new(
        #[pyo3(from_py_with = count)] max_offer: usize,
        #[pyo3(from_py_with = count)] max_batch_bytes: u64,
        #[pyo3(from_py_with = count)] max_blocks: usize,
        #[pyo3(from_py_with = count)] max_bytes: u64,
        #[pyo3(from_py_with = count)] max_block_bytes: u64,
    ) -> Self {
        Self(BlockTransfer::new(
            max_offer,
            max_batch_bytes,
            Limits {
                max_blocks,
                max_bytes,
                max_block_bytes,
            },
        ))
    }

    /// Probe distinct CIDs in order. Pass only keys already permitted for lookup.
    fn missing(
        &self,
        py: Python<'_>,
        client: Bound<'_, PyAny>,
        offered: &Bound<'_, PyAny>,
    ) -> PyResult<Vec<PyCid>> {
        let offered = keys(offered, self.0.max_offer(), Error::OfferLimit)?;
        let store = clients::store(client);
        py.detach(|| self.0.missing(&store, &offered))
            .map(cids)
            .map_err(error)
    }

    /// Check the ordered subset before fetching and verifying its payload.
    ///
    /// The source can be a client or a mapping from full CIDs to bytes.
    /// A nonempty send requires a receipt before the next batch.
    fn send<'py>(
        &mut self,
        py: Python<'py>,
        source: Bound<'_, PyAny>,
        offered: &Bound<'_, PyAny>,
        missing: &Bound<'_, PyAny>,
    ) -> PyResult<Vec<Bound<'py, PyBytes>>> {
        let offered = keys(offered, self.0.max_offer(), Error::OfferLimit)?;
        let missing = keys(missing, offered.len(), Error::Selection)?;
        let store = clients::store(source);
        let blocks = py
            .detach(|| self.0.send(&store, &offered, &missing))
            .map_err(error)?;
        Ok(blocks.iter().map(|data| PyBytes::new(py, data)).collect())
    }

    /// Require the previous send's exact full CIDs in order.
    fn acknowledge(&mut self, receipt: &Bound<'_, PyAny>) -> PyResult<()> {
        let receipt = keys(receipt, self.0.max_offer(), Error::Receipt)?;
        self.0.acknowledge(&receipt).map_err(error)
    }

    /// Check every block against the local request before writing any of them.
    ///
    /// Return the full requested CIDs after checking every raw write receipt.
    /// A store failure can leave partial writes and consumes the batch budget.
    fn receive(
        &mut self,
        py: Python<'_>,
        client: Bound<'_, PyAny>,
        requested: &Bound<'_, PyAny>,
        blocks: &Bound<'_, PyList>,
    ) -> PyResult<Vec<PyCid>> {
        let requested = keys(requested, self.0.max_offer(), Error::OfferLimit)?;
        if blocks.len() != requested.len() {
            return Err(error(Error::Length));
        }
        let blocks = blocks
            .iter()
            .map(|b| {
                let data = b.cast::<PyBytes>()?.extract::<PyBackedBytes>()?;
                Ok(Bytes::from_owner(data))
            })
            .collect::<PyResult<_>>()?;
        let store = clients::store(client);
        py.detach(|| self.0.receive(&store, &requested, blocks))
            .map(cids)
            .map_err(error)
    }
}

/// Verify the entire graph from trusted roots and return child-first CIDs.
///
/// Count each full CID once. max_depth bounds edges on every path, including
/// shared subtrees. max_blocks also bounds the input root count. Providers
/// receive full CIDs. Exceeded bounds raise OverflowError, absent blocks
/// raise StoreError and invalid blocks raise IntegrityError.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3", signature=(client, roots, *, max_blocks, max_bytes, max_block_bytes, max_depth))]
fn verify_closure(
    py: Python<'_>,
    client: Bound<'_, PyAny>,
    roots: &Bound<'_, PyAny>,
    #[pyo3(from_py_with = count)] max_blocks: usize,
    #[pyo3(from_py_with = count)] max_bytes: u64,
    #[pyo3(from_py_with = count)] max_block_bytes: u64,
    #[pyo3(from_py_with = count)] max_depth: usize,
) -> PyResult<Vec<PyCid>> {
    let roots = keys(roots, max_blocks, Error::BlockLimit)?;
    let store = clients::store(client);
    let limits = Limits {
        max_blocks,
        max_bytes,
        max_block_bytes,
    };
    py.detach(|| exchange::verify_closure(&store, &roots, limits, max_depth))
        .map(cids)
        .map_err(error)
}

/// Return verified bytes at the end of a path starting at a trusted root.
///
/// Include the root in the path. Check each full CID against its parent's
/// native links before reading it. Limits count the whole path. Exceeded
/// bounds raise OverflowError, absent blocks raise StoreError and invalid
/// paths or blocks raise IntegrityError.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3", signature=(client, root, path, *, max_blocks, max_bytes, max_block_bytes))]
fn read_path<'py>(
    py: Python<'py>,
    client: Bound<'_, PyAny>,
    root: &PyCid,
    path: &Bound<'_, PyAny>,
    #[pyo3(from_py_with = count)] max_blocks: usize,
    #[pyo3(from_py_with = count)] max_bytes: u64,
    #[pyo3(from_py_with = count)] max_block_bytes: u64,
) -> PyResult<Bound<'py, PyBytes>> {
    let root = root.key()?;
    let path = keys(path, max_blocks, Error::BlockLimit)?;
    let store = clients::store(client);
    let limits = Limits {
        max_blocks,
        max_bytes,
        max_block_bytes,
    };
    let data = py
        .detach(|| exchange::read_path(&store, root, &path, limits))
        .map_err(error)?;
    Ok(PyBytes::new(py, &data))
}

pub(super) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyTransfer>()?;
    for f in [
        wrap_pyfunction!(verify_closure, m)?,
        wrap_pyfunction!(read_path, m)?,
    ] {
        f.setattr("__module__", "covalence.cas")?;
        m.add_function(f)?;
    }
    Ok(())
}
