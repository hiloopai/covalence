//! Single-root CARv2 file transfers.

use std::{
    fs::{File, Metadata},
    io::{BufReader, BufWriter, ErrorKind},
    path::PathBuf,
    sync::Arc,
};

use covalence_cas_car::{CarLimits, CarStreamReader, CarV2WriteOptions, CarV2Writer, Error};
use covalence_lib_cid::{Cid, Fact, Format};
use covalence_lib_data::Bytes;
use covalence_lib_python::pyo3::{
    prelude::*,
    pybacked::PyBackedBytes,
    types::{PyBytes, PyIterator},
};
use tempfile::NamedTempFile;

use crate::{PyCid, errors::Raise, fail, raise, raise_as};

fn archive_error(error: Error) -> PyErr {
    match error {
        Error::Io { source } if source.kind() != ErrorKind::UnexpectedEof => source.into(),
        Error::Cid {
            source: e @ covalence_lib_cid::Error::Mismatch,
        } => raise(e),
        _ => fail(error),
    }
}

fn profile(cid: Cid) -> PyResult<Cid> {
    if !matches!(cid.format(), Format::BLAKE3 | Format::DRISL_BLAKE3) || cid.digest().len() != 32 {
        return Err(fail(format!(
            "expected a raw or DRISL BLAKE3 CID, got {cid}"
        )));
    }
    Ok(cid)
}

fn limits(max_bytes: u64, max_blocks: usize, max_index_bytes: u64) -> CarLimits {
    CarLimits {
        max_total_bytes: max_bytes,
        max_section_size: max_bytes,
        max_blocks,
        max_index_size: max_index_bytes,
        max_header_size: 64 << 10,
    }
}

type Block<'py> = (PyCid, Bound<'py, PyBytes>);

struct Chunk {
    reader: CarStreamReader<BufReader<Arc<File>>>,
    file: Arc<File>,
    before: Metadata,
}

impl Chunk {
    fn check_unchanged(&self) -> PyResult<()> {
        let after = self.file.metadata()?;
        let before = &self.before;
        let changed = before.len() != after.len() || before.modified()? != after.modified()?;
        #[cfg(unix)]
        let changed = {
            use std::os::unix::fs::MetadataExt;
            changed || (before.ctime(), before.ctime_nsec()) != (after.ctime(), after.ctime_nsec())
        };
        if changed {
            return Err(fail("CAR file changed while reading"));
        }
        Ok(())
    }
}

#[pyclass(name = "_ArchiveBlocks", module = "covalence")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct Blocks(Option<Box<Chunk>>);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Blocks {
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__<'py>(&mut self, py: Python<'py>) -> PyResult<Option<Block<'py>>> {
        let Some(mut chunk) = self.0.take() else {
            return Ok(None);
        };
        let Some(fact) = py
            .detach(|| chunk.reader.next())
            .transpose()
            .map_err(archive_error)?
        else {
            py.detach(|| chunk.check_unchanged())?;
            return Ok(None);
        };
        let cid = profile(*fact.claim())?;
        self.0 = Some(chunk);
        Ok(Some((
            PyCid { inner: cid.into() },
            PyBytes::new(py, fact.bytes()),
        )))
    }
}

/// Read and write single-root CARv2 files with raw or DRISL BLAKE3 CIDs.
///
/// The root may be external. Duplicate sections retain their order.
/// Verification checks digests without decoding payloads or following links.
///
/// >>> from itertools import chain
/// >>> from pathlib import Path
/// >>> from tempfile import TemporaryDirectory
/// >>> from covalence import ArchiveCodec, Cid
/// >>> root = Cid.of(b"root")
/// >>> blocks = [(Cid.of(b"leaf"), b"leaf"), (root, b"root")]
/// >>> limits = dict(max_bytes=1024, max_blocks=1)
/// >>> source = remaining = iter(blocks)
/// >>> received = []
/// >>> with TemporaryDirectory() as directory:
/// ...     path = Path(directory) / "chunk.car"
/// ...     while True:
/// ...         cids, pending = ArchiveCodec.write_chunk(path, root, remaining, **limits)
/// ...         if cids:
/// ...             received.extend(ArchiveCodec.iter_verified(path, root, max_index_bytes=0, **limits))
/// ...         if pending is None:
/// ...             break
/// ...         remaining = chain([pending], source)
/// >>> received == blocks
/// True
#[pyclass(frozen, module = "covalence")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
pub(super) struct ArchiveCodec;

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl ArchiveCodec {
    /// Open a CARv2 file and yield each verified (CID, bytes) pair.
    ///
    /// The canonical header must name only root. max_bytes includes framing
    /// and padding before the optional index. max_blocks counts duplicates.
    /// Indexed reads retain a CID and offset per section and buffer the
    /// index up to its file extent, subject to max_index_bytes.
    /// Exhaust the iterator to check index entries, coverage and file metadata.
    /// Invalid input or exceeded limits raise ValueError. Earlier verified
    /// blocks may already have been yielded. File errors raise OSError.
    /// Keep the file unchanged while reading.
    #[staticmethod]
    #[pyo3(signature = (path, root, *, max_bytes, max_blocks, max_index_bytes))]
    fn iter_verified(
        py: Python<'_>,
        path: PathBuf,
        root: &PyCid,
        #[pyo3(from_py_with = crate::count)] max_bytes: u64,
        #[pyo3(from_py_with = crate::count)] max_blocks: usize,
        #[pyo3(from_py_with = crate::count)] max_index_bytes: u64,
    ) -> PyResult<Blocks> {
        let root = profile(root.key()?)?;
        let limits = limits(max_bytes, max_blocks, max_index_bytes);
        py.detach(|| {
            let file = Arc::new(File::open(path)?);
            let before = file.metadata()?;
            let reader = CarStreamReader::open_chunk(
                BufReader::new(file.clone()),
                before.len(),
                &root,
                &limits,
            )
            .map_err(archive_error)?;
            Ok(Blocks(Some(Box::new(Chunk {
                reader,
                file,
                before,
            }))))
        })
    }

    /// Write one verified, unindexed CARv2 chunk and return (cids, pending).
    ///
    /// Both limits must be positive. max_bytes includes all framing.
    /// Prepend pending to the remaining iterator for the next call unless
    /// it is None. Only written blocks have been verified. Empty input
    /// returns ([], None) without touching path.
    ///
    /// An oversized block or bad digest raises ValueError. File errors raise
    /// OSError. The file is replaced only on success. Consumed input is lost
    /// on failure.
    #[staticmethod]
    #[pyo3(signature = (path, root, blocks, *, max_bytes, max_blocks))]
    fn write_chunk<'py>(
        py: Python<'py>,
        path: PathBuf,
        root: &PyCid,
        mut blocks: Bound<'py, PyIterator>,
        #[pyo3(from_py_with = crate::count)] max_bytes: u64,
        #[pyo3(from_py_with = crate::count)] max_blocks: usize,
    ) -> PyResult<(Vec<PyCid>, Option<Block<'py>>)> {
        let root = profile(root.key()?)?;
        if max_blocks == 0 || max_bytes == 0 {
            return Err(fail("chunk limits must be positive"));
        }
        let mut next_block = || -> PyResult<Option<Block<'py>>> {
            let Some(item) = blocks.next().transpose()? else {
                return Ok(None);
            };
            let (cid, data): (PyRef<'_, PyCid>, Bound<'_, PyBytes>) = item.extract()?;
            Ok(Some((cid.clone(), data)))
        };
        let mut pending = next_block()?;
        let Some((first, _)) = &pending else {
            return Ok((Vec::new(), None));
        };
        let options = CarV2WriteOptions {
            index: None,
            limits: limits(max_bytes, max_blocks, 0),
        };
        let mut writer = py.detach(|| {
            let parent = path
                .parent()
                .ok_or_else(|| fail("missing destination directory"))?;
            let file = NamedTempFile::new_in(parent)?;
            // Batch small sections, but never reserve a whole large chunk.
            let capacity = max_bytes.min(128 << 10) as usize;
            let output = BufWriter::with_capacity(capacity, file);
            CarV2Writer::new(output, &[root], &options).map_err(|e| match e {
                Error::Limit { .. } => fail(format!("block {}: {e}", first.inner)),
                _ => archive_error(e),
            })
        })?;
        let mut cids = Vec::new();
        while let Some((cid, data)) = pending.take() {
            let key = cid.key()?;
            if !writer
                .fits_block(&key, data.as_bytes().len())
                .map_err(|e| fail(format!("block {key}: {e}")))?
            {
                pending = Some((cid, data));
                break;
            }
            profile(key)?;
            let bytes = Bytes::from_owner(PyBackedBytes::from(data));
            py.detach(|| {
                let fact = Fact::new(key, bytes)
                    .map_err(|e| raise_as(e.class(), format!("block {key}: {e}")))?;
                writer.write_fact(&fact).map_err(archive_error)
            })?;
            cids.push(cid);
            pending = next_block()?;
            if cids.len() == max_blocks {
                break;
            }
        }
        py.detach(|| {
            writer
                .finish()
                .map_err(archive_error)?
                .into_inner()
                .map_err(|e| PyErr::from(e.into_error()))?
                .persist(path)
                .map_err(|e| PyErr::from(e.error))
        })?;
        Ok((cids, pending))
    }
}
