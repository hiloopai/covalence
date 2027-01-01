use std::{collections::HashSet, ops::Bound, sync::Arc};

use covalence_cas_client::{
    get_drisl,
    record::{self, Record, Reference},
};
use covalence_cas_prolly::{Map, prefix_end};
use covalence_cas_trait::Cas;
use covalence_lib_dasl::{DecodeProfile, Value};
use covalence_lib_serde::{Deserialize, Serialize};
use proto_blue_syntax::{Did, Nsid, Tid};

use crate::{Error, Link, LtHash, RecordPath, SpaceRef};

/// One state of a repository: the block that its name points at.
///
/// An AT Protocol space commit (`com.atproto.space.defs#commit`) has the same
/// `space`, `repo` and `rev`. Its `data` is the digest of [`Commit::state`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    crate = "covalence_lib_serde::serde",
    tag = "$type",
    rename = "vc.cov.repo.commit"
)]
pub struct Commit {
    /// The space the records are in.
    pub space: SpaceRef,
    /// The DID whose repository this is.
    pub repo: Did,
    /// The revision, which sorts after those of earlier commits.
    pub rev: Tid,
    /// The root of the Prolly map from each [`RecordPath`] to its record's CID.
    pub records: Reference<Map>,
    /// The hash of the set of every record's [element](RecordPath::element).
    pub state: LtHash,
}

impl Record for Commit {
    type Ref = Reference<Self>;
    const NAME: &'static str = "commit";
}

/// A change to one record between two states of a repository.
///
/// It has the fields of an AT Protocol space `repoOp`: a create has no `prev`,
/// and a delete has no `cid`. The new content is not included, only its CID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoOp {
    /// The record that changed.
    pub path: RecordPath,
    /// The record's CID after the change, or `None` if it was deleted.
    pub cid: Option<Link>,
    /// The record's CID before the change, or `None` if it was created.
    pub prev: Option<Link>,
}

impl RepoOp {
    /// Make the same change to the hash of a repository's records.
    ///
    /// A reader that follows operations ends with the digest of the commit
    /// that it reached, or has missed one.
    pub fn apply_to(&self, state: &mut LtHash) {
        if let Some(prev) = &self.prev {
            state.remove(&self.path.element(prev));
        }
        if let Some(cid) = &self.cid {
            state.add(&self.path.element(cid));
        }
    }
}

impl LtHash {
    /// Rebuild the set hash from a snapshot of record paths and links in any order.
    ///
    /// A link adds a live record. A tombstone (`None`) adds no element.
    /// Reject repeated paths with [`Error::Duplicate`]. This checks no record
    /// bodies and needs no store. Compare [`Self::digest`] with the trusted digest.
    pub fn from_records(
        records: impl IntoIterator<Item = (RecordPath, impl Into<Option<Link>>)>,
    ) -> Result<Self, Error> {
        let mut paths = HashSet::new();
        let mut state = Self::default();
        for (path, cid) in records {
            if let Some(link) = cid.into() {
                state.add(&path.element(&link));
            }
            if let Some(path) = paths.replace(path) {
                return Err(Error::Duplicate { path });
            }
        }
        Ok(state)
    }
}

/// The records of a repository at one commit. It never changes.
///
/// Reads check each block against its CID, and need only the blocks on the
/// way to what they return.
#[derive(Clone, Debug)]
pub struct Snapshot {
    cid: Link,
    commit: Commit,
    records: Map,
    cas: Shared,
}

/// A store without a `Debug` form of its own.
#[derive(Clone)]
struct Shared(Arc<dyn Cas>);

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Cas")
    }
}

impl Snapshot {
    /// Read the commit `cid` from `cas`.
    pub fn open(cas: Arc<dyn Cas>, cid: Link) -> Result<Self, Error> {
        let commit = Commit::load(&cas, cid.try_into()?)?;
        Ok(Self::new(cas, cid, commit))
    }

    pub(crate) fn new(cas: Arc<dyn Cas>, cid: Link, commit: Commit) -> Self {
        let records = Map::open(cas.clone(), commit.records.link());
        Self {
            cid,
            commit,
            records,
            cas: Shared(cas),
        }
    }

    /// The commit's CID, which names this state and all its records.
    pub fn cid(&self) -> Link {
        self.cid
    }

    /// The commit.
    pub fn commit(&self) -> &Commit {
        &self.commit
    }

    pub(crate) fn map(&self) -> &Map {
        &self.records
    }

    /// The CID of the record at `path`, or `None` if there is none.
    pub fn get(&self, path: &RecordPath) -> Result<Option<Link>, Error> {
        let value = self.records.get(path.to_string().as_bytes())?;
        value.map(|value| self.link(&value)).transpose()
    }

    /// The content of the record at `path`, or `None` if there is none.
    ///
    /// Fails with [`record::Error::Missing`] if the record is listed but its
    /// block is gone, such as after an erase.
    pub fn read(&self, path: &RecordPath) -> Result<Option<Value>, Error> {
        let Some(cid) = self.get(path)? else {
            return Ok(None);
        };
        let value = get_drisl(&self.cas.0, cid.into(), DecodeProfile::Bdasl)?;
        let missing = || record::Error::Missing {
            field: "record",
            link: cid,
        };
        Ok(Some(value.ok_or_else(missing)?))
    }

    /// The records, or those of one collection, in byte order of their paths.
    pub fn list(
        &self,
        collection: Option<&Nsid>,
    ) -> Result<impl Iterator<Item = Result<(RecordPath, Link), Error>>, Error> {
        let prefix = collection.map_or_else(String::new, |nsid| format!("{nsid}/"));
        let end = prefix_end(prefix.as_bytes());
        let end = end.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
        let range = self
            .records
            .range((Bound::Included(prefix.as_bytes()), end))?;
        Ok(range.map(|entry| {
            let (key, value) = entry?;
            Ok((self.path(&key)?, self.link(&value)?))
        }))
    }

    /// What changed from `older` to this state, in byte order of the paths.
    ///
    /// This compares the two states and reads only the parts that differ. A
    /// record that changed and changed back is not included. `older` can also
    /// be the newer one, which gives the reverse.
    ///
    /// Fails with [`Error::Foreign`] if `older` is of another repository.
    pub fn ops_since(&self, older: &Self) -> Result<Vec<RepoOp>, Error> {
        older.require(&self.commit.space, &self.commit.repo)?;
        let changes = older.records.diff_iter(&self.records)?.map(|change| {
            let change = change?;
            let link = |value: Option<Value>| value.map(|value| self.link(&value)).transpose();
            Ok(RepoOp {
                path: self.path(&change.key)?,
                cid: link(change.new)?,
                prev: link(change.old)?,
            })
        });
        changes.collect()
    }

    /// Read every entry of the record map, and check the map's form and that
    /// [`Commit::state`] is the hash of its records.
    ///
    /// This does not read the records themselves.
    pub fn verify(&self) -> Result<(), Error> {
        self.records.verify()?;
        let mut state = LtHash::default();
        for entry in self.list(None)? {
            let (path, cid) = entry?;
            state.add(&path.element(&cid));
        }
        if state == self.commit.state {
            Ok(())
        } else {
            Err(self.malformed("the records do not have the commit's digest"))
        }
    }

    /// Check that this is a state of `repo` in `space`.
    pub(crate) fn require(&self, space: &SpaceRef, repo: &Did) -> Result<(), Error> {
        if (&self.commit.space, &self.commit.repo) == (space, repo) {
            Ok(())
        } else {
            Err(Error::Foreign { commit: self.cid })
        }
    }

    fn path(&self, key: &[u8]) -> Result<RecordPath, Error> {
        str::from_utf8(key)
            .ok()
            .and_then(|key| key.parse().ok())
            .ok_or_else(|| self.malformed("a key is not a record path"))
    }

    fn link(&self, value: &Value) -> Result<Link, Error> {
        match value {
            Value::Link(cid) => Ok(*cid),
            _ => Err(self.malformed("an entry is not a link")),
        }
    }

    fn malformed(&self, reason: &'static str) -> Error {
        Error::Malformed {
            commit: self.cid,
            reason,
        }
    }
}
