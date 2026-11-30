//! Deltas: how one tree becomes another.

use std::{collections::BTreeMap, sync::Arc};

use covalence_cas_prolly::{self as prolly, Map};
use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Cid, Codec, Format, HashFn};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::ensure;

use crate::{
    BasisMismatchSnafu, Entry, Error, InodeTimes, MalformedChangeSnafu, MalformedSnafu, Path,
    Profile, ProfileMismatchSnafu, ResultMismatchSnafu, TooManyEditsSnafu, Tree, UnsupportedSnafu,
    file,
    rewrite::{Mode, rewrite},
    times::{DIR_TIMES_KEY, Stored},
    tree::decode_entry,
};

/// The `$type` of a delta record.
pub(crate) const TYPE: &str = "vc.cov.fs.x1.delta";
pub(crate) const TIMESTAMP_TYPE: &str = "vc.cov.fs.x2.delta";
pub(crate) const WORKER_TYPE: &str = "vc.cov.fs.x3.delta";

/// One change to a tree: what a change map holds under a path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Edit {
    /// Remove the entry at the path, with everything under it. Encoded as
    /// `null`.
    Remove,
    /// Set the entry at the path, replacing what is there. Encoded as the
    /// entry.
    Set(Entry),
    /// Set a file or symlink with its non-epoch inline timestamps.
    SetTimed(Entry, InodeTimes),
    /// Set the timestamps of an existing directory, leaving its children alone.
    SetDirectoryTimes(InodeTimes),
    /// Replace a worker file or symlink with its exact mode and timestamps.
    SetWorker(Entry, u16, InodeTimes),
    /// Replace the metadata of a worker directory, preserving children.
    SetDirectoryWorker(u16, InodeTimes),
}

impl Edit {
    /// The DRISL value of the edit using the original directory timestamp encoding.
    pub fn to_value(&self) -> Value {
        self.to_value_in(Profile::TIMESTAMPS)
    }

    /// Encode the edit under the specified filesystem profile.
    pub fn to_value_in(&self, profile: Profile) -> Value {
        match self {
            Edit::Remove => Value::Null,
            Edit::Set(entry) => entry.to_value(),
            other => other
                .clone()
                .stored()
                .expect("a set edit")
                .to_value(profile),
        }
    }

    /// The entry set by the edit, if it sets a file, link or directory entry.
    pub fn into_entry(self) -> Option<Entry> {
        match self {
            Edit::Remove | Edit::SetDirectoryTimes(_) | Edit::SetDirectoryWorker(..) => None,
            Edit::Set(entry) | Edit::SetTimed(entry, _) | Edit::SetWorker(entry, ..) => Some(entry),
        }
    }

    fn stored(self) -> Option<Stored> {
        match self {
            Self::Remove => None,
            Self::Set(entry) => Some(Stored::Entry(entry, Default::default())),
            Self::SetTimed(entry, times) => Some(Stored::Entry(
                entry,
                crate::InodeMetadata { times, mode: None },
            )),
            Self::SetDirectoryTimes(times) => Some(Stored::DirectoryTimes(crate::InodeMetadata {
                times,
                mode: None,
            })),
            Self::SetWorker(entry, p, times) => Some(Stored::Entry(
                entry,
                crate::InodeMetadata {
                    times,
                    mode: Some(p),
                },
            )),
            Self::SetDirectoryWorker(p, times) => {
                Some(Stored::DirectoryTimes(crate::InodeMetadata {
                    times,
                    mode: Some(p),
                }))
            }
        }
    }

    pub(crate) fn from_stored(stored: Stored) -> Self {
        match stored {
            Stored::Entry(
                entry,
                crate::InodeMetadata {
                    times,
                    mode: Some(p),
                },
            ) => Self::SetWorker(entry, p, times),
            Stored::DirectoryTimes(crate::InodeMetadata {
                times,
                mode: Some(p),
            }) => Self::SetDirectoryWorker(p, times),
            Stored::Entry(entry, m) if m.times == InodeTimes::default() => Self::Set(entry),
            Stored::Entry(entry, m) => Self::SetTimed(entry, m.times),
            Stored::DirectoryTimes(m) => Self::SetDirectoryTimes(m.times),
        }
    }

    fn key(&self, path: Path) -> Path {
        if matches!(
            self,
            Self::SetDirectoryTimes(_) | Self::SetDirectoryWorker(..)
        ) {
            path.times_key()
        } else {
            path
        }
    }
}

/// A delta record: the roots of a basis tree and a result tree, and the root
/// of the change map that takes the first to the second.
///
/// The change map is a Prolly map from [`Path`] keys to [`Edit`]s. It is
/// *canonical*: it holds an edit exactly for each path whose entry differs,
/// stopping at the first difference on the way down. A removed or added
/// directory is one edit, and so is a change of kind; two directories that
/// differ contribute only the edits under them. So a profile, a basis and a
/// result have exactly one delta, and the delta of a tree to itself has the
/// empty change map.
///
/// The record is `{"$type": "vc.cov.fs.x1.delta", "profile": id,
/// "basisTree": link, "resultTree": link, "changes": link}`.
/// The timestamp profile uses `$type` `vc.cov.fs.x2.delta`.
///
/// ```
/// use covalence_cas_vfs::{Edit, Path, Profile, Tree, apply, diff};
/// use covalence_cas_memory::MemoryCas;
/// use covalence_cas_trait::Cas;
///
/// let cas = MemoryCas::default().into_dyn();
/// let path = Path::parse("lemma.lean")?;
/// let origin = Tree::empty(cas.clone(), Profile::CANDIDATE)?.write(&path, b"A", false)?;
/// let edited = origin.write(&path, b"B", false)?;
///
/// let (_, delta) = diff(&origin, &edited)?;
/// assert_eq!(apply(&origin, &delta)?.root(), edited.root());
/// let edits: Vec<_> = delta.edits(cas.clone())?.collect::<Result<_, _>>()?;
/// assert_eq!(edits, [(path.clone(), Edit::Set(edited.lookup(&path)?.unwrap()))]);
///
/// // Reverting gives the origin's root again, and no changes from it.
/// let reverted = edited.write(&path, b"A", false)?;
/// assert_eq!(reverted.root(), origin.root());
/// assert!(diff(&origin, &reverted)?.1.is_empty());
/// # Ok::<(), covalence_cas_vfs::Error>(())
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Delta {
    /// The profile of both trees.
    pub profile: Profile,
    /// The root of the tree the delta starts from.
    pub basis: Cid<Bdasl>,
    /// The root of the tree the delta makes.
    pub result: Cid<Bdasl>,
    /// The root of the change map.
    pub changes: Cid<Bdasl>,
}

impl Delta {
    /// The DRISL encoding of the record.
    pub fn encode(&self) -> Vec<u8> {
        let kind = if self.profile.has_modes() {
            WORKER_TYPE
        } else if self.profile.has_timestamps() {
            TIMESTAMP_TYPE
        } else {
            TYPE
        };
        let record = BTreeMap::from([
            ("$type".to_owned(), Value::String(kind.to_owned())),
            (
                "profile".to_owned(),
                Value::String(self.profile.to_string()),
            ),
            ("basisTree".to_owned(), Value::Link(self.basis)),
            ("resultTree".to_owned(), Value::Link(self.result)),
            ("changes".to_owned(), Value::Link(self.changes)),
        ]);
        let encoded = Value::Map(record).encode();
        encoded.expect("a flat record of strings and links encodes")
    }

    /// The CID of the record.
    pub fn cid(&self) -> Cid<Bdasl> {
        Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, &self.encode())
    }

    /// Decode a record.
    ///
    /// - [`Error::Unsupported`] if it is a record of a `$type` this format
    ///   does not define, or its profile is not one this crate reads.
    /// - [`Error::Malformed`] if it is not exactly the record above, with
    ///   three DRISL BLAKE3 links, or is another record of this format, such
    ///   as a map node.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let cid = Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, bytes);
        let malformed = |reason| MalformedSnafu { cid, reason };
        let record = match Value::decode(bytes) {
            Ok(Value::Map(record)) => record,
            Ok(_) => return malformed("a DRISL value that is not a record").fail(),
            Err(_) => return malformed("not DRISL").fail(),
        };
        Self::from_record(cid, record)
    }

    pub(crate) fn from_record(
        cid: Cid<Bdasl>,
        mut record: BTreeMap<String, Value>,
    ) -> Result<Self, Error> {
        let malformed = |reason| MalformedSnafu { cid, reason };
        let kind = match record.remove("$type") {
            Some(Value::String(kind))
                if matches!(kind.as_str(), TYPE | TIMESTAMP_TYPE | WORKER_TYPE) =>
            {
                kind
            }
            Some(Value::String(kind)) if file::is_known_type(&kind) => {
                return malformed("a record of another kind where a delta record belongs").fail();
            }
            Some(Value::String(found)) => {
                return UnsupportedSnafu {
                    what: "record type",
                    found,
                }
                .fail();
            }
            _ => return malformed("a record without a `$type`").fail(),
        };
        let Some(Value::String(profile)) = record.remove("profile") else {
            return malformed("a delta without a `profile`").fail();
        };
        let profile: Profile = profile.parse()?;
        if kind != TYPE && !profile.has_timestamps() {
            return UnsupportedSnafu {
                what: "record type",
                found: kind,
            }
            .fail();
        }
        ensure!(
            profile.has_timestamps() == (kind != TYPE)
                && profile.has_modes() == (kind == WORKER_TYPE),
            malformed("delta type does not match its profile")
        );
        let mut link = |field| match record.remove(field) {
            Some(Value::Link(link)) if link.format() == Format::DRISL_BLAKE3 => Ok(link),
            _ => malformed("a delta field is not a link to a BLAKE3 record").fail(),
        };
        let (basis, result, changes) = (link("basisTree")?, link("resultTree")?, link("changes")?);
        ensure!(record.is_empty(), malformed("a delta with other fields"));
        Ok(Delta {
            profile,
            basis,
            result,
            changes,
        })
    }

    /// Store the record and return its CID.
    ///
    /// Fails with [`Error::Malformed`], storing nothing, if one of the three
    /// links is not a DRISL BLAKE3 CID: [`Delta::load`] would refuse the
    /// record.
    pub fn store(&self, cas: &dyn Cas) -> Result<Cid<Bdasl>, Error> {
        for cid in [self.basis, self.result, self.changes] {
            ensure!(
                cid.format() == Format::DRISL_BLAKE3,
                MalformedSnafu {
                    cid,
                    reason: "a delta field is not a link to a BLAKE3 record",
                }
            );
        }
        file::put(cas, Codec::Drisl, self.encode().into())
    }

    /// Load the record at `cid`, checked to hash to it. Fails with
    /// [`Error::Missing`] if the store lacks it, and as [`Delta::decode`]
    /// does.
    pub fn load(cas: &dyn Cas, cid: Cid<Bdasl>) -> Result<Self, Error> {
        ensure!(
            cid.format() == Format::DRISL_BLAKE3,
            MalformedSnafu {
                cid,
                reason: "a delta is not named by a DRISL BLAKE3 CID",
            }
        );
        Self::decode(&file::block(cas, cid)?)
    }

    /// Whether the change map is empty: the basis and the result are the
    /// same tree. Reads nothing.
    pub fn is_empty(&self) -> bool {
        self.changes == empty_map()
    }

    /// The edits of the change map on `cas`, in path order, read as the
    /// iterator advances.
    ///
    /// Each key and value is checked to be a path and an edit. Whether the
    /// edits are the canonical ones for the basis is checked by
    /// [`apply`], which needs the basis.
    pub fn edits(&self, cas: Arc<dyn Cas>) -> Result<Edits, Error> {
        let range = Map::open(cas, self.changes).range(..)?;
        Ok(Edits {
            profile: self.profile,
            changes: self.changes,
            range,
            done: false,
        })
    }
}

/// The root of the empty map, which the empty change map and the empty
/// directory share.
fn empty_map() -> Cid<Bdasl> {
    let leaf = BTreeMap::from([
        (
            "$type".to_owned(),
            Value::String("vc.cov.prolly.leaf".into()),
        ),
        ("entries".to_owned(), Value::List(Vec::new())),
    ]);
    let empty = Value::Map(leaf).cid();
    empty.expect("the empty leaf encodes")
}

/// The edits of a change map, in path order; see [`Delta::edits`].
///
/// It yields an error, then stops, if a node fails or a change is malformed.
pub struct Edits {
    profile: Profile,
    changes: Cid<Bdasl>,
    range: prolly::Range,
    done: bool,
}

impl Edits {
    fn decode(&self, key: Bytes, value: &Value) -> Result<(Path, Edit), Error> {
        let malformed = |reason| MalformedChangeSnafu {
            changes: self.changes,
            key: key.clone(),
            reason,
        };
        let (path, metadata) = Path::from_change_key(key.clone(), self.profile)
            .map_err(|_| malformed("the key is not a change-map path").build())?;
        let edit = match value {
            Value::Null if !metadata => Edit::Remove,
            value => match Stored::from_value(self.profile, metadata, value) {
                Ok(entry) => Edit::from_stored(entry),
                Err(Error::Entry { reason }) => return malformed(reason).fail(),
                Err(other) => return Err(other),
            },
        };
        Ok((path, edit))
    }
}

impl Iterator for Edits {
    type Item = Result<(Path, Edit), Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let item = match self.range.next()? {
            Ok((key, value)) => self.decode(key, &value),
            Err(error) => Err(error.into()),
        };
        self.done = item.is_err();
        Some(item)
    }
}

/// The edits that take one tree to another, in path order; see [`changes`].
///
/// It yields an error, then stops, if a directory it reads fails.
pub struct Changes {
    tree: Tree,
    /// The pairs of directories being compared: each with its path, the
    /// two maps, and the names left to visit.
    stack: Vec<Level>,
}

struct Level {
    path: Path,
    basis: Map,
    result: Map,
    changes: prolly::Diff,
}

impl Level {
    /// Compare two directories. Subtrees their maps share are not read, and
    /// the others are read as the names that differ are asked for.
    fn new(path: Path, basis: Map, result: Map) -> Result<Self, Error> {
        let changes = basis.diff_iter(&result)?;
        Ok(Level {
            path,
            basis,
            result,
            changes,
        })
    }
}

impl Changes {
    fn advance(&mut self) -> Result<Option<(Path, Edit)>, Error> {
        while let Some(level) = self.stack.last_mut() {
            let Some(change) = level.changes.next().transpose()? else {
                self.stack.pop();
                continue;
            };
            let (basis, result) = (level.basis.root(), level.result.root());
            let entry = |directory, value: Option<Value>| {
                value
                    .map(|value| decode_entry(self.tree.profile(), directory, &change.key, &value))
                    .transpose()
            };
            let (old, new) = (entry(basis, change.old)?, entry(result, change.new)?);
            if self.tree.profile().has_timestamps() && change.key.as_ref() == DIR_TIMES_KEY {
                let Some(Stored::DirectoryTimes(times)) = new else {
                    return MalformedSnafu {
                        cid: result,
                        reason: "removed directory times",
                    }
                    .fail();
                };
                return Ok(Some((
                    level.path.clone(),
                    Edit::from_stored(Stored::DirectoryTimes(times)),
                )));
            }
            let path = level.path.child(&change.key);
            match (old, new) {
                (
                    Some(Stored::Entry(Entry::Directory { root: old }, _)),
                    Some(Stored::Entry(Entry::Directory { root: new }, _)),
                ) => {
                    let (old, new) = (level.basis.at(old), level.result.at(new));
                    self.tree.directory_times_at(&old)?;
                    self.tree.directory_times_at(&new)?;
                    self.stack.push(Level::new(path, old, new)?);
                }
                (_, None) => return Ok(Some((path, Edit::Remove))),
                (_, Some(entry)) => return Ok(Some((path, Edit::from_stored(entry)))),
            }
        }
        Ok(None)
    }
}

impl Iterator for Changes {
    type Item = Result<(Path, Edit), Error>;

    fn next(&mut self) -> Option<Self::Item> {
        self.advance()
            .inspect_err(|_| self.stack.clear())
            .transpose()
    }
}

/// The edits that take `basis` to `result`, in path order: what [`diff`]
/// puts in the change map, without storing anything.
///
/// The two trees are compared as the iterator advances: it holds what is
/// left to compare of one pair of directories for each name of the path it
/// has reached, not the edits it has yielded. The directory root blocks are
/// checked before returning the iterator, even when the roots match. Equal
/// subtrees below the roots are skipped without being read.
///
/// Fails with [`Error::ProfileMismatch`] if the trees have different
/// profiles, and as reads do.
///
/// ```
/// use covalence_cas_vfs::{Edit, Path, Profile, Tree, changes};
/// use covalence_cas_memory::MemoryCas;
/// use covalence_cas_trait::Cas;
///
/// let empty = Tree::empty(MemoryCas::default().into_dyn(), Profile::CANDIDATE)?;
/// let old = empty.write(&Path::parse("d/gone")?, b"1", false)?;
/// let new = old.remove(&Path::parse("d/gone")?)?.make_directory(&Path::parse("e")?)?;
/// let edits: Vec<_> = changes(&old, &new)?.collect::<Result<_, _>>()?;
/// assert_eq!(edits[0], (Path::parse("d/gone")?, Edit::Remove));
/// assert_eq!(edits[1].0, Path::parse("e")?);
/// # Ok::<(), covalence_cas_vfs::Error>(())
/// ```
pub fn changes(basis: &Tree, result: &Tree) -> Result<Changes, Error> {
    let profile = basis.profile();
    ensure!(
        profile == result.profile(),
        ProfileMismatchSnafu {
            expected: profile,
            found: result.profile(),
        }
    );
    basis.check_directory_root()?;
    result.check_directory_root()?;
    let top = Level::new(Path::root(), basis.map().clone(), result.map().clone())?;
    Ok(Changes {
        tree: result.clone(),
        stack: vec![top],
    })
}

/// The delta from `basis` to `result`, with its CID.
///
/// The change map and the record are stored on `result`'s store. The two
/// directory root blocks are checked, even when they are equal. Below the
/// root blocks, equal subtrees are skipped, so work follows the changed
/// paths. Success does not check the whole tree or establish retention of
/// any block; see [`Tree::verify`] to check the closure of a tree.
///
/// The change map has one edit for each path that differs. Trees that link
/// to one directory under many paths can differ at far more paths than they
/// have blocks, so the map can be much larger than what was read to make it.
/// For trees that are not trusted, use [`diff_limited`], or [`changes`],
/// which stores nothing and can be stopped.
///
/// Fails with [`Error::ProfileMismatch`] if the trees have different
/// profiles, and as reads do.
pub fn diff(basis: &Tree, result: &Tree) -> Result<(Cid<Bdasl>, Delta), Error> {
    diff_within(basis, result, None)
}

/// The delta from `basis` to `result`, as [`diff`] gives it, unless its
/// change map would hold more than `limit` edits: then this fails with
/// [`Error::TooManyEdits`] once it has found one edit too many, without
/// finding the rest.
///
/// Nodes of the change map that were stored before the limit was reached
/// stay in the store; nothing links to them.
///
/// ```
/// use covalence_cas_vfs::{Error, Path, Profile, Tree, diff_limited};
/// use covalence_cas_memory::MemoryCas;
/// use covalence_cas_trait::Cas;
///
/// let empty = Tree::empty(MemoryCas::default().into_dyn(), Profile::CANDIDATE)?;
/// let three = ["a", "b", "c"].iter().try_fold(empty.clone(), |tree, name| {
///     tree.write(&Path::parse(name)?, b"", false)
/// })?;
/// assert!(diff_limited(&empty, &three, 3).is_ok());
/// assert!(matches!(
///     diff_limited(&empty, &three, 2),
///     Err(Error::TooManyEdits { limit: 2 })
/// ));
/// # Ok::<(), Error>(())
/// ```
pub fn diff_limited(basis: &Tree, result: &Tree, limit: u64) -> Result<(Cid<Bdasl>, Delta), Error> {
    diff_within(basis, result, Some(limit))
}

fn diff_within(
    basis: &Tree,
    result: &Tree,
    limit: Option<u64>,
) -> Result<(Cid<Bdasl>, Delta), Error> {
    let mut changes = changes(basis, result)?;
    // The edits come in path order, so the map is built in one pass.
    let (mut failure, mut count) = (None, 0u64);
    let entries = std::iter::from_fn(|| {
        let next = changes.next()?;
        count += 1;
        match (next, limit) {
            (Ok(_), Some(limit)) if count > limit => {
                failure = Some(TooManyEditsSnafu { limit }.build());
                None
            }
            (Ok((path, edit)), _) => Some((
                edit.key(path).key().clone(),
                edit.to_value_in(basis.profile()),
            )),
            (Err(error), _) => {
                failure = Some(error);
                None
            }
        }
    });
    let map = Map::build(result.cas().clone(), entries.fuse())?;
    if let Some(error) = failure {
        return Err(error);
    }
    let delta = Delta {
        profile: basis.profile(),
        basis: basis.root(),
        result: result.root(),
        changes: map.root(),
    };
    Ok((delta.store(&**result.cas())?, delta))
}

/// The tree that `delta` makes of `basis`, stored on `basis`'s store.
///
/// The profile, basis CID and basis directory root block are checked before
/// the change map is read, even in a no-op. Replay then checks that the root
/// it built equals the result the delta declares. Below the root, only the
/// directories on the way to an edit are read and rebuilt. Unchanged
/// descendants and blocks named by entries are not verified, and success
/// does not establish retention. See [`Tree::verify`] to check the closure.
///
/// - [`Error::ProfileMismatch`] if the delta is for another profile.
/// - [`Error::BasisMismatch`] if it starts from another tree.
/// - [`Error::MalformedChange`] if a key is not a path or a value is not an
///   edit.
/// - [`Error::InvalidDelta`] if the change map is not the canonical one for
///   `basis`; [`Invalid`](crate::Invalid) lists the reasons.
/// - [`Error::ResultMismatch`] if the replay built another tree than the
///   delta declares.
/// - As reads do if a block is missing or malformed.
///   [`Error::missing_block`] names a missing one.
pub fn apply(basis: &Tree, delta: &Delta) -> Result<Tree, Error> {
    ensure!(
        delta.profile == basis.profile(),
        ProfileMismatchSnafu {
            expected: basis.profile(),
            found: delta.profile,
        }
    );
    ensure!(
        delta.basis == basis.root(),
        BasisMismatchSnafu {
            expected: basis.root(),
            found: delta.basis,
        }
    );
    basis.check_directory_root()?;
    let edits = delta.edits(basis.cas().clone())?;
    let edits = edits.map(|edit| edit.map(|(path, edit)| (edit.key(path), edit.stored())));
    let root = rewrite(basis, edits, Mode::Strict)?;
    ensure!(
        root == delta.result,
        ResultMismatchSnafu {
            expected: delta.result,
            found: root,
        }
    );
    Ok(basis.at(root))
}

/// The delta that does what `first` and then `second` do: from the basis of
/// `first` to the result of `second`, with its CID.
///
/// This is the delta [`diff`] gives for those two trees, not the two change
/// maps laid together: an edit that `second` undoes is gone from it. Both
/// deltas are replayed on `cas`, which checks them, and the two ends are
/// then compared. So `cas` needs the basis of `first` along the paths the
/// deltas change, and the directories their edits set, wherever the
/// comparison has to look inside one.
///
/// The composed change map can hold far more edits than the two maps
/// together: removing a directory and then setting another at its path
/// compose to the edits between the two directories. See [`diff`], and
/// [`compose_limited`] for deltas that are not trusted.
///
/// - [`Error::ProfileMismatch`] if the deltas have different profiles.
/// - [`Error::BasisMismatch`] if `second` does not start where `first` ends.
/// - As [`apply`] and [`diff`] do.
pub fn compose(
    cas: Arc<dyn Cas>,
    first: &Delta,
    second: &Delta,
) -> Result<(Cid<Bdasl>, Delta), Error> {
    compose_within(cas, first, second, None)
}

/// The composition of `first` and `second`, as [`compose`] gives it, unless
/// its change map would hold more than `limit` edits: then this fails with
/// [`Error::TooManyEdits`], as [`diff_limited`] does.
pub fn compose_limited(
    cas: Arc<dyn Cas>,
    first: &Delta,
    second: &Delta,
    limit: u64,
) -> Result<(Cid<Bdasl>, Delta), Error> {
    compose_within(cas, first, second, Some(limit))
}

fn compose_within(
    cas: Arc<dyn Cas>,
    first: &Delta,
    second: &Delta,
    limit: Option<u64>,
) -> Result<(Cid<Bdasl>, Delta), Error> {
    ensure!(
        first.profile == second.profile,
        ProfileMismatchSnafu {
            expected: first.profile,
            found: second.profile,
        }
    );
    ensure!(
        first.result == second.basis,
        BasisMismatchSnafu {
            expected: first.result,
            found: second.basis,
        }
    );
    let basis = Tree::open(cas, first.profile, first.basis);
    let result = apply(&apply(&basis, first)?, second)?;
    diff_within(&basis, &result, limit)
}
