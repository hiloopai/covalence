//! Trees: directories of entries, stored as Prolly maps.

use std::{
    collections::HashSet,
    fmt,
    hash::{BuildHasher, RandomState},
    ops::Bound,
    sync::{Arc, Mutex},
};

use covalence_cas_prolly::{self as prolly, Map};
use covalence_cas_trait::{Cas, GetExt};
use covalence_lib_cid::{Bdasl, Cid, Format};
use covalence_lib_dasl::Value;
use covalence_lib_data::{ArrayVec, Bytes};
use covalence_lib_error::snafu::{OptionExt, ensure};

use crate::{
    Content, Delta, Entry, Error, FileLink, InodeMetadata, InodeTimes, MalformedEntrySnafu,
    MalformedSnafu, NotADirectorySnafu, NotAFileSnafu, NotFoundSnafu, Path, Profile, delta, file,
    is_name,
    rewrite::{Mode, rewrite},
    times::{DIR_TIMES_KEY, Stored},
};

fn check_name(directory: Cid<Bdasl>, name: &[u8]) -> Result<(), Error> {
    ensure!(
        is_name(name),
        MalformedEntrySnafu {
            directory,
            name: Bytes::copy_from_slice(name),
            reason: "the key is not a name",
        }
    );
    Ok(())
}

/// The entry that directory `directory` holds under `name` as `value`,
/// checked: the key is a name and the value an entry of `profile`.
pub(crate) fn decode_entry(
    profile: Profile,
    directory: Cid<Bdasl>,
    name: &[u8],
    value: &Value,
) -> Result<Stored, Error> {
    let malformed = |reason| MalformedEntrySnafu {
        directory,
        name: Bytes::copy_from_slice(name),
        reason,
    };
    if !(profile.has_timestamps() && name == DIR_TIMES_KEY) {
        check_name(directory, name)?;
    }
    Stored::from_value(profile, name == DIR_TIMES_KEY, value).map_err(|error| match error {
        Error::Entry { reason } => malformed(reason).build(),
        other => other,
    })
}

/// A tree stored on a [`Cas`]: a directory and everything under it, named by
/// the root of the directory's map and read under a [`Profile`].
///
/// A tree is a value. Edits return a new tree that shares every unchanged
/// directory and file with the old one, and the root depends only on what
/// the tree holds, not on the edits that built it.
///
/// Directories and entries are checked as they are read. What is not read is
/// trusted; [`Tree::verify`] reads everything.
///
/// ```
/// use covalence_cas_vfs::{Entry, Path, Profile, Tree};
/// use covalence_cas_memory::MemoryCas;
/// use covalence_cas_trait::Cas;
///
/// let cas = MemoryCas::default().into_dyn();
/// let tree = Tree::empty(cas, Profile::CANDIDATE)?
///     .write(&Path::parse("src/main.rs")?, b"fn main() {}\n", false)?
///     .insert(&Path::parse("src/link")?, Entry::symlink("main.rs"))?
///     .make_directory(&Path::parse("empty/nested")?)?;
/// assert_eq!(tree.read(&Path::parse("src/main.rs")?)?, "fn main() {}\n");
/// assert!(tree.lookup(&Path::parse("empty/nested")?)?.unwrap().is_directory());
/// let paths: Vec<String> = tree.walk()?.map(|item| Ok(item?.0.to_string())).collect::<Result<_, covalence_cas_vfs::Error>>()?;
/// assert_eq!(paths, ["empty", "empty/nested", "src", "src/link", "src/main.rs"]);
/// # Ok::<(), covalence_cas_vfs::Error>(())
/// ```
#[derive(Clone)]
pub struct Tree {
    cas: Arc<dyn Cas>,
    profile: Profile,
    /// The root directory. Every directory of the tree is read through a
    /// handle derived from it, so they share one cache of checked nodes.
    map: Map,
    leaf_checks: Option<Arc<LeafChecks>>,
    lookups: Option<Arc<Lookups>>,
}

const LEAF_CHECK_SLOTS: usize = 4096;

/// Memoize successful directory-schema checks, not lookup answers. The tree
/// and all derivatives have the same profile. The caller must still load and
/// check the leaf and its path before consulting this table.
struct LeafChecks {
    hash: RandomState,
    slots: Mutex<Box<[Option<Cid<Bdasl>>]>>,
}

impl Default for LeafChecks {
    fn default() -> Self {
        Self {
            hash: RandomState::new(),
            slots: Mutex::new(vec![None; LEAF_CHECK_SLOTS].into_boxed_slice()),
        }
    }
}

impl LeafChecks {
    fn index(&self, cid: Cid<Bdasl>) -> usize {
        (self.hash.hash_one(cid) % LEAF_CHECK_SLOTS as u64) as usize
    }
}

const LOOKUP_SLOTS: usize = 4096;
const LOOKUP_BLOCKS: usize = 4;

type ReadPath = ArrayVec<Cid<Bdasl>, LOOKUP_BLOCKS>;

/// Successful directory lookups, keyed by directory CID and name. A hit
/// re-reads every block in the map lookup before returning the decoded entry.
struct Lookup {
    root: Cid<Bdasl>,
    name: Bytes,
    blocks: ReadPath,
    entry: Stored,
}

struct Lookups {
    hash: RandomState,
    slots: Mutex<Box<[Option<Box<Lookup>>]>>,
}

impl Default for Lookups {
    fn default() -> Self {
        Self {
            hash: RandomState::new(),
            slots: Mutex::new((0..LOOKUP_SLOTS).map(|_| None).collect()),
        }
    }
}

impl fmt::Debug for Tree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Tree({}, {})", self.profile, self.root())
    }
}

impl Tree {
    /// The tree of `profile` with root `root`. Reads nothing, so it cannot
    /// fail: the tree is checked as it is read. A root that is not a DRISL
    /// BLAKE3 CID names no tree, and every operation on it fails with
    /// [`Error::Malformed`], also those that would read nothing, such as
    /// comparing the tree with itself.
    pub fn open(cas: Arc<dyn Cas>, profile: Profile, root: Cid<Bdasl>) -> Self {
        let map = Map::open(cas.clone(), root);
        Tree {
            cas,
            profile,
            map,
            leaf_checks: None,
            lookups: None,
        }
    }

    /// Open a tree that re-reads checked blocks even when their decoding is cached.
    ///
    /// Use this form for stores with live authorization or availability checks.
    /// Like [`Self::open`], this does no I/O. Trees derived from this one share
    /// the [`Map::open_read_through`] cache and at most 4,096 directory leaf
    /// validation markers for this profile. The tree retains up to 4,096 file
    /// and directory lookups that each read at most four map blocks. A cache
    /// hit re-reads the same blocks in order before using the decoded entry.
    pub fn open_read_through(cas: Arc<dyn Cas>, profile: Profile, root: Cid<Bdasl>) -> Self {
        let map = Map::open_read_through(cas.clone(), root);
        Tree {
            cas,
            profile,
            map,
            leaf_checks: Some(Arc::default()),
            lookups: Some(Arc::default()),
        }
    }

    /// Check the root's CID format without reading the block.
    pub(crate) fn check_root(&self) -> Result<(), Error> {
        let cid = self.root();
        ensure!(
            cid.format() == Format::DRISL_BLAKE3,
            MalformedSnafu {
                cid,
                reason: "a tree's root is not a DRISL BLAKE3 CID",
            }
        );
        Ok(())
    }

    /// Check the root block in its directory role without descending.
    pub(crate) fn check_directory_root(&self) -> Result<(), Error> {
        self.check_root()?;
        let root = self.root();
        self.directory_times_at(&self.map)?;
        self.map.visit_root(|name, value| match value {
            Some(value) => decode_entry(self.profile, root, name, value).map(drop),
            None if self.profile.has_timestamps() && name == DIR_TIMES_KEY => Ok(()),
            None => check_name(root, name),
        })
    }

    /// The empty tree, stored.
    pub fn empty(cas: Arc<dyn Cas>, profile: Profile) -> Result<Self, Error> {
        let map = Map::empty(cas.clone())?;
        let tree = Tree {
            cas,
            profile,
            map,
            leaf_checks: None,
            lookups: None,
        };
        if profile.has_timestamps() {
            tree.with_directory_metadata(InodeMetadata::directory(profile, InodeTimes::default()))
        } else {
            Ok(tree)
        }
    }

    /// The tree that holds exactly `entries`, with the directories their
    /// paths imply.
    ///
    /// An [`Entry::Directory`] stands for all that is under its root, so an
    /// empty directory is listed as one that links to the empty tree's root.
    /// The entries may come in any order.
    ///
    /// - [`Error::Conflict`] if a path is listed twice, or under another
    ///   listed path.
    /// - [`Error::Entry`] if an entry fails [`Entry::check`].
    pub fn build(
        cas: Arc<dyn Cas>,
        profile: Profile,
        entries: impl IntoIterator<Item = (Path, Entry)>,
    ) -> Result<Self, Error> {
        let entries = entries.into_iter().map(|(path, entry)| (path, Some(entry)));
        Self::empty(cas, profile)?.edit(entries)
    }

    /// The root: the CID of the root directory's map.
    pub fn root(&self) -> Cid<Bdasl> {
        self.map.root()
    }

    /// The profile.
    pub fn profile(&self) -> Profile {
        self.profile
    }

    /// The store.
    pub fn cas(&self) -> &Arc<dyn Cas> {
        &self.cas
    }

    /// Whether the tree has no entries. An unreadable timestamp tree is not
    /// reported as empty. For the source profile, this reads nothing.
    pub fn is_empty(&self) -> bool {
        if self.profile.has_timestamps() {
            self.map.len().is_ok_and(|n| n == 1) && self.directory_times().is_ok()
        } else {
            self.map.is_empty()
        }
    }

    /// The tree with root `root`, on this tree's store and under its profile.
    pub fn at(&self, root: Cid<Bdasl>) -> Self {
        Tree {
            cas: self.cas.clone(),
            profile: self.profile,
            map: self.map.at(root),
            leaf_checks: self.leaf_checks.clone(),
            lookups: self.lookups.clone(),
        }
    }

    pub(crate) fn map(&self) -> &Map {
        &self.map
    }

    /// The entry under `name`, after checking the visited directory leaf.
    pub(crate) fn child(&self, root: Cid<Bdasl>, name: &[u8]) -> Result<Option<Stored>, Error> {
        self.child_with_reads(root, name, |_| {})
    }

    fn child_with_reads(
        &self,
        root: Cid<Bdasl>,
        name: &[u8],
        mut visit: impl FnMut(Cid<Bdasl>),
    ) -> Result<Option<Stored>, Error> {
        let Some(cache) = &self.lookups else {
            return self
                .map
                .at(root)
                .with_leaf_reads(name, visit, |cid, entries| {
                    self.child_in_leaf(root, name, cid, entries)
                })?;
        };
        let index = cache.hash.hash_one((root, name)) as usize % LOOKUP_SLOTS;
        let hit = cache.slots.lock().unwrap()[index]
            .as_ref()
            .filter(|lookup| lookup.root == root && lookup.name.as_ref() == name)
            .map(|lookup| (lookup.blocks.clone(), lookup.entry.clone()));
        if let Some((blocks, entry)) = hit {
            for cid in blocks {
                self.cas
                    .get_fact(&cid.into())
                    .map_err(prolly::Error::from)?
                    .ok_or(prolly::Error::Missing { cid })?;
                visit(cid);
            }
            return Ok(Some(entry));
        }
        let mut blocks = ReadPath::new();
        let mut fits = true;
        let entry = self.map.at(root).with_leaf_reads(
            name,
            |cid| {
                visit(cid);
                fits &= blocks.try_push(cid).is_ok();
            },
            |cid, entries| self.child_in_leaf(root, name, cid, entries),
        )??;
        if fits
            && let Some(entry @ Stored::Entry(Entry::Directory { .. } | Entry::File { .. }, _)) =
                &entry
        {
            cache.slots.lock().unwrap()[index] = Some(Box::new(Lookup {
                root,
                name: Bytes::copy_from_slice(name),
                blocks,
                entry: entry.clone(),
            }));
        }
        Ok(entry)
    }

    /// Look up a name in a directory and report the map CIDs checked along the way.
    ///
    /// The directory root is supplied by the caller, for example from a previous
    /// lookup. This checks the search from that root, including on a miss. It
    /// reports CIDs in check order and can report a partial path on error. It
    /// checks the entry and any directory metadata required by the profile.
    /// It returns symbolic links as entries and leaves file extent checks to
    /// the caller. Invalid names fail with [`Error::MalformedEntry`].
    pub fn lookup_child_with_reads(
        &self,
        directory: Cid<Bdasl>,
        name: &[u8],
        mut visit: impl FnMut(Cid<Bdasl>),
    ) -> Result<Option<Entry>, Error> {
        self.check_root()?;
        check_name(directory, name)?;
        if self.profile.has_timestamps() {
            self.directory_times_with_reads(&self.map.at(directory), &mut visit)?;
        }
        Ok(match self.child_with_reads(directory, name, visit)? {
            Some(Stored::Entry(entry, _)) => Some(entry),
            _ => None,
        })
    }

    /// Check the leftmost map path and first stored record of the root directory.
    ///
    /// Reports the CIDs in check order. An empty map still checks its root.
    /// For a timestamp profile, the first stored record is the directory metadata.
    pub fn check_first_record(&self, visit: impl FnMut(Cid<Bdasl>)) -> Result<(), Error> {
        self.check_root()?;
        if self.profile.has_timestamps() {
            return self.directory_times_with_reads(&self.map, visit).map(drop);
        }
        self.map.with_leaf_reads(b"", visit, |_, entries| {
            if let Some((name, value)) = entries.first() {
                decode_entry(self.profile, self.root(), name, value)?;
            }
            Ok(())
        })?
    }

    fn child_in_leaf(
        &self,
        root: Cid<Bdasl>,
        name: &[u8],
        cid: Cid<Bdasl>,
        entries: &[(Bytes, Value)],
    ) -> Result<Option<Stored>, Error> {
        let slot = self
            .leaf_checks
            .as_ref()
            .map(|checks| (checks, checks.index(cid)));
        if let Some((checks, i)) = slot
            && checks.slots.lock().unwrap()[i] == Some(cid)
        {
            return entries
                .binary_search_by(|(key, _)| key.as_ref().cmp(name))
                .ok()
                .map(|index| {
                    let (key, value) = &entries[index];
                    decode_entry(self.profile, root, key, value)
                })
                .transpose();
        }
        let mut found = None;
        for (key, value) in entries {
            let entry = decode_entry(self.profile, root, key, value)?;
            if key.as_ref() == name {
                found = Some(entry);
            }
        }
        if let Some((checks, i)) = slot {
            checks.slots.lock().unwrap()[i] = Some(cid);
        }
        Ok(found)
    }

    /// The entry at `path`, or `None` if nothing is there: a directory on
    /// the way lacks the name, or a name on the way is not a directory.
    /// Each visited leaf is checked as a directory, including on a miss.
    /// Symbolic links are not followed. The root path is the tree itself, as
    /// a directory.
    pub fn lookup(&self, path: &Path) -> Result<Option<Entry>, Error> {
        Ok(self.lookup_with_times(path)?.map(|(entry, _)| entry))
    }

    /// Look up an entry and its inline times; directory times are kept in its subtree.
    pub fn lookup_with_times(&self, path: &Path) -> Result<Option<(Entry, InodeTimes)>, Error> {
        Ok(self
            .lookup_with_metadata(path)?
            .map(|(entry, m)| (entry, m.times)))
    }

    /// Look up a leaf with its portable attributes; directory links carry none.
    pub fn lookup_with_metadata(
        &self,
        path: &Path,
    ) -> Result<Option<(Entry, InodeMetadata)>, Error> {
        self.check_root()?;
        let mut found = (Entry::directory(self.root()), InodeMetadata::default());
        for name in path.names() {
            let Entry::Directory { root } = found.0 else {
                return Ok(None);
            };
            if self.profile.has_timestamps() {
                self.directory_times_at(&self.map.at(root))?;
            }
            match self.child(root, name)? {
                Some(Stored::Entry(entry, times)) => found = (entry, times),
                _ => return Ok(None),
            }
        }
        Ok(Some(found))
    }

    pub(crate) fn directory_times_at(&self, map: &Map) -> Result<InodeMetadata, Error> {
        self.directory_times_with_reads(map, |_| {})
    }

    fn directory_times_with_reads(
        &self,
        map: &Map,
        visit: impl FnMut(Cid<Bdasl>),
    ) -> Result<InodeMetadata, Error> {
        if !self.profile.has_timestamps() {
            return Ok(InodeMetadata::default());
        }
        let metadata = map.with_leaf_reads(DIR_TIMES_KEY, visit, |_, entries| {
            entries
                .first()
                .filter(|(key, _)| key.as_ref() == DIR_TIMES_KEY)
                .map(|(key, value)| decode_entry(self.profile, map.root(), key, value))
                .transpose()
        })??;
        if let Some(Stored::DirectoryTimes(times)) = metadata {
            return Ok(times);
        }
        MalformedSnafu {
            cid: map.root(),
            reason: "a timestamp directory lacks its times",
        }
        .fail()
    }

    /// The root directory's times, or epoch values under the source profile.
    pub fn directory_times(&self) -> Result<InodeTimes, Error> {
        Ok(self.directory_metadata()?.times)
    }

    /// Read and validate the root directory's own metadata record.
    pub fn directory_metadata(&self) -> Result<InodeMetadata, Error> {
        self.directory_times_at(&self.map)
    }

    /// Set the root directory's times under the timestamp profile.
    pub fn with_directory_times(&self, times: InodeTimes) -> Result<Self, Error> {
        self.with_directory_metadata(InodeMetadata {
            times,
            ..self.directory_metadata()?
        })
    }

    /// Set the root directory's portable attributes without changing any children.
    pub fn with_directory_metadata(&self, metadata: InodeMetadata) -> Result<Self, Error> {
        let value = Stored::DirectoryTimes(metadata);
        value.check(self.profile, true)?;
        let map = self.map.apply([prolly::Edit::Insert(
            Bytes::new(),
            value.to_value(self.profile),
        )])?;
        Ok(self.at(map.root()))
    }

    /// The directory at `path`, as a map.
    fn directory(&self, path: &Path) -> Result<Map, Error> {
        match self.lookup(path)? {
            Some(Entry::Directory { root }) => Ok(self.map.at(root)),
            Some(_) => NotADirectorySnafu { path: path.clone() }.fail(),
            None => NotFoundSnafu { path: path.clone() }.fail(),
        }
    }

    /// The tree of the directory at `path`.
    ///
    /// Fails with [`Error::NotFound`] if nothing is there and
    /// [`Error::NotADirectory`] if it is not a directory.
    pub fn subtree(&self, path: &Path) -> Result<Tree, Error> {
        Ok(self.at(self.directory(path)?.root()))
    }

    /// One page of the directory at `path`: up to `limit` entries in
    /// bytewise name order, starting after the name `after`, or from the
    /// first if `None`. Pass the last name of a page to get the next; a
    /// page shorter than `limit` is the last.
    ///
    /// Only the nodes that hold the page are read. Fails as
    /// [`Tree::subtree`] does.
    pub fn list(
        &self,
        path: &Path,
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Bytes, Entry)>, Error> {
        Ok(self
            .list_with_times(path, after, limit)?
            .into_iter()
            .map(|(name, entry, _)| (name, entry))
            .collect())
    }

    /// List one page with inline entry times; directories keep times in their subtrees.
    pub fn list_with_times(
        &self,
        path: &Path,
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Bytes, Entry, InodeTimes)>, Error> {
        Ok(self
            .list_with_metadata(path, after, limit)?
            .into_iter()
            .map(|(k, e, m)| (k, e, m.times))
            .collect())
    }

    /// List entries with their inline attributes; directories keep their own metadata.
    pub fn list_with_metadata(
        &self,
        path: &Path,
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Bytes, Entry, InodeMetadata)>, Error> {
        let map = self.directory(path)?;
        if self.profile.has_timestamps() {
            self.directory_times_at(&map)?;
        }
        let after = after.or(self.profile.has_timestamps().then_some(DIR_TIMES_KEY));
        let start = after.map_or(Bound::Unbounded, Bound::Excluded);
        let range = map.range((start, Bound::Unbounded))?;
        let page = range.take(limit).map(|item| {
            let (name, value) = item?;
            match decode_entry(self.profile, map.root(), &name, &value)? {
                Stored::Entry(entry, times) => Ok((name, entry, times)),
                Stored::DirectoryTimes(_) => unreachable!("the empty key is excluded"),
            }
        });
        page.collect()
    }

    /// Every path of the tree with its entry, depth first: a directory, then
    /// what is under it, siblings in bytewise name order. This is the order
    /// of [`Path`]. Directories are read as the walk reaches them.
    pub fn walk(&self) -> Result<Walk, Error> {
        self.check_root()?;
        self.directory_times()?;
        let range = self.map.range(..)?;
        Ok(Walk {
            tree: self.clone(),
            stack: vec![(Path::root(), self.root(), range)],
        })
    }

    /// This tree with each edit applied: `Some` sets the entry at a path,
    /// replacing what is there, and `None` removes it.
    ///
    /// - Setting an entry creates the directories on the way that are
    ///   missing. Removing an entry leaves its parent in place, even when it
    ///   becomes empty.
    /// - Setting an entry that is already there, and removing a path that is
    ///   not, change nothing.
    /// - All edits are checked and applied together, or none is.
    ///
    /// Errors:
    ///
    /// - [`Error::Conflict`] if two edits name one path, or one names a path
    ///   under another's.
    /// - [`Error::NotADirectory`] if a name on the way to a path is not a
    ///   directory.
    /// - [`Error::Entry`] if an entry fails [`Entry::check`], or an edit
    ///   names the root path.
    pub fn edit(
        &self,
        edits: impl IntoIterator<Item = (Path, Option<Entry>)>,
    ) -> Result<Self, Error> {
        self.edit_with_times(
            edits
                .into_iter()
                .map(|(path, entry)| (path, entry.map(|entry| (entry, InodeTimes::default())))),
        )
    }

    /// Apply entry edits with inline times for files and symlinks, as in [`Tree::edit`].
    pub fn edit_with_times(
        &self,
        edits: impl IntoIterator<Item = (Path, Option<(Entry, InodeTimes)>)>,
    ) -> Result<Self, Error> {
        self.edit_with_metadata(edits.into_iter().map(|(path, entry)| {
            (
                path,
                entry.map(|(entry, times)| {
                    let meta = InodeMetadata::leaf(self.profile, &entry, times);
                    (entry, meta)
                }),
            )
        }))
    }

    /// Apply replacements with explicit inline attributes, validating the profile and mode.
    pub fn edit_with_metadata(
        &self,
        edits: impl IntoIterator<Item = (Path, Option<(Entry, InodeMetadata)>)>,
    ) -> Result<Self, Error> {
        let edits = edits.into_iter().map(|(path, entry)| {
            (
                path,
                entry.map(|(entry, times)| Stored::Entry(entry, times)),
            )
        });
        let mut edits: Vec<_> = edits.into_iter().collect();
        for (path, _) in &edits {
            ensure!(
                !path.is_root(),
                crate::EntrySnafu {
                    reason: "the root path has no entry to edit"
                }
            );
        }
        edits.sort_by(|a, b| a.0.cmp(&b.0));
        let root = rewrite(self, edits.into_iter().map(Ok), Mode::Lenient)?;
        Ok(self.at(root))
    }

    /// This tree with `entry` at `path`; see [`Tree::edit`].
    pub fn insert(&self, path: &Path, entry: Entry) -> Result<Self, Error> {
        self.edit([(path.clone(), Some(entry))])
    }

    /// This tree without the entry at `path`, and without what is under it;
    /// see [`Tree::edit`].
    pub fn remove(&self, path: &Path) -> Result<Self, Error> {
        self.edit([(path.clone(), None)])
    }

    /// This tree with the entry at `from` moved to `to`, replacing what is
    /// there. A directory moves with everything under it, none of which is
    /// read.
    ///
    /// Fails with [`Error::NotFound`] if nothing is at `from`, with
    /// [`Error::Conflict`] if one path is under the other, and as
    /// [`Tree::edit`] does.
    pub fn rename(&self, from: &Path, to: &Path) -> Result<Self, Error> {
        let entry = self
            .lookup_with_metadata(from)?
            .context(NotFoundSnafu { path: from.clone() })?;
        if from == to {
            return Ok(self.clone());
        }
        self.edit_with_metadata([(from.clone(), None), (to.clone(), Some(entry))])
    }

    /// This tree with an empty directory at `path`, replacing what is there.
    pub fn make_directory(&self, path: &Path) -> Result<Self, Error> {
        let empty = Self::empty(self.cas.clone(), self.profile)?.root();
        self.insert(path, Entry::directory(empty))
    }

    /// This tree with a file of content `bytes` at `path`, stored first.
    pub fn write(&self, path: &Path, bytes: &[u8], executable: bool) -> Result<Self, Error> {
        let content = file::store(&*self.cas, self.profile, bytes)?;
        self.insert(
            path,
            Entry::File {
                executable,
                content,
            },
        )
    }

    /// This tree with a file at `path` whose content is the existing content
    /// link `link`. Reads one block to learn the file's length, and copies
    /// nothing; see [`file::resolve`].
    pub fn attach(&self, path: &Path, link: FileLink, executable: bool) -> Result<Self, Error> {
        let content = file::resolve(&*self.cas, self.profile, link)?;
        self.insert(
            path,
            Entry::File {
                executable,
                content,
            },
        )
    }

    /// The content of the file at `path`.
    ///
    /// Fails with [`Error::NotFound`] if nothing is there and
    /// [`Error::NotAFile`] if it is not a file.
    pub fn content(&self, path: &Path) -> Result<Content, Error> {
        let entry = self
            .lookup(path)?
            .context(NotFoundSnafu { path: path.clone() })?;
        entry
            .as_file()
            .context(NotAFileSnafu { path: path.clone() })
    }

    /// The bytes of the file at `path`, checked; see [`file::read`].
    pub fn read(&self, path: &Path) -> Result<Bytes, Error> {
        file::read_all(&*self.cas, self.profile, self.content(path)?)
    }

    /// Up to `len` bytes of the file at `path` from `offset`, checked; see
    /// [`file::read`].
    pub fn read_at(&self, path: &Path, offset: u64, len: u64) -> Result<Bytes, Error> {
        file::read(&*self.cas, self.profile, self.content(path)?, offset, len)
    }

    /// The delta from this tree to `result`, stored on `result`'s store, and
    /// its CID; see [`diff`](crate::diff).
    pub fn diff(&self, result: &Tree) -> Result<(Cid<Bdasl>, Delta), Error> {
        delta::diff(self, result)
    }

    /// The tree that `delta` makes of this one; see [`apply`](crate::apply).
    pub fn apply(&self, delta: &Delta) -> Result<Tree, Error> {
        delta::apply(self, delta)
    }

    /// Check the whole tree: that every directory is a canonical map of
    /// names to entries, and every file is complete and canonical with the
    /// length its entry records. A directory, an index node or a chunk that
    /// the tree links to several times, in one file or in several, is
    /// checked once, so the work is bounded by the blocks of the tree, not
    /// by its paths. The set of what was checked is held in memory.
    ///
    /// Fails as reads do, with the first block that is missing or malformed.
    pub fn verify(&self) -> Result<(), Error> {
        self.check_root()?;
        let mut directories = HashSet::from([self.root()]);
        let mut files = file::Checked::new();
        let mut pending = vec![self.map.clone()];
        while let Some(map) = pending.pop() {
            map.verify()?;
            self.directory_times_at(&map)?;
            for item in map.range(..)? {
                let (name, value) = item?;
                match decode_entry(self.profile, map.root(), &name, &value)? {
                    Stored::Entry(Entry::Directory { root }, _) if directories.insert(root) => {
                        pending.push(self.map.at(root));
                    }
                    Stored::Entry(Entry::File { content, .. }, _) => {
                        file::verify_with(&*self.cas, self.profile, content, &mut files)?;
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

/// The paths of a tree and their entries, depth first; see [`Tree::walk`].
///
/// It yields an error, then stops, if a directory it reads fails.
pub struct Walk {
    tree: Tree,
    /// The directories being read: each with its path, its root and the
    /// entries left to read.
    stack: Vec<(Path, Cid<Bdasl>, prolly::Range)>,
}

impl Walk {
    fn advance(&mut self) -> Result<Option<(Path, Entry)>, Error> {
        while let Some((prefix, directory, range)) = self.stack.last_mut() {
            let Some(item) = range.next() else {
                self.stack.pop();
                continue;
            };
            let (name, value) = item?;
            let Stored::Entry(entry, _) =
                decode_entry(self.tree.profile, *directory, &name, &value)?
            else {
                continue;
            };
            let path = prefix.child(&name);
            if let Entry::Directory { root } = entry {
                let map = self.tree.map.at(root);
                self.tree.directory_times_at(&map)?;
                let range = map.range(..)?;
                self.stack.push((path.clone(), root, range));
            }
            return Ok(Some((path, entry)));
        }
        Ok(None)
    }
}

impl Iterator for Walk {
    type Item = Result<(Path, Entry), Error>;

    fn next(&mut self) -> Option<Self::Item> {
        self.advance()
            .inspect_err(|_| self.stack.clear())
            .transpose()
    }
}
