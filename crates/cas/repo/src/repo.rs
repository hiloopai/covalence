use std::{fmt, sync::Arc, thread, time::Duration};

use covalence_cas_client::{put_many_verified, put_verified, record::Record};
use covalence_cas_prolly::{Edit, Map};
use covalence_cas_refs::Refs;
use covalence_cas_trait::Cas;
use covalence_lib_cid::{Codec, HashFn};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use proto_blue_syntax::Did;

use crate::{Commit, Error, Link, LtHash, RecordPath, RepoOp, Snapshot, SpaceRef, next_tid};

/// The largest encoded record: 1 MiB, as in AT Protocol.
pub const MAX_RECORD_BYTES: usize = 1 << 20;

/// How often a write is tried when other writers move the repository first.
const ATTEMPTS: u32 = 16;

/// What a [`Write`] expects to find.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Swap {
    /// Any state.
    #[default]
    Any,
    /// No record.
    Absent,
    /// The record with this CID.
    Is(Link),
}

/// A change to make to one record with [`Repo::apply`].
#[derive(Clone, Debug, PartialEq)]
pub struct Write {
    /// The record to change.
    pub path: RecordPath,
    /// The record's new content, or `None` to delete it.
    pub value: Option<Value>,
    /// What the write expects to find, else [`Error::Conflict`].
    pub swap: Swap,
}

impl Write {
    /// Store a record where there is none.
    pub fn create(path: RecordPath, value: Value) -> Self {
        Self::put(path, value).swap(Swap::Absent)
    }

    /// Store a record, or replace the one that is there.
    pub fn put(path: RecordPath, value: Value) -> Self {
        Self {
            path,
            value: Some(value),
            swap: Swap::Any,
        }
    }

    /// Delete a record, if there is one.
    pub fn delete(path: RecordPath) -> Self {
        Self {
            path,
            value: None,
            swap: Swap::Any,
        }
    }

    /// This write, if it finds `swap`.
    pub fn swap(mut self, swap: Swap) -> Self {
        self.swap = swap;
        self
    }
}

/// The result of [`Repo::apply`].
#[derive(Clone, Debug)]
pub struct Applied {
    /// The state that has the writes.
    pub snapshot: Snapshot,
    /// What this call changed, in byte order of the paths. Empty if the
    /// records already were as written, and then there is no new commit.
    pub ops: Vec<RepoOp>,
}

/// One author's records in a space: a named, mutable set of small documents.
///
/// The [crate] page has an example. Clones share the stores.
#[derive(Clone)]
pub struct Repo {
    cas: Arc<dyn Cas>,
    refs: Arc<dyn Refs>,
    name: String,
    space: SpaceRef,
    repo: Did,
}

impl fmt::Debug for Repo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Repo")
            .field("name", &self.name)
            .field("space", &self.space)
            .field("repo", &self.repo)
            .finish_non_exhaustive()
    }
}

/// A checked write and the block it stores.
struct Planned {
    path: RecordPath,
    key: String,
    block: Option<(Link, Bytes)>,
    swap: Swap,
}

impl Repo {
    /// The repository of `repo` in `space`, whose current commit is the ref
    /// `name`.
    ///
    /// Blocks go to `cas`. Give each repository a name of its own. This reads
    /// nothing, and the repository exists from its first write.
    pub fn new(
        cas: Arc<dyn Cas>,
        refs: Arc<dyn Refs>,
        name: impl Into<String>,
        space: SpaceRef,
        repo: Did,
    ) -> Self {
        Self {
            cas,
            refs,
            name: name.into(),
            space,
            repo,
        }
    }

    /// The current state, or `None` before the first write.
    ///
    /// Fails with [`Error::Foreign`] if the ref is another repository's.
    pub fn head(&self) -> Result<Option<Snapshot>, Error> {
        let head = self.refs.get(&self.name)?;
        head.map(|head| self.open(head.root)).transpose()
    }

    fn open(&self, commit: Link) -> Result<Snapshot, Error> {
        let snapshot = Snapshot::open(self.cas.clone(), commit)?;
        snapshot.require(&self.space, &self.repo)?;
        Ok(snapshot)
    }

    /// Make all of `writes` in one commit, or none of them.
    ///
    /// - A record is a map whose `$type` is its collection, of at most
    ///   [`MAX_RECORD_BYTES`]. Nothing else about it is checked.
    /// - With `swap_commit`, the repository must be at that commit. Without
    ///   it, writers of different records do not conflict: a call that another
    ///   writer overtakes reads the new state, checks each [`Swap`] again and
    ///   tries again.
    /// - Blocks are stored before the ref moves, so readers never see a commit
    ///   without its blocks. A call that fails can leave blocks that no commit
    ///   links.
    /// - After 16 lost races this gives up with a
    ///   [`Conflict`](covalence_cas_refs::Error::Conflict) of the ref. Nothing
    ///   changed.
    pub fn apply(
        &self,
        writes: impl IntoIterator<Item = Write>,
        swap_commit: Option<Link>,
    ) -> Result<Applied, Error> {
        let writes = plan(writes)?;
        let mut stored = false;
        let mut attempt = 0;
        loop {
            let head = self.refs.get(&self.name)?;
            let base = head.map(|head| self.open(head.root)).transpose()?;
            let current = base.as_ref().map(Snapshot::cid);
            if swap_commit.is_some() && swap_commit != current {
                return Err(Error::Conflict {
                    path: None,
                    current,
                });
            }
            let ops = ops(&writes, base.as_ref())?;
            let base = match base {
                Some(snapshot) if ops.is_empty() => return Ok(Applied { snapshot, ops }),
                base => base,
            };
            if !stored {
                let blocks = writes.iter().filter_map(|write| write.block.as_ref());
                let blocks = blocks.map(|(_, bytes)| bytes.clone()).collect();
                put_many_verified(&self.cas, blocks)?;
                stored = true;
            }
            let (cid, commit) = self.commit(base.as_ref(), &ops)?;
            let moved = match head {
                Some(head) => self.refs.compare_and_swap(&self.name, head.version, cid),
                None => self.refs.create(&self.name, cid),
            };
            match moved {
                Ok(_) => {
                    let snapshot = Snapshot::new(self.cas.clone(), cid, commit);
                    return Ok(Applied { snapshot, ops });
                }
                Err(covalence_cas_refs::Error::Conflict { .. }) if attempt + 1 < ATTEMPTS => {
                    let pause = covalence_lib_rand::random_range(0..5_u64 << attempt.min(6));
                    thread::sleep(Duration::from_millis(pause));
                    attempt += 1;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Store the commit that makes `ops` on `base`.
    fn commit(&self, base: Option<&Snapshot>, ops: &[RepoOp]) -> Result<(Link, Commit), Error> {
        let edits = ops.iter().map(|op| {
            let key = op.path.to_string().into();
            match op.cid {
                Some(cid) => Edit::Insert(key, Value::Link(cid)),
                None => Edit::Remove(key),
            }
        });
        let records = match base {
            Some(base) => base.map().apply(edits)?,
            None => Map::empty(self.cas.clone())?.apply(edits)?,
        };
        let mut state = base.map_or_else(LtHash::default, |base| base.commit().state.clone());
        ops.iter().for_each(|op| op.apply_to(&mut state));
        let commit = Commit {
            space: self.space.clone(),
            repo: self.repo.clone(),
            rev: next_tid(base.map(|base| &base.commit().rev))?,
            records: records.root().try_into()?,
            state,
        };
        let block = commit.encode()?;
        put_verified(&self.cas, block.into())?;
        Ok((commit.link()?.link(), commit))
    }
}

/// Check `writes` and encode their records, in byte order of the paths.
fn plan(writes: impl IntoIterator<Item = Write>) -> Result<Vec<Planned>, Error> {
    let mut planned = writes
        .into_iter()
        .map(|Write { path, value, swap }| {
            let block = value.map(|value| encode(&path, &value)).transpose()?;
            Ok(Planned {
                key: path.to_string(),
                path,
                block,
                swap,
            })
        })
        .collect::<Result<Vec<_>, Error>>()?;
    planned.sort_by(|a, b| a.key.cmp(&b.key));
    match planned.windows(2).find(|pair| pair[0].key == pair[1].key) {
        Some(pair) => Err(Error::Duplicate {
            path: pair[0].path.clone(),
        }),
        None => Ok(planned),
    }
}

fn encode(path: &RecordPath, value: &Value) -> Result<(Link, Bytes), Error> {
    let refuse = |reason: String| Error::Record {
        path: path.clone(),
        reason,
    };
    match value {
        Value::Map(fields) if matches!(fields.get("$type"), Some(Value::String(kind)) if kind == path.collection.as_str()) =>
            {}
        _ => return Err(refuse("its $type must be its collection".into())),
    }
    let bytes = value.encode().map_err(|error| refuse(error.to_string()))?;
    if bytes.len() > MAX_RECORD_BYTES {
        return Err(refuse(format!("{} bytes is too large", bytes.len())));
    }
    let cid = Link::of(Codec::Drisl, HashFn::Blake3, &bytes);
    Ok((cid, bytes.into()))
}

/// What `writes` change in `base`, after checking what each expects.
fn ops(writes: &[Planned], base: Option<&Snapshot>) -> Result<Vec<RepoOp>, Error> {
    let mut ops = Vec::new();
    for write in writes {
        let prev = base.map_or(Ok(None), |base| base.get(&write.path))?;
        let expected = match write.swap {
            Swap::Any => prev,
            Swap::Absent => None,
            Swap::Is(cid) => Some(cid),
        };
        if prev != expected {
            return Err(Error::Conflict {
                path: Some(write.path.clone()),
                current: prev,
            });
        }
        let cid = write.block.as_ref().map(|(cid, _)| *cid);
        if cid != prev {
            ops.push(RepoOp {
                path: write.path.clone(),
                cid,
                prev,
            });
        }
    }
    Ok(ops)
}
