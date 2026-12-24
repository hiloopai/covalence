//! Python readers and iterators over Rust chunked files.

use std::{io, num::NonZeroUsize, sync::Arc};

use covalence_cas_client::{ChunkedFile as File, file};
use covalence_cas_trait::Cas;
use covalence_lib_cid::Blake3;
use covalence_lib_python::pyo3::{
    prelude::*,
    types::{PyBytes, PyTuple, PyType},
};

use crate::{PyCid, PyValue, clients, count, errors::Class, fail, raise_as, streams, to_native};

fn file_error(error: file::Error) -> PyErr {
    match error {
        file::Error::Cas { source } => clients::cas_error(source),
        file::Error::Io { source } => source.into(),
        file::Error::Missing { .. } => raise_as(Class::Store, error),
        file::Error::Invalid { .. } => fail(error),
        _ => raise_as(Class::Integrity, error),
    }
}

struct Source(Py<PyAny>);

impl io::Read for Source {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let chunk = Python::attach(|py| streams::read_chunk(self.0.bind(py), buffer.len()))
            .map_err(io::Error::other)?;
        buffer[..chunk.len()].copy_from_slice(&chunk);
        Ok(chunk.len())
    }
}

fn digest(obj: &Bound<'_, PyAny>) -> PyResult<[u8; 32]> {
    obj.cast::<PyBytes>()
        .map_err(fail)?
        .as_bytes()
        .try_into()
        .map_err(|_| fail("expected a 32-byte SHA-256 digest"))
}

/// An immutable manifest of raw BLAKE3 blocks in file order.
///
/// Repeated links count each time. Empty files have no links.
/// Construction checks the manifest's shape. Read the file to check its bytes.
#[pyclass(frozen, eq, hash, module = "covalence.files")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
#[derive(PartialEq, Eq, Hash)]
struct ChunkedFile(File);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl ChunkedFile {
    /// Default DRISL tag for files with unspecified block lengths.
    #[classattr]
    const TAG: &'static str = File::TAG;

    /// DRISL tag for files with a fixed block size.
    #[classattr]
    const FIXED_TAG: &'static str = File::FIXED_TAG;

    /// Maximum payload length in bytes of one block.
    #[classattr]
    const MAX_BLOCK_SIZE: usize = File::MAX_BLOCK_SIZE;

    /// Maximum number of links in a manifest, including repeats.
    #[classattr]
    const MAX_BLOCKS: usize = File::MAX_BLOCKS;

    #[new]
    fn new(
        #[pyo3(from_py_with = count)] size: u64,
        #[pyo3(from_py_with = digest)] sha256: [u8; 32],
        blocks: &Bound<'_, PyTuple>,
    ) -> PyResult<Self> {
        if blocks.len() > File::MAX_BLOCKS {
            return Err(fail("too many file block links"));
        }
        let links = blocks
            .iter()
            .map(|obj| {
                Blake3::try_from(obj.cast::<PyCid>().map_err(fail)?.get().inner).map_err(fail)
            })
            .collect::<PyResult<_>>()?;
        File::new(size, sha256, links).map(Self).map_err(file_error)
    }

    /// Return a v2 manifest with fixed-size blocks except for the last one.
    ///
    /// Use the block size passed to store. This checks the block count, not
    /// the bytes. Older readers only accept the default v1 format.
    fn with_block_size(&self, #[pyo3(from_py_with = count)] block_size: usize) -> PyResult<Self> {
        self.0
            .clone()
            .with_block_size(block_size)
            .map(Self)
            .map_err(file_error)
    }

    /// Fixed block size in bytes, or None for v1 manifests.
    #[getter]
    fn block_size(&self) -> Option<usize> {
        self.0.block_size()
    }

    /// Total length of the file in bytes.
    #[getter]
    fn size(&self) -> u64 {
        self.0.size()
    }

    /// The 32-byte SHA-256 digest of the concatenated blocks.
    #[getter]
    fn sha256<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, self.0.sha256())
    }

    /// Raw BLAKE3 links in file order, including repeats.
    #[getter]
    fn blocks<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        PyTuple::new(
            py,
            self.0
                .blocks()
                .iter()
                .map(|&cid| PyCid { inner: cid.into() }),
        )
    }

    /// Return the DRISL fields with native CID links and digest bytes.
    #[pyo3(signature = (*, mode="python"))]
    fn model_dump(&self, py: Python<'_>, mode: &str) -> PyResult<Py<PyAny>> {
        if mode != "python" {
            return Err(fail("expected python mode"));
        }
        to_native(py, &self.0.to_value())
    }

    /// Check the version and exact fields of a decoded DRISL manifest.
    #[classmethod]
    #[pyo3(signature = (obj, /, *, strict=true))]
    fn model_validate(
        _cls: &Bound<'_, PyType>,
        obj: &Bound<'_, PyAny>,
        strict: bool,
    ) -> PyResult<Self> {
        if !strict {
            return Err(fail("file manifests require strict validation"));
        }
        File::from_value(PyValue::new(obj)?.inner)
            .map(Self)
            .map_err(file_error)
    }

    /// Store blocks in one pass and return the verified manifest.
    ///
    /// Read from the current position without seeking or closing the source.
    /// Short reads are combined into full blocks except for the last one.
    /// Call with_block_size on the result to record that layout instead of v1.
    /// One extra byte is requested to check EOF. Reader and store errors propagate.
    ///
    /// - A window above one holds up to that many blocks in memory and stores
    ///   them with one put_many, which writes them to S3 at the same time.
    /// - Invalid limits or metadata raise ValueError before reading.
    /// - A wrong length, digest or write receipt raises IntegrityError.
    /// - Failure can leave blocks in the store. Publish the returned manifest
    ///   separately with put_typed or embed its fields in another record.
    #[classmethod]
    #[pyo3(signature = (client, source, *, size, sha256, block_size=File::MAX_BLOCK_SIZE, window=1))]
    fn store(
        cls: &Bound<'_, PyType>,
        client: Bound<'_, PyAny>,
        source: Py<PyAny>,
        #[pyo3(from_py_with = count)] size: u64,
        #[pyo3(from_py_with = digest)] sha256: [u8; 32],
        #[pyo3(from_py_with = count)] block_size: usize,
        #[pyo3(from_py_with = count)] window: usize,
    ) -> PyResult<Self> {
        let window = NonZeroUsize::new(window).ok_or_else(|| fail("window must be positive"))?;
        let cas = clients::store(client);
        cls.py()
            .detach(|| {
                let source = &mut Source(source);
                File::store_batches(cas.as_ref(), source, size, sha256, block_size, window)
            })
            .map(Self)
            .map_err(file_error)
    }

    /// Read bytes in [start, end), checking block CIDs and lengths, not SHA-256.
    ///
    /// Require 0 <= start <= end <= size or raise ValueError. Empty ranges
    /// fetch nothing. A fixed layout fetches only intersecting blocks. For v1,
    /// scan from the beginning through the requested end.
    fn read_range<'py>(
        &self,
        py: Python<'py>,
        client: Bound<'py, PyAny>,
        #[pyo3(from_py_with = count)] start: u64,
        #[pyo3(from_py_with = count)] end: u64,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let cas = clients::store(client);
        let bytes = py
            .detach(|| self.0.read_range(cas.as_ref(), start, end))
            .map_err(file_error)?;
        Ok(PyBytes::new(py, &bytes))
    }

    /// Read one verified block at a time and check the full file by the end.
    ///
    /// A missing block raises StoreError. A bad CID, length or digest raises
    /// IntegrityError. Earlier blocks may already have been yielded. Consume
    /// the entire iterator before accepting the file. A positive window above
    /// one prefetches at most that many blocks, never a whole multi-block file.
    #[pyo3(signature = (client, *, window=1))]
    fn iter_bytes(
        &self,
        client: Bound<'_, PyAny>,
        #[pyo3(from_py_with = count)] window: usize,
    ) -> PyResult<Blocks> {
        Ok(Blocks {
            reader: self.0.reader(),
            cas: clients::store(client),
            window: NonZeroUsize::new(window).ok_or_else(|| fail("window must be positive"))?,
            ready: Default::default(),
        })
    }
}

#[pyclass(name = "_Blocks", module = "covalence.files")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct Blocks {
    reader: file::FileReader,
    window: NonZeroUsize,
    ready: std::vec::IntoIter<covalence_lib_data::Bytes>,
    cas: Arc<dyn Cas>,
}

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Blocks {
    fn __iter__(slf: Py<Self>) -> Py<Self> {
        slf
    }

    fn __next__<'py>(&mut self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyBytes>>> {
        let block = if self.window.get() == 1 {
            py.detach(|| self.reader.next_block(self.cas.as_ref()))
                .map_err(file_error)?
        } else {
            if self.ready.len() == 0 {
                self.ready = py
                    .detach(|| self.reader.next_batch(self.cas.as_ref(), self.window))
                    .map_err(file_error)?
                    .into_iter();
            }
            self.ready.next()
        };
        Ok(block.map(|bytes| PyBytes::new(py, &bytes)))
    }
}

pub(super) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<ChunkedFile>()
}
