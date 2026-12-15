//! Python record and exception conversions for native OpenStreetMap queries.

use std::collections::BTreeMap;

use covalence_cas_history::{
    Adapter,
    osm::{self, Bounds, Geometry, Kind, ObjectId, ObjectState, Osm, OsmHistory, Version},
};
use covalence_lib_python::pyo3::{
    IntoPyObjectExt,
    exceptions::PyKeyError,
    prelude::*,
    types::{PyBool, PyDict, PyInt, PyList},
    wrap_pyfunction,
};

use super::{count, error, projection_to_py};
use crate::{PyCas, fail};

fn records(py: Python<'_>) -> PyResult<Bound<'_, PyModule>> {
    py.import("covalence.history.osm")
}

pub(super) fn sequence_error(reason: &str, expected: Option<u64>, received: u64) -> PyErr {
    Python::attach(|py| {
        let result = records(py)
            .and_then(|m| m.getattr("SequenceError"))
            .and_then(|cls| cls.call1((reason, expected, received)));
        match result {
            Ok(err) => PyErr::from_value(err),
            Err(err) => err,
        }
    })
}

fn key((kind, id): ObjectId) -> (&'static str, i64) {
    (kind.name(), id)
}

fn integer(value: &Bound<'_, PyAny>) -> PyResult<i64> {
    value.cast_exact::<PyInt>().map_err(fail)?;
    value.extract::<i64>().map_err(fail)
}

// The original query API also accepts canonical decimal identifiers.
fn query_id(value: &Bound<'_, PyAny>) -> PyResult<i64> {
    if let Ok(s) = value.extract::<String>() {
        let id: i64 = s.parse().map_err(fail)?;
        if id.to_string() != s {
            return Err(fail("invalid OSM ID or version"));
        }
        Ok(id)
    } else {
        integer(value)
    }
}

fn query_kind(name: &str) -> PyResult<Kind> {
    Kind::parse(name).map_err(|_| PyKeyError::new_err(name.to_owned()))
}

fn edges(bounds: &Bound<'_, PyAny>) -> PyResult<Bounds> {
    let mut items = bounds.try_iter()?;
    let mut edges = [0; 4];
    for edge in &mut edges {
        *edge = integer(&items.next().ok_or_else(|| fail("expected four bounds"))??)?;
    }
    if items.next().transpose()?.is_some() {
        return Err(fail("expected four bounds"));
    }
    Bounds::new(edges).map_err(error)
}

fn observation(m: &Bound<'_, PyModule>, v: Version) -> PyResult<Py<PyAny>> {
    let py = m.py();
    let visible = v.geometry.is_some();
    let shape = match v.geometry {
        None => py.None(),
        Some(Geometry::Node(point)) => point.into_py_any(py)?,
        Some(Geometry::Way(nodes)) => nodes.into_py_any(py)?,
        Some(Geometry::Relation(members)) => {
            let rows = PyList::empty(py);
            for (kind, id, role) in members {
                rows.append([
                    kind.into_py_any(py)?,
                    id.into_py_any(py)?,
                    role.into_py_any(py)?,
                ])?;
            }
            rows.into_any().unbind()
        }
    };
    Ok(m.getattr("Version")?
        .call1((
            v.version,
            v.timestamp,
            visible,
            shape,
            v.tags,
            v.ordinal,
            v.raw_root,
        ))?
        .unbind())
}

fn state(py: Python<'_>, state: ObjectState) -> PyResult<Py<PyAny>> {
    let m = records(py)?;
    let name = state.name();
    let (v, gap) = match state {
        ObjectState::Observed(v) => (Some(observation(&m, v)?), None),
        ObjectState::Gap(a, b) => (None, Some((a, b))),
        ObjectState::Absent => (None, None),
    };
    Ok(m.getattr("ObjectState")?.call1((name, v, gap))?.unbind())
}

fn gaps(m: &Bound<'_, PyModule>, gaps: osm::Gaps) -> PyResult<(Py<PyList>, Py<PyDict>)> {
    let errors = PyList::empty(m.py());
    let cls = m.getattr("MissingReferenceError")?;
    for (source, target, status) in gaps.missing {
        errors.append(cls.call1((key(source), key(target), status))?)?;
    }
    let intervals = PyDict::new(m.py());
    for (id, range) in gaps.versions {
        intervals.set_item(key(id), range)?;
    }
    Ok((errors.unbind(), intervals.unbind()))
}

/// Check the complete framing of an OSM PBF part.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _osm_pbf(py: Python<'_>, data: &[u8]) -> PyResult<()> {
    py.detach(|| osm::validate_pbf(data)).map_err(error)
}

/// Name the wire format for this regional part.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _osm_schema(baseline: &Bound<'_, PyAny>) -> PyResult<&'static str> {
    Ok(Osm::schema(
        baseline.cast::<PyBool>().map_err(fail)?.is_true(),
    ))
}

/// Index one pinned regional cut.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _osm_derive(
    py: Python<'_>,
    cas: &PyCas,
    data: &[u8],
    feed: String,
    sequence: &Bound<'_, PyAny>,
    utc: String,
    baseline: &Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    let adapter = Osm {
        feed,
        sequence: count(sequence)?,
        utc,
        baseline: baseline.cast::<PyBool>().map_err(fail)?.is_true(),
    };
    let projection = py
        .detach(|| adapter.derive(&cas.inner, data))
        .map_err(error)?;
    projection_to_py(py, projection)
}

/// Index one complete OSM history part.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn _osm_derive_archive(
    py: Python<'_>,
    cas: &PyCas,
    data: &[u8],
    through: String,
) -> PyResult<Py<PyAny>> {
    let projection = py
        .detach(|| OsmHistory { through }.derive(&cas.inner, data))
        .map_err(error)?;
    projection_to_py(py, projection)
}

/// Read available versions through an exact cut.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3", name = "history")]
fn _osm_history(
    py: Python<'_>,
    cas: &PyCas,
    manifests: &Bound<'_, PyAny>,
    kind: &str,
    #[pyo3(from_py_with = query_id)] oid: i64,
    utc: &str,
) -> PyResult<Vec<Py<PyAny>>> {
    let manifests = super::manifests(manifests)?;
    let kind = query_kind(kind)?;
    let versions = py
        .detach(|| osm::history(&cas.inner, &manifests, (kind, oid), utc))
        .map_err(error)?;
    let m = records(py)?;
    versions.into_iter().map(|v| observation(&m, v)).collect()
}

/// Select live nodes inside closed E7 bounds and ways with any such node.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3", name = "bbox")]
fn _osm_bbox(
    py: Python<'_>,
    cas: &PyCas,
    manifests: &Bound<'_, PyAny>,
    utc: &str,
    #[pyo3(from_py_with = edges)] bounds: Bounds,
) -> PyResult<Py<PyAny>> {
    let manifests = super::manifests(manifests)?;
    let area = py
        .detach(|| osm::bbox(&cas.inner, &manifests, utc, bounds))
        .map_err(error)?;
    Ok(records(py)?
        .getattr("Spatial")?
        .call1((area.nodes, area.ways, area.missing))?
        .unbind())
}

/// Read the CAS indexes of an OSM archive after verifying its manifest.
#[pyclass(frozen, module = "covalence.history.osm")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct Archive(osm::Archive);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Archive {
    #[new]
    fn new(py: Python<'_>, cas: &PyCas, manifest: &Bound<'_, PyAny>) -> PyResult<Self> {
        let manifest = super::manifest(manifest)?;
        py.detach(|| osm::Archive::open(cas.inner.clone(), &manifest))
            .map(Self)
            .map_err(error)
    }

    /// Read an exact version, reporting missing versions in the observed range.
    fn object_version(
        &self,
        py: Python<'_>,
        kind: &str,
        #[pyo3(from_py_with = query_id)] oid: i64,
        #[pyo3(from_py_with = query_id)] version: i64,
    ) -> PyResult<Py<PyAny>> {
        let kind = query_kind(kind)?;
        let row = py
            .detach(|| self.0.object_version((kind, oid), version))
            .map_err(error)?;
        state(py, row)
    }

    /// Read an object at an inclusive UTC time or report deletion, absence or a gap.
    fn object_at(
        &self,
        py: Python<'_>,
        kind: &str,
        #[pyo3(from_py_with = query_id)] oid: i64,
        utc: &str,
    ) -> PyResult<Py<PyAny>> {
        let kind = query_kind(kind)?;
        let row = py
            .detach(|| self.0.object_at((kind, oid), utc))
            .map_err(error)?;
        state(py, row)
    }

    /// Read all live versions and report uncertain versions and unresolved references.
    fn snapshot(&self, py: Python<'_>, utc: &str) -> PyResult<Py<PyAny>> {
        let s = py.detach(|| self.0.snapshot(utc)).map_err(error)?;
        let m = records(py)?;
        let objects = PyDict::new(py);
        for (id, version) in s.objects {
            objects.set_item(key(id), observation(&m, version)?)?;
        }
        let (missing, gaps) = gaps(&m, s.gaps)?;
        Ok(m.getattr("Snapshot")?
            .call1((objects, missing, gaps))?
            .unbind())
    }

    /// Read live nodes in closed E7 bounds and ways with a live vertex in bounds.
    fn bbox(
        &self,
        py: Python<'_>,
        utc: &str,
        #[pyo3(from_py_with = edges)] bounds: Bounds,
    ) -> PyResult<Py<PyAny>> {
        let area = py.detach(|| self.0.bbox(utc, bounds)).map_err(error)?;
        let m = records(py)?;
        let versions = |rows: BTreeMap<i64, Version>| -> PyResult<_> {
            let out = PyDict::new(py);
            for (id, version) in rows {
                out.set_item(id, observation(&m, version)?)?;
            }
            Ok(out)
        };
        let (missing, gaps) = gaps(&m, area.gaps)?;
        Ok(m.getattr("HistorySpatial")?
            .call1((
                versions(area.nodes)?,
                versions(area.ways)?,
                area.vertices,
                missing,
                gaps,
            ))?
            .unbind())
    }
}

pub(super) fn add(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.setattr("_osm_translation", Osm::TRANSLATION)?;
    module.setattr(
        "_osm_archive_ids",
        (OsmHistory::INPUT_SCHEMA, OsmHistory::TRANSLATION),
    )?;
    module.setattr("_osm_pbf", wrap_pyfunction!(_osm_pbf, module)?)?;
    module.setattr("_osm_schema", wrap_pyfunction!(_osm_schema, module)?)?;
    module.setattr("_osm_derive", wrap_pyfunction!(_osm_derive, module)?)?;
    module.setattr(
        "_osm_derive_archive",
        wrap_pyfunction!(_osm_derive_archive, module)?,
    )?;
    for (name, f) in [
        ("_osm_history", wrap_pyfunction!(_osm_history, module)?),
        ("_osm_bbox", wrap_pyfunction!(_osm_bbox, module)?),
    ] {
        f.setattr("__module__", "covalence.history.osm")?;
        module.setattr(name, f)?;
    }
    module.setattr("_OsmArchive", module.py().get_type::<Archive>())
}
