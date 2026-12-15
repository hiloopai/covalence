//! Python-owned binary sources and sinks for the native streaming methods.

mod download;
mod upload;

pub(super) use download::download;
pub(super) use upload::{hash_fileobj, upload};

use covalence_lib_python::pyo3::{exceptions::PyValueError, prelude::*, pybacked::PyBackedBytes};

/// The most bytes per callback for uploads and downloads of a single block.
const CHUNK_BYTES: usize = 1 << 20;

/// Read up to the requested number of bytes from a Python binary source.
pub(super) fn read_chunk(source: &Bound<'_, PyAny>, size: usize) -> PyResult<PyBackedBytes> {
    let bytes: PyBackedBytes = source.call_method1("read", (size,))?.extract()?;
    if bytes.len() > size {
        return Err(PyValueError::new_err(
            "read returned more bytes than requested",
        ));
    }
    Ok(bytes)
}

/// Reject an impossible exact length before calling the source or sink.
fn check_limits(max_bytes: u64, expected_length: Option<u64>) -> PyResult<()> {
    if expected_length.is_some_and(|length| length > max_bytes) {
        return Err(PyValueError::new_err("expected_length exceeds max_bytes"));
    }
    Ok(())
}
