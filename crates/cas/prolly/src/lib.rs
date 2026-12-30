//! Canonical ordered trees stored in a content-addressed store.
//!
//! A [Prolly tree](https://www.dolthub.com/docs/architecture/storage-engine/prolly-tree)
//! ("probabilistic B-tree") is a search tree whose node boundaries are chosen
//! by hashing keys, so the same entries make the same tree whatever edits
//! produced them. A [`Tree`] stores typed keys and values on a [`Cas`]. Its
//! [`Layout`] defines how its nodes become DASL records.
//!
//! [`LexiconTree`] selects the original node records and fixed parameters:
//!
//! - Keys are byte strings, ordered bytewise; values are DASL values.
//! - Each node is a DRISL record named by its DRISL BLAKE3 CID, so the root
//!   CID depends only on the entries.
//! - Maps are values: [`Map::insert`], [`Map::remove`], [`Map::apply`] and
//!   [`Map::union`] return new maps, sharing unchanged nodes with the old one.
//! - [`Map::diff`] skips subtrees the two maps share without reading them.
//!   [`Map::diff_iter`] yields the same changes one at a time, reading nodes
//!   as it advances.
//!
//! An [`Arena`] shares a node cache across locally numbered maps on one store.
//!
//! Terms:
//!
//! - [CAS](https://en.wikipedia.org/wiki/Content-addressable_storage) is a
//!   content-addressed store, which retrieves bytes by their content identifier
//!   ([CID](https://dasl.ing/cid.html)).
//! - [DASL](https://dasl.ing/) (Data-Addressed Structures & Links) is a small
//!   set of specs for content-addressed data. A DASL value is null, a
//!   boolean, an integer, bytes, a string, a list, a map with string keys, or
//!   a CID link.
//! - [DRISL](https://dasl.ing/drisl.html) is DASL's deterministic CBOR
//!   encoding, so equal values encode to equal bytes and get equal CIDs.
//!
//! ```
//! use covalence_cas_memory::MemoryCas;
//! use covalence_cas_trait::Cas;
//! use covalence_lib_dasl::Value;
//! use covalence_cas_prolly::{Error, LexiconTree};
//! let cas = MemoryCas::default().into_dyn();
//! let map = LexiconTree::build(cas.clone(), [("a".into(), Value::Integer(1))])?;
//! let map = map.insert("b".into(), Value::Null)?;
//! assert_eq!(map.get(b"a")?, Some(Value::Integer(1)));
//! assert_eq!(map.rank(b"b")?, 1);
//! // The root depends only on the entries, not on how they were made.
//! let built = LexiconTree::build(cas, [("a".into(), Value::Integer(1)), ("b".into(), Value::Null)])?;
//! assert_eq!(map.root(), built.root());
//! # Ok::<(), Error>(())
//! ```
//!
//! # Nodes
//!
//! In the Lexicon layout:
//!
//! - A leaf is `{"$type": "vc.cov.prolly.leaf", "entries": [[key, value],
//!   ...]}`.
//! - A branch is `{"$type": "vc.cov.prolly.branch", "children": [[first_key,
//!   count, link], ...]}`, where `count` is the number of entries under the
//!   child and `link` its CID.
//!
//! In every tree:
//!
//! - A node's level is 0 for a leaf and one more than its children's for a
//!   branch. All leaves are at level 0, and a tree has at most 64 levels of
//!   branches.
//! - The root is the top node, or the empty leaf for the empty map. A branch
//!   with one child is never the root.
//!
//! # Chunking
//!
//! Items are cut into nodes left to right at each level: entries at level 0,
//! and children, by their first key, at level `l > 0`. A node of level `l`
//! ends after an item when it holds 1024 items, or when it holds at least 2
//! and the first 4 bytes of `BLAKE3([l] ‖ key)` (the byte `l`, then the key),
//! read big-endian, are below `2^32 / 64`. The last node of a level ends
//! wherever its items do.
//!
//! # Checks
//!
//! Every node a read or edit loads is checked against its place in the tree:
//!
//! - Its bytes hash to its CID, else [`Error::Cas`]. The other checks fail
//!   with [`Error::Malformed`].
//! - Its CID is a DRISL BLAKE3 CID, as are its child links.
//! - The layout recognizes it as a leaf or branch. Its keys strictly
//!   increase, a branch has children, and child counts are positive with a
//!   total that fits a `u64`.
//! - Its first key and count are those its parent records, and its keys stay
//!   below the next key in its parent, or its parent's bound.
//! - It is a leaf exactly at level 0, and the chunking rule cuts it at its
//!   level.
//! - A root branch has at least two children.
//!
//! A read learns the tree's height at the first leaf it reaches, or in
//! [`Map::diff`] from a subtree both trees share, and checks the levels of the
//! nodes it loaded before then. An iterator from [`Map::diff_iter`] that is
//! dropped before its end may not have learned a tree's height yet, and then
//! has not checked the levels of the nodes it loaded from that tree.
//!
//! What is not loaded is trusted: the counts, chunking and heights of skipped
//! subtrees, which [`Tree::len`], [`Tree::nth`] and [`Tree::rank`] sum and
//! [`Tree::apply`] reuses. [`Tree::verify`] loads every node, deciding whether
//! the whole tree is canonical.
//!
//! Trees derived from one another, by an edit, [`Tree::at`] or `clone`, share a
//! cache of checked nodes, as do trees from one [`Arena`]. A cached node's
//! hash and decoding are not checked again, nor the chunking rule at a level
//! where it already passed; checks that depend on the node's place in the tree
//! run at every load.
#![deny(missing_docs)]

mod arena;
mod branch_pack;
mod build;
mod cache;
mod compact;
mod decoded;
mod io;
mod layout;
mod node;

use std::{
    cmp::Ordering,
    fmt,
    iter::Peekable,
    ops::{Bound, RangeBounds},
    sync::Arc,
};

use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::{OptionExt, Snafu, ensure};

/// A canonical DRISL encoder for map nodes, such as a bounded writer.
pub type NodeEncoder<'a> = dyn Fn(&Value) -> Result<Vec<u8>, covalence_lib_dasl::Error> + 'a;

use build::{Builder, build_root};
use cache::Cache;
use decoded::{Branch, Decoded, Upper, upper_key};
use io::{Loader, store};
use node::encode;

pub use arena::{Arena, MapId};
pub use branch_pack::{BranchPack, PackBranch, PackHeader};
pub use compact::{CidDict, CompactBranch, SlotId, baseline_branch_memory_bytes};
pub use layout::{Layout, LexiconLayout};
pub use node::{Child, Node};

type Entry<L> = (<L as Layout>::Key, <L as Layout>::Value);
type NodeOf<L> = Node<<L as Layout>::Key, <L as Layout>::Value>;
type TreeChange<L> = Change<<L as Layout>::Key, <L as Layout>::Value>;

/// A tree using the original Lexicon records and fixed chunking parameters.
pub type LexiconTree = Tree<LexiconLayout>;

/// The original name for [`LexiconTree`].
pub type Map = LexiconTree;

/// Errors from trees and their arenas.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The store failed, or a node's bytes do not hash to its CID.
    #[snafu(context(false), display("{source}"))]
    Cas {
        /// The store's error.
        source: covalence_cas_trait::Error,
    },
    /// The store has no node `cid`.
    #[snafu(display("{cid} not found"))]
    Missing {
        /// The node's CID.
        cid: Cid<Bdasl>,
    },
    /// Node `cid` fails a check; see [Checks](crate#checks).
    #[snafu(display("{cid} is not a valid Prolly node here"))]
    Malformed {
        /// The node's CID.
        cid: Cid<Bdasl>,
    },
    /// A node cannot be encoded as DRISL, such as one holding a value nested
    /// too deeply.
    #[snafu(context(false), display("{source}"))]
    Encode {
        /// The encoding error.
        source: covalence_lib_dasl::Error,
    },
    /// The store put node `cid` under a key with another hash or digest.
    #[snafu(display("the store did not keep {cid} under its hash"))]
    Rekeyed {
        /// The node's CID.
        cid: Cid<Bdasl>,
    },
    /// A count of entries is too large to record as a DASL integer.
    #[snafu(display("a count does not fit a DASL integer"))]
    TooLarge,
    /// Entries or edits were not in strictly increasing key order.
    #[snafu(display("key {key:?} is not after the one before it"))]
    Unsorted {
        /// The first key out of order.
        key: Bytes,
    },
    /// A compact branch or pack exceeds a representation limit.
    #[snafu(display("the compact Prolly representation exceeds a format limit"))]
    CompactLimit,
    /// A compact branch or pack has invalid data.
    #[snafu(display("invalid compact Prolly branch or pack"))]
    InvalidCompact,
    /// The next arena slot index does not fit in a `u32`.
    #[snafu(display("the Prolly arena has no more map IDs"))]
    ArenaFull,
    /// The map ID is outside the range of slots in the arena.
    #[snafu(display("the map ID has no slot in this Prolly arena"))]
    InvalidMapId,
}

/// One change to a map.
#[derive(Clone, Debug, PartialEq)]
pub enum Edit<K = Bytes, V = Value> {
    /// Insert or replace.
    Insert(K, V),
    /// Remove if present.
    Remove(K),
}

impl<K, V> Edit<K, V> {
    /// The key this edit changes.
    pub fn key(&self) -> &K {
        match self {
            Edit::Insert(key, _) | Edit::Remove(key) => key,
        }
    }
}

/// A key whose value differs between two maps: added if `old` is `None`,
/// removed if `new` is.
#[derive(Clone, Debug, PartialEq)]
pub struct Change<K = Bytes, V = Value> {
    /// The key.
    pub key: K,
    /// The value in the first map, if any.
    pub old: Option<V>,
    /// The value in the second map, if any.
    pub new: Option<V>,
}

/// A tree stored on a [`Cas`], named by its root CID.
///
/// Select the same layout when opening a root again. The root identifies
/// the stored bytes, and the caller supplies the layout that interprets them.
pub struct Tree<L: Layout> {
    cas: Arc<dyn Cas>,
    cache: Arc<Cache<L>>,
    root: Cid<Bdasl>,
}

impl<L: Layout> Clone for Tree<L> {
    fn clone(&self) -> Self {
        self.at(self.root)
    }
}

impl<L: Layout> fmt::Debug for Tree<L> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Tree").field(&self.root).finish()
    }
}

impl<L: Layout> Tree<L> {
    /// The map with root `root`, with a new cache. Its nodes are checked as
    /// they are read, so this does no I/O and cannot fail.
    pub fn open(cas: Arc<dyn Cas>, root: Cid<Bdasl>) -> Self {
        let cache = Arc::default();
        Self { cas, cache, root }
    }

    /// Open a map that caches decoding but performs a checked read on every node load.
    ///
    /// Use this when the store must check live authorization or availability on
    /// every read. This does no I/O until the map is used. The shared cache
    /// retains at most 4,096 nodes weighing at most 16 MiB by encoded size.
    pub fn open_read_through(cas: Arc<dyn Cas>, root: Cid<Bdasl>) -> Self {
        let cache = Arc::new(Cache::read_through());
        Self { cas, cache, root }
    }

    /// The map with root `root` on this map's store, sharing its cache.
    pub fn at(&self, root: Cid<Bdasl>) -> Self {
        let (cas, cache) = (self.cas.clone(), self.cache.clone());
        Self { cas, cache, root }
    }

    fn loader(&self) -> Loader<L> {
        Loader::new(self.cas.clone(), self.cache.clone())
    }

    /// The empty map, stored.
    pub fn empty(cas: Arc<dyn Cas>) -> Result<Self, Error> {
        Self::build(cas, [])
    }

    /// Build a map from entries in strictly increasing key order, or fail
    /// with [`Error::Unsorted`] at the first key out of order.
    pub fn build(
        cas: Arc<dyn Cas>,
        entries: impl IntoIterator<Item = Entry<L>>,
    ) -> Result<Self, Error> {
        Self::build_with_encoder(cas, entries, &Value::encode)
    }

    /// Build a map using a caller-supplied canonical DRISL node encoder.
    ///
    /// The encoder must produce exactly the bytes of [`Value::encode`] or
    /// return an error. It can refuse a node before allocating its output.
    pub fn build_with_encoder(
        cas: Arc<dyn Cas>,
        entries: impl IntoIterator<Item = Entry<L>>,
        encoder: &NodeEncoder<'_>,
    ) -> Result<Self, Error> {
        Self::build_with_cache(cas, Arc::default(), entries, encoder)
    }

    fn build_with_cache(
        cas: Arc<dyn Cas>,
        cache: Arc<Cache<L>>,
        entries: impl IntoIterator<Item = Entry<L>>,
        encoder: &NodeEncoder<'_>,
    ) -> Result<Self, Error> {
        let root = build_root::<L>(entries, encoder, |block| store(&*cas, block))?;
        Self { cas, cache, root }.collapse_root()
    }

    /// Check the stored root and skip any branches with only one child.
    fn collapse_root(mut self) -> Result<Self, Error> {
        loop {
            let node = self.cache.load(&*self.cas, self.root)?;
            let Some(branch) = node.branch().filter(|branch| branch.len() == 1) else {
                break;
            };
            self.root = branch.cid(0);
        }
        Ok(self)
    }

    /// The root's CID, which names the map's entries.
    pub fn root(&self) -> Cid<Bdasl> {
        self.root
    }

    /// Visit the keys in the checked root node without descending.
    ///
    /// A leaf key comes with its value; a branch key has no value. The
    /// root is checked against its CID and decoded as a map node. Checks
    /// that need the height or child nodes are deferred.
    pub fn visit_root<Failure>(
        &self,
        mut visit: impl FnMut(&[u8], Option<&L::Value>) -> Result<(), Failure>,
    ) -> Result<(), Failure>
    where
        Failure: From<Error>,
    {
        let node = self.loader().root(self.root)?;
        if let Some(branch) = node.branch() {
            let mut scratch = Vec::new();
            for i in 0..branch.len() {
                visit(branch.key(i, &mut scratch), None)?;
            }
        } else {
            for (key, value) in node.entries() {
                visit(key.as_ref(), Some(value))?;
            }
        }
        Ok(())
    }

    /// The value under `key`, or `None` if missing. Reads one path from the
    /// root to a leaf.
    pub fn get(&self, key: &[u8]) -> Result<Option<L::Value>, Error> {
        self.with_leaf(key, |entries| {
            let found = entries.binary_search_by(|(name, _)| name.as_ref().cmp(key));
            found.ok().map(|index| entries[index].1.clone())
        })
    }

    /// Inspect the checked map leaf that would contain `key`.
    ///
    /// Reads one path from the root. The callback receives that leaf's
    /// entries, even when none has `key`, so it can check their application
    /// schema before reporting absence.
    pub fn with_leaf<T>(
        &self,
        key: &[u8],
        inspect: impl FnOnce(&[Entry<L>]) -> T,
    ) -> Result<T, Error> {
        self.with_identified_leaf(key, |_, entries| inspect(entries))
    }

    /// Inspect the checked leaf for `key` together with its content identifier.
    ///
    /// Like [`Self::with_leaf`], this checks the path to the leaf, including
    /// when the leaf does not contain `key`.
    pub fn with_identified_leaf<T>(
        &self,
        key: &[u8],
        inspect: impl FnOnce(Cid<Bdasl>, &[Entry<L>]) -> T,
    ) -> Result<T, Error> {
        self.with_leaf_reads(key, |_| {}, inspect)
    }

    /// Inspect a checked leaf and report the CIDs visited on its path, in read order.
    ///
    /// Like [`Self::with_identified_leaf`], this checks the position of each
    /// node. `visit` may see a partial path if a later read or check fails.
    pub fn with_leaf_reads<T>(
        &self,
        key: &[u8],
        visit: impl FnMut(Cid<Bdasl>),
        inspect: impl FnOnce(Cid<Bdasl>, &[Entry<L>]) -> T,
    ) -> Result<T, Error> {
        let (cid, leaf) = self.walk(|children| children.child_for(key).unwrap_or(0), visit)?;
        Ok(inspect(cid, leaf.entries()))
    }

    /// Insert or replace an entry.
    pub fn insert(&self, key: L::Key, value: L::Value) -> Result<Self, Error> {
        self.apply([Edit::Insert(key, value)])
    }

    /// Remove `key`'s entry, if any.
    pub fn remove(&self, key: L::Key) -> Result<Self, Error> {
        self.apply([Edit::Remove(key)])
    }

    /// Apply edits in strictly increasing key order, or fail with
    /// [`Error::Unsorted`]. Only the paths to the edited keys are rewritten,
    /// with the nodes after them that chunking must cut again.
    pub fn apply(
        &self,
        edits: impl IntoIterator<Item = Edit<L::Key, L::Value>>,
    ) -> Result<Self, Error> {
        self.apply_with_encoder(edits, &Value::encode)
    }

    /// Apply edits using a caller-supplied canonical DRISL node encoder.
    ///
    /// The encoder follows the contract of [`Self::build_with_encoder`].
    pub fn apply_with_encoder(
        &self,
        edits: impl IntoIterator<Item = Edit<L::Key, L::Value>>,
        encoder: &NodeEncoder<'_>,
    ) -> Result<Self, Error> {
        let edits: Vec<_> = edits.into_iter().collect();
        if let Some(pair) = edits
            .windows(2)
            .find(|pair| pair[0].key().as_ref() >= pair[1].key().as_ref())
        {
            return UnsortedSnafu {
                key: Bytes::copy_from_slice(pair[1].key().as_ref()),
            }
            .fail();
        }
        if edits.is_empty() {
            return Ok(self.clone());
        }
        let mut tree = self.loader();
        let top = tree.root(self.root)?;
        let height = tree.spine(&top)?;
        let mut rewrite = Rewrite {
            cas: &*self.cas,
            tree,
            height,
            builder: Builder::new(encoder),
            edits: edits.into_iter().peekable(),
        };
        rewrite.node(top, 0, &None)?;
        let root = rewrite.builder.finish()?;
        flush(&*self.cas, &mut rewrite.builder)?;
        self.at(root).collapse_root()
    }

    /// The number of entries, as the root records. Reads the leftmost path,
    /// to check the root.
    pub fn len(&self) -> Result<u64, Error> {
        let mut tree = self.loader();
        let node = tree.root(self.root)?;
        tree.spine(&node)?;
        Ok(node.count())
    }

    /// Whether the root is the empty leaf. Reads nothing.
    pub fn is_empty(&self) -> bool {
        encode::<L>(&Node::Leaf(Vec::new()), &Value::encode).is_ok_and(|(cid, _)| cid == self.root)
    }

    /// The entry at position `index` in key order, or `None` if there are
    /// not that many.
    pub fn nth(&self, mut index: u64) -> Result<Option<Entry<L>>, Error> {
        let (_, leaf) = self.walk(
            |children| {
                // Skip whole children until `index` falls inside one, or the
                // last.
                let mut i = 0;
                while i + 1 < children.len() && index >= children.count(i) {
                    index -= children.count(i);
                    i += 1;
                }
                i
            },
            |_| {},
        )?;
        let i = usize::try_from(index).ok();
        Ok(i.and_then(|i| leaf.entries().get(i).cloned()))
    }

    /// The number of keys less than `key`: its position if present, or where
    /// it would be inserted.
    pub fn rank(&self, key: &[u8]) -> Result<u64, Error> {
        let mut before = 0;
        let (_, leaf) = self.walk(
            |children| {
                let i = children.child_for(key).unwrap_or(0);
                before += (0..i).map(|index| children.count(index)).sum::<u64>();
                i
            },
            |_| {},
        )?;
        Ok(before + leaf.entries().partition_point(|(k, _)| k.as_ref() < key) as u64)
    }

    /// Walk from the root to a leaf, taking the child `pick` chooses, and
    /// return the leaf.
    fn walk(
        &self,
        mut pick: impl FnMut(&Branch<'_, L::Key>) -> usize,
        mut visit: impl FnMut(Cid<Bdasl>),
    ) -> Result<(Cid<Bdasl>, Arc<Decoded<L>>), Error> {
        let mut tree = self.loader();
        let mut cid = self.root;
        let (mut node, mut upper, mut depth) = (tree.root(self.root)?, None, 0);
        visit(cid);
        while let Some(children) = node.branch() {
            let i = pick(&children);
            upper = node.upper(i, &upper);
            depth += 1;
            cid = children.cid(i);
            node = tree.child(&children, i, &upper, depth)?;
            visit(cid);
        }
        Ok((cid, node))
    }

    /// The entries with keys in `bounds`, in key order. The path to the first
    /// leaf is read now, and later leaves as the iterator reaches them.
    ///
    /// ```
    /// use std::ops::Bound;
    ///
    /// use covalence_cas_memory::MemoryCas;
    /// use covalence_cas_trait::Cas;
    /// use covalence_lib_dasl::Value;
    /// use covalence_cas_prolly::{Error, LexiconTree};
    /// let cas = MemoryCas::default().into_dyn();
    /// let entries = ["a", "b", "c"].map(|key| (key.into(), Value::Null));
    /// let map = LexiconTree::build(cas, entries)?;
    /// let keys: Vec<_> = map
    ///     .range((Bound::Included(&b"b"[..]), Bound::Unbounded))?
    ///     .map(|entry| Ok(entry?.0))
    ///     .collect::<Result<_, Error>>()?;
    /// assert_eq!(keys, ["b", "c"]);
    /// # Ok::<(), Error>(())
    /// ```
    pub fn range(&self, bounds: impl RangeBounds<[u8]>) -> Result<Range<L>, Error> {
        self.range_with(self.loader(), bounds)
    }

    /// Read the whole map in key order without caching new leaves.
    ///
    /// Like `range(..)`, but for a single pass. Cached nodes are still usable,
    /// and a [read-through tree](Self::open_read_through) still checks every read.
    pub fn scan(&self) -> Result<Range<L>, Error> {
        self.range_with(self.loader().streaming(), ..)
    }

    fn range_with(
        &self,
        mut tree: Loader<L>,
        bounds: impl RangeBounds<[u8]>,
    ) -> Result<Range<L>, Error> {
        let root = tree.root(self.root)?;
        let mut range = Range {
            tree,
            path: Vec::new(),
            leaf: LeafCursor::Owned(Default::default()),
            end: bounds.end_bound().map(Bytes::copy_from_slice),
            scratch: Vec::new(),
            done: false,
        };
        range.descend(root, None, bounds.start_bound())?;
        Ok(range)
    }

    /// The keys whose values differ from this map to `other`, in key order.
    /// Subtrees with the same CID on both sides are skipped unread.
    ///
    /// The changes are collected from [`Map::diff_iter`], which yields them
    /// one at a time.
    ///
    /// ```
    /// use covalence_cas_memory::MemoryCas;
    /// use covalence_cas_trait::Cas;
    /// use covalence_lib_dasl::Value;
    /// use covalence_cas_prolly::{Change, Error, LexiconTree};
    /// let cas = MemoryCas::default().into_dyn();
    /// let old = LexiconTree::build(cas, [("a".into(), Value::Integer(1))])?;
    /// let new = old.insert("a".into(), Value::Integer(2))?;
    /// let change = Change {
    ///     key: "a".into(),
    ///     old: Some(Value::Integer(1)),
    ///     new: Some(Value::Integer(2)),
    /// };
    /// assert_eq!(old.diff(&new)?, [change]);
    /// # Ok::<(), Error>(())
    /// ```
    pub fn diff(&self, other: &Self) -> Result<Vec<TreeChange<L>>, Error> {
        self.diff_iter(other)?.collect()
    }

    /// An iterator over the keys whose values differ from this map to
    /// `other`, in key order, reading nodes as it advances.
    ///
    /// It yields the changes [`Map::diff`] returns, and also skips subtrees
    /// with the same CID on both sides unread.
    ///
    /// - The two roots are read now, unless they are equal: then the
    ///   iterator is empty and reads nothing.
    /// - It keeps what is left to compare of the nodes on its path in each
    ///   map, at most a node's items for each level, however many changes
    ///   there are. Until it loads a leaf of a map, it also keeps the nodes
    ///   it loaded from that map, to check their levels then.
    /// - It yields an error, then stops, if a node cannot be loaded or fails
    ///   a check, or if it finds a subtree it skips at different levels in
    ///   the two trees.
    /// - Checks that wait for a tree's height are made at the latest when no
    ///   change is left, before the iterator ends. Until then, a change it
    ///   yielded may rest on a node whose level is not checked yet.
    /// - Dropping it early skips those checks, and what it has not read,
    ///   which is trusted as elsewhere in this crate; see
    ///   [Checks](crate#checks).
    ///
    /// ```
    /// use covalence_cas_memory::MemoryCas;
    /// use covalence_cas_trait::Cas;
    /// use covalence_lib_dasl::Value;
    /// use covalence_cas_prolly::{Change, Error, Map};
    /// let cas = MemoryCas::default().into_dyn();
    /// let entries = ["a", "b", "c"].map(|key| (key.into(), Value::Null));
    /// let old = Map::build(cas, entries)?;
    /// let new = old.remove("a".into())?.insert("c".into(), Value::Integer(1))?;
    /// let mut changes = old.diff_iter(&new)?;
    /// let removed = Change {
    ///     key: "a".into(),
    ///     old: Some(Value::Null),
    ///     new: None,
    /// };
    /// assert_eq!(changes.next().transpose()?, Some(removed));
    /// // The rest are the changes `diff` returns after the first.
    /// let rest = changes.collect::<Result<Vec<_>, Error>>()?;
    /// assert_eq!(rest, old.diff(&new)?[1..]);
    /// # Ok::<(), Error>(())
    /// ```
    pub fn diff_iter(&self, other: &Self) -> Result<Diff<L>, Error> {
        self.diff_with(other, [self.loader(), other.loader()])
    }

    /// Iterate over changes in key order without caching new leaves on either side.
    ///
    /// Like [`Self::diff_iter`], but for a single pass. Existing cache hits are
    /// still usable, and [read-through trees](Self::open_read_through) still
    /// check every read. Consume the iterator to the end for all level checks.
    pub fn scan_diff(&self, other: &Self) -> Result<Diff<L>, Error> {
        self.diff_with(
            other,
            [self.loader().streaming(), other.loader().streaming()],
        )
    }

    fn diff_with(&self, other: &Self, trees: [Loader<L>; 2]) -> Result<Diff<L>, Error> {
        let mut diff = Diff {
            trees,
            sides: [Vec::new(), Vec::new()],
            scratch: Default::default(),
            shared: None,
            root: self.root,
            // Equal roots are equal maps: there is nothing to read.
            done: self.root == other.root,
        };
        if !diff.done {
            let roots = [self.root, other.root];
            for ((tree, items), root) in diff.trees.iter_mut().zip(&mut diff.sides).zip(roots) {
                expand(items, tree.root(root)?, 0);
            }
        }
        Ok(diff)
    }

    /// This map with the entries of `other` added, stored on this map's
    /// store. For a key in both with different values, `resolve(key, ours,
    /// theirs)` gives the value. Subtrees the maps share are not read.
    pub fn union(
        &self,
        other: &Self,
        mut resolve: impl FnMut(&L::Key, L::Value, L::Value) -> L::Value,
    ) -> Result<Self, Error> {
        let edits = self.diff(other)?.into_iter().filter_map(|change| {
            let value = match (change.old, change.new?) {
                (Some(ours), theirs) => resolve(&change.key, ours, theirs),
                (None, theirs) => theirs,
            };
            Some(Edit::Insert(change.key, value))
        });
        self.apply(edits.collect::<Vec<_>>())
    }

    /// Check that the map is canonical, loading every node and checking every
    /// count. Fails as reads do, with [`Error::Malformed`] for a node that
    /// fails a check.
    pub fn verify(&self) -> Result<(), Error> {
        let mut tree = self.loader();
        let root = tree.root(self.root)?;
        verify(&mut tree, &root, &None, 0)
    }
}

fn verify<L: Layout>(
    tree: &mut Loader<L>,
    node: &Arc<Decoded<L>>,
    upper: &Upper<L>,
    depth: usize,
) -> Result<(), Error> {
    if let Some(branch) = node.branch() {
        for i in 0..branch.len() {
            let upper = node.upper(i, upper);
            let node = tree.child(&branch, i, &upper, depth + 1)?;
            verify(tree, &node, &upper, depth + 1)?;
        }
    }
    Ok(())
}

fn flush<L: Layout>(cas: &dyn Cas, builder: &mut Builder<'_, L>) -> Result<(), Error> {
    builder.drain().try_for_each(|block| store(cas, block))
}

/// A rewrite of a tree of `height` by [`Tree::apply`].
struct Rewrite<'a, L: Layout> {
    cas: &'a dyn Cas,
    tree: Loader<L>,
    height: usize,
    builder: Builder<'a, L>,
    edits: Peekable<std::vec::IntoIter<Edit<L::Key, L::Value>>>,
}

impl<L: Layout> Rewrite<'_, L> {
    /// Rebuild `node`, at `depth`, with the edits below `upper` applied.
    /// Untouched children are fed whole. Only the last node of a level has
    /// no `upper`, and it is untouched only when no edits follow.
    fn node(&mut self, node: Arc<Decoded<L>>, depth: usize, upper: &Upper<L>) -> Result<(), Error> {
        let below = |edit: &Edit<L::Key, L::Value>, upper: Option<&[u8]>| {
            upper.is_none_or(|upper| edit.key().as_ref() < upper)
        };
        let mut bound_key = Vec::new();
        match &*node {
            Decoded::Leaf(entries) => {
                let mut entries = entries.iter().cloned().peekable();
                let upper = upper_key(upper, &mut bound_key);
                loop {
                    let edit = self.edits.next_if(|edit| {
                        below(edit, upper)
                            && entries
                                .peek()
                                .is_none_or(|(key, _)| edit.key().as_ref() <= key.as_ref())
                    });
                    match edit {
                        Some(edit) => {
                            entries.next_if(|(key, _)| key.as_ref() == edit.key().as_ref());
                            if let Edit::Insert(key, value) = edit {
                                self.builder.push_entry(key, value)?;
                            }
                        }
                        None => match entries.next() {
                            Some((key, value)) => self.builder.push_entry(key, value)?,
                            None => return flush(self.cas, &mut self.builder),
                        },
                    }
                }
            }
            _ => {
                let branch = node.branch().unwrap();
                let mut scratch = Vec::new();
                // The loader checked that branches are above the leaves.
                let level = self.height - depth;
                for i in 0..branch.len() {
                    let child_upper = node.upper(i, upper);
                    let untouched = self
                        .edits
                        .peek()
                        .is_none_or(|edit| !below(edit, upper_key(&child_upper, &mut bound_key)));
                    if untouched && self.builder.is_clean(level - 1) {
                        let key = match &branch {
                            Branch::Plain(children) => children[i].key.clone(),
                            Branch::Compact(_) => L::decode_key(branch.key(i, &mut scratch))
                                .ok_or(Error::Malformed { cid: branch.cid(i) })?,
                        };
                        self.builder.push_child(
                            level,
                            Child {
                                key,
                                count: branch.count(i),
                                cid: branch.cid(i),
                            },
                        )?;
                    } else {
                        let node = self.tree.child(&branch, i, &child_upper, depth + 1)?;
                        self.node(node, depth + 1, &child_upper)?;
                    }
                }
                flush(self.cas, &mut self.builder)
            }
        }
    }
}

/// Whether `key` is within `end`.
fn before_end(end: &Bound<Bytes>, key: &[u8]) -> bool {
    match end {
        Bound::Included(end) => key <= end.as_ref(),
        Bound::Excluded(end) => key < end.as_ref(),
        Bound::Unbounded => true,
    }
}

type RangeStep<L> = (Arc<Decoded<L>>, usize, Upper<L>);

/// An iterator over a key range of a map; see [`Tree::range`] and [`Tree::scan`].
///
/// It yields an error, then stops, if a node it loads fails.
pub struct Range<L: Layout = LexiconLayout> {
    tree: Loader<L>,
    /// Branches from the root, each with the child being read and its bound.
    path: Vec<RangeStep<L>>,
    leaf: LeafCursor<L>,
    end: Bound<Bytes>,
    scratch: Vec<u8>,
    done: bool,
}

// The loader has checked the leaf and its position. Move entries out of
// whole private leaves; index into shared or partially selected leaves.
enum LeafCursor<L: Layout> {
    Owned(std::vec::IntoIter<Entry<L>>),
    Shared(Arc<Decoded<L>>, usize),
}

impl<L: Layout> LeafCursor<L> {
    fn next(&mut self) -> Option<Entry<L>> {
        match self {
            Self::Owned(rows) => rows.next(),
            Self::Shared(leaf, index) => {
                let row = leaf.entries().get(*index)?;
                *index += 1;
                Some(row.clone())
            }
        }
    }
}

impl<L: Layout> Range<L> {
    /// Walk down from `node`, at the end of the path and with keys below
    /// `upper`, to the leaf holding the first key after `start`.
    fn descend(
        &mut self,
        mut node: Arc<Decoded<L>>,
        mut upper: Upper<L>,
        start: Bound<&[u8]>,
    ) -> Result<(), Error> {
        while let Some(children) = node.branch() {
            let i = match start {
                Bound::Included(start) | Bound::Excluded(start) => {
                    children.child_for(start).unwrap_or(0)
                }
                Bound::Unbounded => 0,
            };
            let child_upper = node.upper(i, &upper);
            let depth = self.path.len() + 1;
            let child = self.tree.child(&children, i, &child_upper, depth)?;
            self.path.push((node, i, upper));
            (node, upper) = (child, child_upper);
        }
        let first = node.entries().partition_point(|(key, _)| match start {
            Bound::Included(start) => key.as_ref() < start,
            Bound::Excluded(start) => key.as_ref() <= start,
            Bound::Unbounded => false,
        });
        self.leaf = if first == 0
            && let Some(Decoded::Leaf(rows)) = Arc::get_mut(&mut node)
        {
            LeafCursor::Owned(std::mem::take(rows).into_iter())
        } else {
            LeafCursor::Shared(node, first)
        };
        Ok(())
    }

    /// Move to the next leaf; `false` at the end of the map or the range.
    fn next_leaf(&mut self) -> Result<bool, Error> {
        loop {
            let depth = self.path.len();
            let Some((node, i, upper)) = self.path.last_mut() else {
                return Ok(false);
            };
            let children = node.branch().unwrap();
            if *i + 1 == children.len() {
                self.path.pop();
                continue;
            }
            *i += 1;
            if !before_end(&self.end, children.key(*i, &mut self.scratch)) {
                return Ok(false);
            }
            let child_upper = node.upper(*i, upper);
            let child = self.tree.child(&children, *i, &child_upper, depth)?;
            self.descend(child, child_upper, Bound::Unbounded)?;
            return Ok(true);
        }
    }
}

impl<L: Layout> Iterator for Range<L> {
    type Item = Result<Entry<L>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        while !self.done {
            if let Some((key, value)) = self.leaf.next() {
                if before_end(&self.end, key.as_ref()) {
                    return Some(Ok((key, value)));
                }
                self.done = true;
                return None;
            }
            match self.next_leaf() {
                Ok(true) => {}
                Ok(false) => self.done = true,
                Err(error) => {
                    self.done = true;
                    return Some(Err(error));
                }
            }
        }
        None
    }
}

/// An iterator over the changes from one map to another; see [`Tree::diff_iter`]
/// and [`Tree::scan_diff`].
///
/// It yields an error, then stops, if a node it loads fails, or if it finds
/// a subtree it skips at different levels in the two trees.
pub struct Diff<L: Layout = LexiconLayout> {
    /// The loaders of the first map and the second.
    trees: [Loader<L>; 2],
    /// Pending items of each side, in reverse key order. The item under a
    /// child is the next one after it, so its key bounds the child's keys.
    sides: [Vec<Item<L>>; 2],
    scratch: [Vec<u8>; 4],
    /// The first subtree skipped on both sides, and its depth in each.
    shared: Option<(Cid<Bdasl>, usize, usize)>,
    /// The first map's root.
    root: Cid<Bdasl>,
    done: bool,
}

impl<L: Layout> Diff<L> {
    /// Walk both trees on to the next change. At the end of both, check
    /// their heights and return `None`.
    fn next_change(&mut self) -> Result<Option<TreeChange<L>>, Error> {
        let [left_key, right_key, child_key, upper_key] = &mut self.scratch;
        loop {
            let [a, b] = &mut self.sides;
            let side = match (a.last(), b.last()) {
                (None, None) => break,
                (Some(x), Some(y)) => {
                    let left = x.child();
                    let right = y.child();
                    if let (Some((cx, _, dx)), Some((cy, _, dy))) = (left, right)
                        && cx == cy
                    {
                        let (cid, ex, ey) = *self.shared.get_or_insert((cx, dx, dy));
                        ensure!(ex + dy == ey + dx, MalformedSnafu { cid });
                        advance(a);
                        advance(b);
                        continue;
                    }
                    match x.key(left_key).cmp(y.key(right_key)) {
                        Ordering::Less => 0,
                        Ordering::Greater => 1,
                        Ordering::Equal => match (left, right) {
                            (Some((_, x, _)), Some((_, y, _))) => usize::from(x < y),
                            (Some(_), None) => 0,
                            (None, Some(_)) => 1,
                            (None, None) => {
                                let (Some(Item::Entry(key, old)), Some(Item::Entry(_, new))) =
                                    (a.pop(), b.pop())
                                else {
                                    unreachable!()
                                };
                                if old != new {
                                    let (old, new) = (Some(old), Some(new));
                                    return Ok(Some(Change { key, old, new }));
                                }
                                continue;
                            }
                        },
                    }
                }
                (Some(_), None) => 0,
                (None, Some(_)) => 1,
            };
            let items = &mut self.sides[side];
            let item = advance(items).expect("selected pending item");
            match item {
                Item::Child { .. } => {
                    let (cid, count, depth) = item.child().unwrap();
                    let upper = items.last().map(|item| item.key(upper_key));
                    let node = self.trees[side].load_child(
                        cid,
                        item.key(child_key),
                        count,
                        upper,
                        depth,
                    )?;
                    expand(items, node, depth);
                }
                Item::Entry(key, value) => {
                    let (old, new) = if side == 0 {
                        (Some(value), None)
                    } else {
                        (None, Some(value))
                    };
                    return Ok(Some(Change { key, old, new }));
                }
            }
        }
        self.check_heights()?;
        Ok(None)
    }

    /// Check the trees' heights against the first subtree skipped on both
    /// sides, which is as high in both. A height that no leaf gave is
    /// learned here.
    fn check_heights(&mut self) -> Result<(), Error> {
        let Some((cid, da, db)) = self.shared else {
            return Ok(());
        };
        let [a, b] = &mut self.trees;
        if a.height().is_none() && b.height().is_none() {
            // Every leaf was shared: learn one height from its leftmost
            // path.
            let top = a.root(self.root)?;
            a.spine(&top)?;
        }
        // `ha - da == hb - db`.
        match (a.height(), b.height()) {
            (Some(ha), Some(hb)) => ensure!(ha + db == hb + da, MalformedSnafu { cid }),
            (Some(ha), None) => {
                b.assume_height((ha + db).checked_sub(da).context(MalformedSnafu { cid })?)?
            }
            (None, Some(hb)) => {
                a.assume_height((hb + da).checked_sub(db).context(MalformedSnafu { cid })?)?
            }
            (None, None) => unreachable!("the spine reaches a leaf"),
        }
        Ok(())
    }
}

impl<L: Layout> Iterator for Diff<L> {
    type Item = Result<TreeChange<L>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let next = self.next_change().transpose();
        // The end stops the iterator, and so does an error.
        self.done = !matches!(next, Some(Ok(_)));
        next
    }
}

/// An item pending in a diff. A branch cursor keeps one child pending at a time.
enum Item<L: Layout> {
    Entry(L::Key, L::Value),
    Child {
        node: Arc<Decoded<L>>,
        index: usize,
        depth: usize,
    },
}

impl<L: Layout> Item<L> {
    fn key<'a>(&'a self, scratch: &'a mut Vec<u8>) -> &'a [u8] {
        match self {
            Self::Entry(key, _) => key.as_ref(),
            Self::Child { node, index, .. } => node.branch().unwrap().key(*index, scratch),
        }
    }

    fn child(&self) -> Option<(Cid<Bdasl>, u64, usize)> {
        match self {
            Self::Child { node, index, depth } => {
                let branch = node.branch().unwrap();
                Some((branch.cid(*index), branch.count(*index), *depth))
            }
            Self::Entry(..) => None,
        }
    }
}

fn advance<L: Layout>(items: &mut Vec<Item<L>>) -> Option<Item<L>> {
    let item = items.pop()?;
    if let Item::Child { node, index, depth } = &item
        && index + 1 < node.branch().unwrap().len()
    {
        items.push(Item::Child {
            node: node.clone(),
            index: index + 1,
            depth: *depth,
        });
    }
    Some(item)
}

fn expand<L: Layout>(items: &mut Vec<Item<L>>, mut node: Arc<Decoded<L>>, depth: usize) {
    if node.branch().is_some() {
        items.push(Item::Child {
            node,
            index: 0,
            depth: depth + 1,
        });
    } else if let Some(Decoded::Leaf(rows)) = Arc::get_mut(&mut node) {
        // The loader checked this private leaf. Move its values into the
        // pending stack instead of cloning them just before dropping it.
        items.extend(
            rows.drain(..)
                .rev()
                .map(|(key, value)| Item::Entry(key, value)),
        );
    } else {
        items.extend(
            node.entries()
                .iter()
                .rev()
                .map(|(key, value)| Item::Entry(key.clone(), value.clone())),
        );
    }
}

/// The exclusive upper bound for byte keys starting with `prefix`.
///
/// Empty prefixes and prefixes of only `0xff` have no upper bound.
///
/// ```
/// use covalence_cas_prolly::prefix_end;
/// assert_eq!(prefix_end(b"a\xff"), Some(b"b".to_vec()));
/// assert_eq!(prefix_end(b"\xff"), None);
/// ```
pub fn prefix_end(prefix: &[u8]) -> Option<Vec<u8>> {
    let last = prefix.iter().rposition(|&byte| byte != u8::MAX)?;
    let mut end = prefix[..=last].to_vec();
    end[last] += 1;
    Some(end)
}

// Native additions stay below the sources used by the CID-pinned WASM verifier.
#[cfg(all(feature = "live", not(target_arch = "wasm32")))]
pub mod live;
