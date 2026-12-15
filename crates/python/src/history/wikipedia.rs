use covalence_cas_history::{
    Adapter,
    wikipedia::{Release, Revision, Revisions, Text, Wikipedia},
};
use covalence_lib_python::pyo3::{prelude::*, types::PyBytes, wrap_pyfunction};

use super::{count, error, manifest, projection_to_py, source, source_to_py};
use crate::{PyCid, clients::store, fail};

/// Translate all revisions in a compressed export part.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _wiki_derive(py: Python<'_>, cas: Bound<'_, PyAny>, data: &[u8]) -> PyResult<Py<PyAny>> {
    let store = store(cas);
    let projection = py
        .detach(|| Wikipedia.derive(&store, data))
        .map_err(error)?;
    projection_to_py(py, projection)
}

fn index(part: &Bound<'_, PyAny>) -> PyResult<Revisions> {
    let release = part
        .py()
        .import("covalence.history.wikipedia_release")?
        .getattr("Release")?;
    if part.is_instance(&release)? {
        let root = part.getattr("history")?.cast::<PyCid>()?.get().dasl()?;
        let interval = count(&part.getattr("checkpoint_interval")?)?;
        Revisions::release(root, interval).map_err(error)
    } else {
        Revisions::part(&manifest(part)?).map_err(error)
    }
}

fn revision_to_py(py: Python<'_>, r: Revision) -> PyResult<Py<PyAny>> {
    let state = r.text.state();
    let data = match r.text {
        Text::Present(data) => Some(PyBytes::new(py, &data)),
        _ => None,
    };
    Ok(py
        .import("covalence.history.wikipedia")?
        .getattr("Revision")?
        .call1((
            r.page,
            r.revision,
            r.parent,
            r.timestamp,
            r.xml_offset,
            state,
            data,
        ))?
        .unbind())
}

/// Read an exact revision from a v1 part or v2 release.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _wiki_restore(
    py: Python<'_>,
    cas: Bound<'_, PyAny>,
    part: &Bound<'_, PyAny>,
    page: u64,
    revision: u64,
) -> PyResult<Py<PyAny>> {
    let index = index(part)?;
    let store = store(cas);
    let value = py
        .detach(|| index.restore(&store, page, revision))
        .map_err(error)?;
    revision_to_py(py, value)
}

/// Find the last revision through an inclusive UTC cutoff.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _wiki_page_at(
    py: Python<'_>,
    cas: Bound<'_, PyAny>,
    part: &Bound<'_, PyAny>,
    page: u64,
    utc: &str,
) -> PyResult<Option<Py<PyAny>>> {
    let index = index(part)?;
    let store = store(cas);
    let value = py
        .detach(|| index.page_at(&store, page, utc))
        .map_err(error)?;
    value.map(|r| revision_to_py(py, r)).transpose()
}

type Fields = (PyCid, Py<PyAny>, Option<PyCid>, PyCid, u64, u64, u64);

fn fields(py: Python<'_>, r: Release) -> PyResult<Fields> {
    Ok((
        r.cid.into(),
        source_to_py(py, r.source)?,
        r.previous.map(Into::into),
        r.history.into(),
        r.checkpoint_interval,
        r.pages,
        r.revisions,
    ))
}

/// Read and validate the named release manifest.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _wiki_open(py: Python<'_>, cas: Bound<'_, PyAny>, cid: &PyCid) -> PyResult<Fields> {
    let root = cid.dasl()?;
    let store = store(cas);
    fields(
        py,
        py.detach(|| Release::open(&store, root)).map_err(error)?,
    )
}

/// Build a release from pinned bytes, optionally reusing earlier revisions.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3", signature = (cas, pin, data, previous, interval))]
fn _wiki_ingest(
    py: Python<'_>,
    cas: Bound<'_, PyAny>,
    pin: &Bound<'_, PyAny>,
    data: &[u8],
    previous: Option<&PyCid>,
    interval: Option<&Bound<'_, PyAny>>,
) -> PyResult<Fields> {
    let store = store(cas);
    let pin = source(pin)?;
    let previous = previous.map(PyCid::dasl).transpose()?;
    let interval = interval
        .map(count)
        .transpose()
        .map_err(|_| fail("expected an integer checkpoint interval"))?;
    let release = py
        .detach(|| Release::ingest(&store, pin, data, previous, interval))
        .map_err(error)?;
    fields(py, release)
}

pub(super) fn add(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.setattr(
        "_wiki_ids",
        (Wikipedia::INPUT_SCHEMA, Wikipedia::TRANSLATION),
    )?;
    module.setattr("_wiki_derive", wrap_pyfunction!(_wiki_derive, module)?)?;
    module.setattr("_wiki_restore", wrap_pyfunction!(_wiki_restore, module)?)?;
    module.setattr("_wiki_page_at", wrap_pyfunction!(_wiki_page_at, module)?)?;
    module.setattr("_wiki_open", wrap_pyfunction!(_wiki_open, module)?)?;
    module.setattr("_wiki_ingest", wrap_pyfunction!(_wiki_ingest, module)?)
}
