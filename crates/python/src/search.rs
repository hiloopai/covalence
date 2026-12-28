//! Immutable search roots. Only value conversion needs the interpreter lock.
use crate::{
    PyCas, PyCid,
    errors::{Class, Raise, raise},
    fail,
};
use covalence_cas_client::record;
use covalence_cas_search::{self as search, Key, Query as Q, Sort as S};
use covalence_lib_python::pyo3::{
    IntoPyObjectExt,
    prelude::*,
    types::{PyBytes, PyFloat, PyFrozenSet},
};
use std::{
    collections::BTreeMap,
    ops::Bound::{Excluded, Included, Unbounded},
};

impl Raise for search::Error {
    fn class(&self) -> Class {
        use search::Error::*;
        match self {
            Input { .. } => Class::Value,
            Store { source }
            | Manifest {
                source: record::Error::Store { source },
            } => source.class(),
            Missing { .. }
            | Manifest {
                source: record::Error::Missing { .. },
            } => Class::Store,
            _ => Class::Integrity,
        }
    }
}
fn root_of(cid: &PyCid) -> PyResult<search::Root> {
    search::Root::new(cid.dasl()?).map_err(fail)
}
fn cid(root: search::Root) -> PyCid {
    root.link().into()
}
fn id_of(id: &[u8]) -> PyResult<search::DocId> {
    search::DocId::new(id.to_vec()).map_err(raise)
}

#[derive(FromPyObject)]
#[pyo3(crate = "covalence_lib_python::pyo3")]
enum Word {
    Plain(String),
    Positioned(String, u32),
}

/// A document identified by bytes, with pre-split text, filters and an opaque payload.
///
/// Text values are sequences of words numbered from zero or (word, position) pairs.
/// Terms and integers may repeat a name. Appending replaces the same ID.
#[pyclass(frozen, from_py_object, module = "covalence.search")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
#[derive(Clone)]
struct Document(search::Document);
#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Document {
    #[new]
    #[pyo3(signature=(id,*,text=None,terms=Vec::new(),ints=Vec::new(),payload=&b""[..]))]
    fn new(
        id: &[u8],
        text: Option<BTreeMap<String, Vec<Word>>>,
        terms: Vec<(String, String)>,
        ints: Vec<(String, i64)>,
        payload: &[u8],
    ) -> PyResult<Self> {
        let mut doc = search::Document::new(id_of(id)?);
        for (name, values) in text.unwrap_or_default() {
            let tokens = (0..)
                .zip(values)
                .map(|(i, word)| match word {
                    Word::Plain(text) => search::Token { text, position: i },
                    Word::Positioned(text, position) => search::Token { text, position },
                })
                .collect();
            doc.text.insert(name, tokens);
        }
        doc.terms = terms.into_iter().collect();
        doc.ints = ints.into_iter().collect();
        doc.payload = payload.to_vec().into();
        Ok(Self(doc))
    }
}

/// A search or deletion predicate. Combine with &, | and ~.
#[pyclass(frozen, from_py_object, module = "covalence.search")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
#[derive(Clone)]
struct Query(Q);
#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Query {
    /// Match a document ID.
    #[staticmethod]
    fn id(id: &[u8]) -> PyResult<Self> {
        Ok(Self(Q::Id(id_of(id)?)))
    }
    /// Match an exact filter value.
    #[staticmethod]
    fn term(name: String, value: String) -> Self {
        Self(Q::Term { name, value })
    }
    /// Match filter values starting with prefix.
    #[staticmethod]
    fn term_prefix(name: String, prefix: String) -> Self {
        Self(Q::TermPrefix { name, prefix })
    }
    /// Match one word in a declared text field.
    #[staticmethod]
    fn word(field: String, word: String) -> Self {
        Self(Q::Word { field, word })
    }
    /// Match a word starting with prefix.
    #[staticmethod]
    fn word_prefix(field: String, prefix: String) -> Self {
        Self(Q::WordPrefix { field, prefix })
    }
    /// Match words at consecutive positions.
    #[staticmethod]
    fn phrase(field: String, words: Vec<String>) -> Self {
        Self(Q::Phrase { field, words })
    }
    /// Match any integer within the bounds. None means unbounded.
    #[staticmethod]
    #[pyo3(signature=(name,low=None,high=None,*,include_low=true,include_high=true))]
    fn int(
        name: String,
        low: Option<i64>,
        high: Option<i64>,
        include_low: bool,
        include_high: bool,
    ) -> Self {
        let bound = |v: Option<i64>, inc| {
            v.map_or(Unbounded, |n| if inc { Included(n) } else { Excluded(n) })
        };
        Self(Q::Int {
            name,
            range: (bound(low, include_low), bound(high, include_high)),
        })
    }
    /// Require every predicate. An empty sequence matches everything.
    #[staticmethod]
    fn all(queries: Vec<Query>) -> Self {
        Self(Q::All(queries.into_iter().map(|q| q.0).collect()))
    }
    /// Require at least one predicate. An empty sequence matches nothing.
    #[staticmethod]
    fn any(queries: Vec<Query>) -> Self {
        Self(Q::Any(queries.into_iter().map(|q| q.0).collect()))
    }
    /// Match documents outside the predicate.
    #[staticmethod]
    fn not_(query: Query) -> Self {
        Self(Q::Not(Box::new(query.0)))
    }
    /// Multiply the score by a positive factor.
    #[staticmethod]
    fn boost(query: Query, factor: f32) -> Self {
        Self(Q::Boost(Box::new(query.0), factor))
    }
    fn __and__(&self, other: Query) -> Self {
        Self::all(vec![self.clone(), other])
    }
    fn __or__(&self, other: Query) -> Self {
        Self::any(vec![self.clone(), other])
    }
    fn __invert__(&self) -> Self {
        Self::not_(self.clone())
    }
}

/// A sort key. Missing values sort last and ties break by ascending ID.
#[pyclass(frozen, from_py_object, module = "covalence.search")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
#[derive(Clone)]
struct Sort(S);
#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Sort {
    /// Highest score first.
    #[staticmethod]
    fn score() -> Self {
        Self(S::Score)
    }
    /// Smallest integer first, using the minimum per document.
    #[staticmethod]
    fn asc(name: String) -> Self {
        Self(S::Asc(name))
    }
    /// Largest integer first, using the maximum per document.
    #[staticmethod]
    fn desc(name: String) -> Self {
        Self(S::Desc(name))
    }
}

/// A page cursor. Reuse score cursors only on the same root.
#[pyclass(frozen, eq, from_py_object, module = "covalence.search")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
#[derive(Clone, PartialEq)]
struct Position(search::Position);
#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Position {
    #[new]
    fn new(keys: Vec<Bound<'_, PyAny>>, id: &[u8]) -> PyResult<Self> {
        let keys = keys
            .into_iter()
            .map(|v| {
                if v.is_instance_of::<PyFloat>() {
                    v.extract().map(Key::Score)
                } else {
                    v.extract().map(Key::Int)
                }
            })
            .collect::<PyResult<_>>()?;
        Ok(Self(search::Position {
            keys,
            id: id_of(id)?,
        }))
    }
    /// The document ID as bytes.
    #[getter]
    fn id<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, self.0.id.as_bytes())
    }
    /// Scores are floats and integer keys are ints or None, in sort order.
    #[getter]
    fn keys(&self, py: Python<'_>) -> PyResult<Vec<Py<PyAny>>> {
        self.0
            .keys
            .iter()
            .map(|key| match key {
                Key::Int(n) => n.into_py_any(py),
                Key::Score(n) => n.into_py_any(py),
                _ => Err(fail("unsupported sort key")),
            })
            .collect()
    }
}

/// A matching document's position and payload.
#[pyclass(frozen, eq, module = "covalence.search")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
#[derive(PartialEq)]
struct Hit(search::Hit);
#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Hit {
    /// Sort keys and ID for the next page.
    #[getter]
    fn position(&self) -> Position {
        Position(self.0.position.clone())
    }
    /// The bytes supplied by the writer.
    #[getter]
    fn payload<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, &self.0.payload)
    }
}

/// Merge similarly sized segments or reclaim deleted documents.
#[pyclass(frozen, from_py_object, module = "covalence.search")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
#[derive(Clone)]
struct Policy(search::Policy);
#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Policy {
    #[new]
    #[pyo3(signature=(
        *,
        fanout=search::Policy::default().fanout,
        floor_bytes=search::Policy::default().floor_bytes,
        max_bytes=search::Policy::default().max_bytes,
        max_deleted_percent=search::Policy::default().max_deleted_percent,
    ))]
    fn new(
        fanout: usize,
        floor_bytes: u64,
        max_bytes: u64,
        max_deleted_percent: u32,
    ) -> PyResult<Self> {
        let policy = search::Policy {
            fanout,
            floor_bytes,
            max_bytes,
            max_deleted_percent,
        };
        policy.check().map_err(raise)?;
        Ok(Self(policy))
    }
}

/// How a store writes and reads segments. Settings never change answers.
///
/// An index can change them at any time. compression_level (1 to 22) and
/// block_bytes change the bytes of new segments. writer_bytes sizes the table of
/// words while writing, and cached_blocks is how many decompressed payload
/// blocks each open segment keeps.
#[pyclass(frozen, from_py_object, module = "covalence.search")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
#[derive(Clone)]
struct Engine(search::DefaultEngine);
#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Engine {
    #[new]
    #[pyo3(signature=(
        *,
        writer_bytes=search::DefaultEngine::default().writer_bytes,
        compression_level=search::DefaultEngine::default().compression_level,
        block_bytes=search::DefaultEngine::default().block_bytes,
        cached_blocks=search::DefaultEngine::default().cached_blocks,
    ))]
    fn new(
        writer_bytes: usize,
        compression_level: i32,
        block_bytes: usize,
        cached_blocks: usize,
    ) -> PyResult<Self> {
        let engine = search::DefaultEngine {
            writer_bytes,
            compression_level,
            block_bytes,
            cached_blocks,
        };
        engine.check().map_err(raise)?;
        Ok(Self(engine))
    }
}

/// A completed merge to apply at the same or a later root.
#[pyclass(frozen, module = "covalence.search")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct Merge(search::Merge);

/// One immutable root, open for searches without store I/O.
#[pyclass(frozen, module = "covalence.search")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct Snapshot(search::Snapshot);
#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl Snapshot {
    /// Return up to limit live hits after the optional position. An empty order sorts by ID.
    #[pyo3(signature=(query,*,order,limit,after=None))]
    fn search(
        &self,
        py: Python<'_>,
        query: &Query,
        order: Vec<Sort>,
        limit: usize,
        after: Option<&Position>,
    ) -> PyResult<Vec<Hit>> {
        let sorts: Vec<_> = order.into_iter().map(|s| s.0).collect();
        py.detach(|| self.0.search(&query.0, &sorts, limit, after.map(|p| &p.0)))
            .map(|hits| hits.into_iter().map(Hit).collect())
            .map_err(raise)
    }
}

/// Search indexes on a CAS. The caller publishes and retains roots.
///
/// Calls block and release the GIL. Open only roots from trusted writers.
#[pyclass(frozen, module = "covalence.search")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct SegmentStore(search::SegmentStore);
#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl SegmentStore {
    #[new]
    #[pyo3(signature=(cas,*,cache_bytes=256 << 20,engine=None))]
    fn new(cas: &PyCas, cache_bytes: usize, engine: Option<Engine>) -> Self {
        let engine = engine.map(|e| e.0).unwrap_or_default();
        Self(search::SegmentStore::with_engine(
            cas.inner.clone(),
            cache_bytes,
            engine,
        ))
    }
    /// Create an empty index with these text field names.
    fn create(&self, py: Python<'_>, text: Vec<String>) -> PyResult<PyCid> {
        py.detach(|| self.0.create(search::Schema::new(text)?))
            .map(cid)
            .map_err(raise)
    }
    /// Delete matches, then add or replace documents in one new root.
    #[pyo3(signature=(root,*,add=Vec::new(),delete=Vec::new()))]
    fn append(
        &self,
        py: Python<'_>,
        root: &PyCid,
        add: Vec<Document>,
        delete: Vec<Query>,
    ) -> PyResult<PyCid> {
        let r = root_of(root)?;
        py.detach(|| {
            self.0.append(
                r,
                &search::Batch {
                    add: add.into_iter().map(|d| d.0).collect(),
                    delete: delete.into_iter().map(|q| q.0).collect(),
                },
            )
        })
        .map(cid)
        .map_err(raise)
    }
    /// Merge once, returning a new root or None if no merge is needed.
    #[pyo3(signature=(root,policy=None))]
    fn compact(
        &self,
        py: Python<'_>,
        root: &PyCid,
        policy: Option<Policy>,
    ) -> PyResult<Option<PyCid>> {
        let r = root_of(root)?;
        py.detach(|| self.0.compact(r, &policy.map(|p| p.0).unwrap_or_default()))
            .map(|r| r.map(cid))
            .map_err(raise)
    }
    /// Write a merged segment without publishing it, or return None if not needed.
    #[pyo3(signature=(root,policy=None))]
    fn merge(
        &self,
        py: Python<'_>,
        root: &PyCid,
        policy: Option<Policy>,
    ) -> PyResult<Option<Merge>> {
        let r = root_of(root)?;
        py.detach(|| self.0.merge(r, &policy.map(|p| p.0).unwrap_or_default()))
            .map(|m| m.map(Merge))
            .map_err(raise)
    }
    /// Carry later deletes across a merge. Return None if an input is gone.
    fn apply(&self, py: Python<'_>, root: &PyCid, merge: &Merge) -> PyResult<Option<PyCid>> {
        let r = root_of(root)?;
        py.detach(|| self.0.apply(r, &merge.0))
            .map(|r| r.map(cid))
            .map_err(raise)
    }
    /// Open an immutable snapshot for searching.
    fn open(&self, py: Python<'_>, root: &PyCid) -> PyResult<Snapshot> {
        let r = root_of(root)?;
        py.detach(|| self.0.open(r)).map(Snapshot).map_err(raise)
    }
    /// List all blocks needed by this root, including its manifest.
    fn blocks<'py>(&self, py: Python<'py>, root: &PyCid) -> PyResult<Bound<'py, PyFrozenSet>> {
        let r = root_of(root)?;
        let blocks = py.detach(|| self.0.blocks(r)).map_err(raise)?;
        PyFrozenSet::new(py, blocks.into_iter().map(|c| PyCid { inner: c.into() }))
    }
}

pub(super) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<SegmentStore>()?;
    m.add_class::<Document>()?;
    m.add_class::<Query>()?;
    m.add_class::<Sort>()?;
    m.add_class::<Position>()?;
    m.add_class::<Hit>()?;
    m.add_class::<Merge>()?;
    m.add("SearchEngine", m.py().get_type::<Engine>())?;
    m.add("SearchPolicy", m.py().get_type::<Policy>())?;
    m.add("SearchSnapshot", m.py().get_type::<Snapshot>())
}
