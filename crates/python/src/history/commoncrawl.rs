use covalence_cas_history::{
    Adapter,
    commoncrawl::{CommonCrawl, lookup},
};
use covalence_lib_python::pyo3::{prelude::*, types::PyBytes, wrap_pyfunction};

use super::{count, error, projection_to_py};
use crate::PyCas;

/// Index one gzip WARC member after checking the compressed CDXJ range.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _crawl_derive(
    py: Python<'_>,
    cas: &PyCas,
    data: &[u8],
    cdx: &[u8],
    line: &Bound<'_, PyAny>,
    filename: &str,
    offset: &Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    let adapter = CommonCrawl {
        cdx,
        line: count(line)?,
        filename,
        offset: count(offset)?,
    };
    let projection = py
        .detach(|| adapter.derive(&cas.inner, data))
        .map_err(error)?;
    projection_to_py(py, projection)
}

type Capture<'py> = (
    String,
    String,
    Bound<'py, PyBytes>,
    &'static str,
    Option<Bound<'py, PyBytes>>,
);

/// Read the latest exact URL at or before the given UTC timestamp.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _crawl_lookup<'py>(
    py: Python<'py>,
    cas: &PyCas,
    manifests: &Bound<'_, PyAny>,
    url: &str,
    utc: &str,
) -> PyResult<Option<Capture<'py>>> {
    let manifests = super::manifests(manifests)?;
    let entry = py
        .detach(|| lookup(&cas.inner, &manifests, url, utc))
        .map_err(error)?;
    Ok(entry.map(|c| {
        (
            c.utc,
            c.record_id,
            PyBytes::new(py, &c.record),
            c.state,
            c.payload.map(|data| PyBytes::new(py, &data)),
        )
    }))
}

pub(super) fn add(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.setattr(
        "_crawl_ids",
        (CommonCrawl::INPUT_SCHEMA, CommonCrawl::TRANSLATION),
    )?;
    module.setattr("_crawl_derive", wrap_pyfunction!(_crawl_derive, module)?)?;
    module.setattr("_crawl_lookup", wrap_pyfunction!(_crawl_lookup, module)?)
}
