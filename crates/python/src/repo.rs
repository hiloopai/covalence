//! Bind repositories of records and their AT Protocol names.

use covalence_cas_client::record;
use covalence_cas_repo::{
    self as repo, AtUri, Datetime, Did, Error, Nsid, RecordKey, RecordPath, SpaceRef, SpaceUri, Tid,
};
use covalence_lib_python::pyo3::{
    IntoPyObjectExt, create_exception, prelude::*, pybacked::PyBackedBytes, types::PyBytes,
};

use crate::{
    PyCas, PyCid, PyValue,
    errors::{self, Class, raise, raise_as},
    fail, maps,
    refs::{self, NativeRefs},
};

create_exception!(
    covalence.repo,
    RepoConflictError,
    errors::Error,
    "A record or the repository was not in the state that the write expects. Nothing changed.\n\ncollection and rkey name the record, or are None if the repository was at another\ncommit. current is the Cid that the write found there, or None if there was none."
);

fn failed(error: Error) -> PyErr {
    match error {
        Error::Conflict {
            ref path,
            ref current,
        } => {
            let raised = RepoConflictError::new_err(error.to_string());
            let (collection, rkey) = path.as_ref().map_or((None, None), |path| {
                (Some(path.collection.as_str()), Some(path.rkey.as_str()))
            });
            let set = Python::attach(|py| {
                let raised = raised.value(py);
                raised.setattr("collection", collection)?;
                raised.setattr("rkey", rkey)?;
                raised.setattr("current", current.map(PyCid::from).into_bound_py_any(py)?)
            });
            set.err().unwrap_or(raised)
        }
        Error::Block { source } => match source {
            record::Error::Store { source } => raise(source),
            record::Error::Missing { .. } => raise_as(Class::Store, source),
            _ => raise_as(Class::Integrity, source),
        },
        Error::Map { source } => maps::error(source),
        Error::Ref { source } => refs::failed(source),
        Error::Store { source } => raise(source),
        Error::Foreign { .. } | Error::Malformed { .. } => raise_as(Class::Integrity, error),
        _ => fail(error),
    }
}

fn path(collection: &str, rkey: &str) -> PyResult<RecordPath> {
    Ok(RecordPath::new(
        collection.parse().map_err(fail)?,
        rkey.parse().map_err(fail)?,
    ))
}

/// Return text if it has a Lexicon string format, else raise ValueError.
///
/// format is one of "at-uri", "datetime", "did", "nsid", "record-key",
/// "space-ref" or "tid". An "at-uri" can also be one of the at:space/ names of
/// permissioned data. In a Pydantic model, bind the format with
/// functools.partial and use the result as an AfterValidator.
///
/// >>> from covalence.repo import check_format
/// >>> check_format('nsid', 'com.example.note')
/// 'com.example.note'
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn check_format(format: &str, text: &str) -> PyResult<String> {
    match format {
        "at-uri" if text.parse::<SpaceUri>().is_ok() || text.parse::<SpaceRef>().is_ok() => {}
        "at-uri" => drop(text.parse::<AtUri>().map_err(fail)?),
        "datetime" => drop(text.parse::<Datetime>().map_err(fail)?),
        "did" => drop(text.parse::<Did>().map_err(fail)?),
        "nsid" => drop(text.parse::<Nsid>().map_err(fail)?),
        "record-key" => drop(text.parse::<RecordKey>().map_err(fail)?),
        "space-ref" => drop(text.parse::<SpaceRef>().map_err(fail)?),
        "tid" => drop(text.parse::<Tid>().map_err(fail)?),
        _ => return Err(fail(format!("unknown string format {format:?}"))),
    }
    Ok(text.into())
}

/// Return a new TID from the clock, which sorts after another TID.
///
/// A TID is a 13-character timestamp, usual as a record key or a revision. If
/// the clock is behind after, the result is one microsecond later than after.
///
/// >>> from covalence.repo import next_tid
/// >>> first = next_tid()
/// >>> next_tid(first) > first
/// True
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3", signature = (after=None))]
fn next_tid(after: Option<&str>) -> PyResult<String> {
    let after = after.map(str::parse).transpose().map_err(fail)?;
    Ok(repo::next_tid(after.as_ref()).map_err(failed)?.into_inner())
}

/// Return the collection/rkey/cid element used in a repository set hash.
#[pyfunction]
#[pyo3(crate = "covalence_lib_python::pyo3")]
fn record_element(collection: &str, rkey: &str, cid: &PyCid) -> PyResult<String> {
    Ok(path(collection, rkey)?.element(&cid.dasl()?))
}

/// A digest of a set of strings that can add or remove one without the others.
///
/// This is the set hash of AT Protocol permissioned data, with the same states
/// and digests. A hash never changes: add and remove return a new one.
///
/// - state is the 2048 bytes of an earlier hash, or None for the empty set.
/// - Hashes are equal when their states are, whatever the order of changes.
/// - Adding a string twice differs from adding it once. Removing one that was
///   never added is not detected.
///
/// >>> from covalence.repo import LtHash
/// >>> LtHash().add('a').add('b').remove('a') == LtHash().add('b')
/// True
#[pyclass(
    frozen,
    eq,
    skip_from_py_object,
    name = "LtHash",
    module = "covalence.repo"
)]
#[pyo3(crate = "covalence_lib_python::pyo3")]
#[derive(Clone, PartialEq, Eq)]
struct PyLtHash(repo::LtHash);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyLtHash {
    #[new]
    #[pyo3(signature = (state=None))]
    fn new(state: Option<PyBackedBytes>) -> PyResult<Self> {
        state
            .map_or_else(
                || Ok(repo::LtHash::default()),
                |state| repo::LtHash::from_state(&state),
            )
            .map(Self)
            .map_err(fail)
    }

    /// Rebuild a repository hash from (collection, rkey, cid) triples in any order.
    ///
    /// A None cid marks a tombstone and contributes no element.
    /// Invalid names, invalid links and repeated paths raise ValueError.
    /// If supplied, the 32-byte expected_digest must match or IntegrityError
    /// is raised. This checks the links without fetching record bodies.
    #[staticmethod]
    #[pyo3(signature = (records, *, expected_digest=None))]
    fn from_records(
        py: Python<'_>,
        records: &Bound<'_, PyAny>,
        expected_digest: Option<PyBackedBytes>,
    ) -> PyResult<Self> {
        let records = records
            .try_iter()?
            .map(|item| {
                let item = item?;
                let (collection, rkey, cid): (&str, &str, Option<PyRef<'_, PyCid>>) =
                    item.extract()?;
                Ok((path(collection, rkey)?, cid.map(|c| c.dasl()).transpose()?))
            })
            .collect::<PyResult<Vec<_>>>()?;
        let state = py
            .detach(|| repo::LtHash::from_records(records))
            .map_err(failed)?;
        if expected_digest.is_some_and(|digest| *digest != state.digest()) {
            return Err(raise_as(
                Class::Integrity,
                "records do not match the expected digest",
            ));
        }
        Ok(Self(state))
    }

    /// Return the hash after applying all operations without checking prior membership.
    fn apply(&self, py: Python<'_>, ops: Vec<PyRef<'_, PyRepoOp>>) -> Self {
        let ops: Vec<_> = ops.iter().map(|op| &op.0).collect();
        py.detach(|| {
            let mut state = self.0.clone();
            for op in ops {
                op.apply_to(&mut state);
            }
            Self(state)
        })
    }

    /// Return the hash of this set with one more element.
    fn add(&self, element: &str) -> Self {
        let mut hash = self.0.clone();
        hash.add(element);
        Self(hash)
    }

    /// Return the hash of this set without an element that was added.
    fn remove(&self, element: &str) -> Self {
        let mut hash = self.0.clone();
        hash.remove(element);
        Self(hash)
    }

    /// The 2048 bytes to store, from which a new LtHash resumes.
    #[getter]
    fn state<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, &self.0.state())
    }

    /// The SHA-256 of the state: the data of an AT Protocol space commit.
    #[getter]
    fn digest<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, &self.0.digest())
    }

    fn __repr__(&self) -> String {
        format!("{:?}", self.0)
    }
}

/// A change to make to one record with Repo.apply.
///
/// Make one with create, put or delete. value is anything that Value takes: a
/// dict whose "$type" is the collection, of at most 1 MiB when encoded.
#[pyclass(frozen, skip_from_py_object, name = "Write", module = "covalence.repo")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
#[derive(Clone)]
struct PyWrite(repo::Write);

impl PyWrite {
    fn swap(write: repo::Write, swap: Option<&PyCid>) -> PyResult<Self> {
        Ok(Self(match swap {
            Some(cid) => write.swap(repo::Swap::Is(cid.dasl()?)),
            None => write,
        }))
    }
}

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyWrite {
    /// Store a record where there is none.
    #[staticmethod]
    fn create(collection: &str, rkey: &str, value: &Bound<'_, PyAny>) -> PyResult<Self> {
        let value = PyValue::new(value)?.inner;
        Ok(Self(repo::Write::create(path(collection, rkey)?, value)))
    }

    /// Store a record, or replace the one that is there.
    ///
    /// With swap, the record must be there with that Cid.
    #[staticmethod]
    #[pyo3(signature = (collection, rkey, value, *, swap=None))]
    fn put(
        collection: &str,
        rkey: &str,
        value: &Bound<'_, PyAny>,
        swap: Option<&PyCid>,
    ) -> PyResult<Self> {
        let value = PyValue::new(value)?.inner;
        Self::swap(repo::Write::put(path(collection, rkey)?, value), swap)
    }

    /// Delete a record, if there is one.
    ///
    /// With swap, the record must be there with that Cid.
    #[staticmethod]
    #[pyo3(signature = (collection, rkey, *, swap=None))]
    fn delete(collection: &str, rkey: &str, swap: Option<&PyCid>) -> PyResult<Self> {
        Self::swap(repo::Write::delete(path(collection, rkey)?), swap)
    }
}

/// A change to one record between two states of a repository.
///
/// It has the fields of an AT Protocol space repoOp. The new content is not
/// included, only its Cid.
#[pyclass(
    frozen,
    eq,
    skip_from_py_object,
    name = "RepoOp",
    module = "covalence.repo"
)]
#[pyo3(crate = "covalence_lib_python::pyo3")]
#[derive(Clone, PartialEq)]
struct PyRepoOp(repo::RepoOp);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyRepoOp {
    #[new]
    #[pyo3(signature = (collection, rkey, *, cid=None, prev=None))]
    fn new(
        collection: &str,
        rkey: &str,
        cid: Option<&PyCid>,
        prev: Option<&PyCid>,
    ) -> PyResult<Self> {
        if cid.is_none() && prev.is_none() {
            return Err(fail("expected cid, prev or both"));
        }
        Ok(Self(repo::RepoOp {
            path: path(collection, rkey)?,
            cid: cid.map(PyCid::dasl).transpose()?,
            prev: prev.map(PyCid::dasl).transpose()?,
        }))
    }

    /// Return a new hash with prev removed and cid added, without checking membership.
    fn apply_to(&self, state: &PyLtHash) -> PyLtHash {
        let mut next = state.clone();
        self.0.apply_to(&mut next.0);
        next
    }

    /// The record's collection.
    #[getter]
    fn collection(&self) -> &str {
        self.0.path.collection.as_str()
    }

    /// The record's key in the collection.
    #[getter]
    fn rkey(&self) -> &str {
        self.0.path.rkey.as_str()
    }

    /// The record's Cid after the change, or None if it was deleted.
    #[getter]
    fn cid(&self) -> Option<PyCid> {
        self.0.cid.map(PyCid::from)
    }

    /// The record's Cid before the change, or None if it was created.
    #[getter]
    fn prev(&self) -> Option<PyCid> {
        self.0.prev.map(PyCid::from)
    }

    fn __repr__(&self) -> String {
        let cid = |cid: Option<PyCid>| cid.map_or("None".into(), |cid| cid.__repr__());
        let (path, new, old) = (&self.0.path, cid(self.cid()), cid(self.prev()));
        format!("RepoOp('{path}', cid={new}, prev={old})")
    }
}

/// The records of a repository at one commit. It never changes.
///
/// Reads check each block against its Cid. A block that is missing, such as
/// one that was erased, raises StoreError.
///
/// ProllyMap(cas, snapshot.records) reads the same records one at a time. Its
/// keys are the UTF-8 text of collection/rkey, and its values are links.
#[pyclass(frozen, name = "Snapshot", module = "covalence.repo")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct PySnapshot(repo::Snapshot);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PySnapshot {
    /// Read the commit named by a Cid.
    #[staticmethod]
    fn open(py: Python<'_>, cas: &PyCas, cid: &PyCid) -> PyResult<Self> {
        let cid = cid.dasl()?;
        py.detach(|| repo::Snapshot::open(cas.inner.clone(), cid))
            .map(Self)
            .map_err(failed)
    }

    /// The commit's Cid, which names this state and all its records.
    #[getter]
    fn cid(&self) -> PyCid {
        self.0.cid().into()
    }

    /// The space the records are in.
    #[getter]
    fn space(&self) -> String {
        self.0.commit().space.to_string()
    }

    /// The DID whose repository this is.
    #[getter]
    fn repo(&self) -> &str {
        self.0.commit().repo.as_str()
    }

    /// The TID of this state, which sorts after those of earlier commits.
    #[getter]
    fn rev(&self) -> &str {
        self.0.commit().rev.as_str()
    }

    /// The hash of the set of collection/rkey/cid of every record.
    #[getter]
    fn state(&self) -> PyLtHash {
        PyLtHash(self.0.commit().state.clone())
    }

    /// The root of the ProllyMap of the records.
    #[getter]
    fn records(&self) -> PyCid {
        self.0.commit().records.link().into()
    }

    /// Return the Cid of a record, or None if there is none.
    fn get(&self, py: Python<'_>, collection: &str, rkey: &str) -> PyResult<Option<PyCid>> {
        let path = path(collection, rkey)?;
        let cid = py.detach(|| self.0.get(&path)).map_err(failed)?;
        Ok(cid.map(PyCid::from))
    }

    /// Return the content of a record, or None if there is none.
    fn read(&self, py: Python<'_>, collection: &str, rkey: &str) -> PyResult<Option<PyValue>> {
        let path = path(collection, rkey)?;
        let value = py.detach(|| self.0.read(&path)).map_err(failed)?;
        Ok(value.map(|inner| PyValue { inner }))
    }

    /// Return the collection, key and Cid of every record, in byte order.
    ///
    /// With collection, return only the records in it.
    #[pyo3(signature = (collection=None))]
    fn list(
        &self,
        py: Python<'_>,
        collection: Option<&str>,
    ) -> PyResult<Vec<(String, String, PyCid)>> {
        let collection = collection.map(str::parse).transpose().map_err(fail)?;
        let records = py.detach(|| {
            let records = self.0.list(collection.as_ref())?;
            records.collect::<Result<Vec<_>, _>>()
        });
        let records = records.map_err(failed)?.into_iter();
        Ok(records
            .map(|(path, cid)| {
                let RecordPath { collection, rkey } = path;
                (collection.into_inner(), rkey.into_inner(), cid.into())
            })
            .collect())
    }

    /// Return what changed from an older state to this one, in byte order.
    ///
    /// This reads only the parts that differ. A record that changed and changed
    /// back is not included. A state of another repository raises
    /// IntegrityError.
    fn ops_since(&self, py: Python<'_>, older: &Self) -> PyResult<Vec<PyRepoOp>> {
        let ops = py.detach(|| self.0.ops_since(&older.0)).map_err(failed)?;
        Ok(ops.into_iter().map(PyRepoOp).collect())
    }

    /// Check the whole record map, and that state is the hash of its records.
    ///
    /// Otherwise raise IntegrityError. This does not read the records.
    fn verify(&self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| self.0.verify()).map_err(failed)
    }

    fn __repr__(&self) -> String {
        let commit = self.0.commit();
        format!(
            "Snapshot('{}', '{}', '{}')",
            commit.space, commit.repo, commit.rev
        )
    }
}

/// One author's records in a space: a named, mutable set of small documents.
///
/// - cas holds the blocks. refs holds the current commit under name. Give each
///   repository a name of its own, of at most 256 bytes of UTF-8.
/// - space is the at:space/ name of the space, and repo the author's DID.
/// - Making a Repo reads nothing. The repository exists from its first write.
///
/// Calls block and release the GIL. Threads can share a Repo. After StoreError
/// a write may have been applied. Read head again before you decide what to do.
///
/// >>> from covalence import Cas
/// >>> from covalence.refs import MemoryRefs
/// >>> from covalence.repo import Repo, Write
/// >>> repo = Repo(Cas.memory(), MemoryRefs(), 'amy', repo='did:plc:amy',
/// ...     space='at:space/did:plc:org/com.example.group/default')
/// >>> note = {'$type': 'com.example.note', 'text': 'hello'}
/// >>> state, ops = repo.apply([Write.create('com.example.note', '1', note)])
/// >>> state.read('com.example.note', '1').to_native() == note
/// True
#[pyclass(frozen, name = "Repo", module = "covalence.repo")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct PyRepo(repo::Repo);

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyRepo {
    #[new]
    #[pyo3(signature = (cas, refs, name, *, space, repo))]
    fn new(cas: &PyCas, refs: &NativeRefs, name: &str, space: &str, repo: &str) -> PyResult<Self> {
        let (space, repo) = (space.parse().map_err(fail)?, repo.parse().map_err(fail)?);
        let (cas, refs) = (cas.inner.clone(), refs.0.clone());
        Ok(Self(repo::Repo::new(cas, refs, name, space, repo)))
    }

    /// Return the current state, or None before the first write.
    ///
    /// If name is another repository's, raise IntegrityError.
    fn head(&self, py: Python<'_>) -> PyResult<Option<PySnapshot>> {
        let head = py.detach(|| self.0.head()).map_err(failed)?;
        Ok(head.map(PySnapshot))
    }

    /// Make all writes in one commit, or none of them.
    ///
    /// Return the new state, and what this call changed. If the records already
    /// were as written, there are no changes and no new commit.
    ///
    /// - A write that does not find what it expects raises RepoConflictError.
    ///   So does the call if swap_commit is given and is not the current commit.
    /// - Writers of different records do not conflict. A call that another
    ///   writer overtakes checks its writes again and retries. After 16 lost
    ///   races it raises covalence.refs.RefConflictError and changes nothing.
    /// - An invalid record, or two writes to one record, raises ValueError.
    #[pyo3(signature = (writes, *, swap_commit=None))]
    fn apply(
        &self,
        py: Python<'_>,
        writes: Vec<PyRef<'_, PyWrite>>,
        swap_commit: Option<&PyCid>,
    ) -> PyResult<(PySnapshot, Vec<PyRepoOp>)> {
        let writes: Vec<_> = writes.iter().map(|write| write.0.clone()).collect();
        let swap_commit = swap_commit.map(PyCid::dasl).transpose()?;
        let applied = py
            .detach(|| self.0.apply(writes, swap_commit))
            .map_err(failed)?;
        let ops = applied.ops.into_iter().map(PyRepoOp).collect();
        Ok((PySnapshot(applied.snapshot), ops))
    }
}

pub(super) fn add(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let conflict = m.py().get_type::<RepoConflictError>();
    for field in ["collection", "rkey", "current"] {
        conflict.setattr(field, m.py().None())?;
    }
    m.add("RepoConflictError", conflict)?;
    m.add_function(wrap_pyfunction!(check_format, m)?)?;
    m.add_function(wrap_pyfunction!(next_tid, m)?)?;
    let element = wrap_pyfunction!(record_element, m)?;
    element.setattr("__module__", "covalence.repo")?;
    m.add_function(element)?;
    m.add_class::<PyLtHash>()?;
    m.add_class::<PyRepo>()?;
    m.add_class::<PyRepoOp>()?;
    m.add_class::<PySnapshot>()?;
    m.add_class::<PyWrite>()
}
