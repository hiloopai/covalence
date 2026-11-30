//! An experimental live byte map with immutable snapshots and verified promotion.
//!
//! Each commit publishes a Prolly root. Large and repeated values are separate
//! raw blocks, so nodes store keys and value CIDs. A snapshot holds a process-local
//! pin. A SQLite-backed map also keeps its live root across reopen. Historical
//! pins last for the lifetime of their handles.
//!
//! The service owns its backing store. Its single writer serializes updates,
//! forks, collection and compaction. Historical reads acquire a pin briefly
//! under the same lock used to publish the head, then read outside that lock.
//!
//! ```
//! use covalence_cas_prolly::live::{Error, LiveKv};
//!
//! let kv = LiveKv::memory()?;
//! kv.put("key".into(), "old".into())?;
//! let old = kv.snapshot();
//! kv.delete("key".into())?;
//! assert_eq!(kv.get(b"key")?, None);
//! assert_eq!(kv.get_at(old.root(), b"key")?, Some("old".into()));
//! # Ok::<(), Error>(())
//! ```

mod packed;
mod promotion;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::RangeBounds,
    path::Path,
    sync::{Arc, Mutex},
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Get, GetExt, Put, ready};
use covalence_lib_cid::{Bdasl, Blake3, Cid};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::Snafu;

pub use packed::{Compaction, PackStats};
pub use promotion::{PromotionReceipt, PromotionTarget};

use crate::{
    Edit, LexiconLayout, Map,
    cache::Cache,
    node::{Node, decode},
};
use packed::{Pack, PendingBlock};

/// An operation on the live byte map.
#[derive(Clone, Debug)]
pub enum Mutation {
    /// Insert or replace a value.
    Put(Bytes, Bytes),
    /// Delete a key if present.
    Delete(Bytes),
}

/// A failure to read, write, retain or promote a byte map.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The Prolly map could not complete the operation.
    #[snafu(context(false), display("{source}"))]
    Map {
        /// The map error.
        source: crate::Error,
    },
    /// A content-addressed store failed.
    #[snafu(context(false), display("{source}"))]
    Cas {
        /// The store error.
        source: covalence_cas_trait::Error,
    },
    /// The local SQLite pack could not complete the operation.
    #[snafu(context(false), display("SQLite pack: {source}"))]
    Sqlite {
        /// The SQLite error.
        source: covalence_lib_sqlite::Error,
    },
    /// The pack file or its writer lock could not be opened.
    #[snafu(context(false), display("open or lock SQLite pack: {source}"))]
    Io {
        /// The filesystem error.
        source: std::io::Error,
    },
    /// The root is outside the head and the set of currently held pins.
    #[snafu(display("root {root} is neither live nor pinned in this map"))]
    Unpinned {
        /// The requested root.
        root: Cid<Bdasl>,
    },
    /// A checked block expected in a closure is missing.
    #[snafu(display("closure block {cid} is missing"))]
    Missing {
        /// The absent block.
        cid: Cid,
    },
    /// A node or its value link violates the byte map schema.
    #[snafu(display("invalid byte map node or value link at {cid}"))]
    InvalidBlock {
        /// The invalid node or link.
        cid: Cid,
    },
    /// The requested depth is unsupported or differs from the on-disk setting.
    #[snafu(display("invalid delta depth {depth}, stored setting: {stored:?} (allowed: 0–16)"))]
    DeltaDepth {
        /// The requested maximum.
        depth: u8,
        /// The previously configured maximum, if available.
        stored: Option<u8>,
    },
    /// The SQLite pack contains an invalid block.
    #[snafu(display("pack block {cid}: {reason}"))]
    PackBlock {
        /// The block whose reconstruction failed.
        cid: Blake3,
        /// The failure in the block or its base.
        reason: &'static str,
    },
    /// The promotion receipt could not be encoded or validated as BDASL.
    #[snafu(context(false), display("preparing promotion receipt: {source}"))]
    Encode {
        /// The encoding or validation error.
        source: covalence_lib_dasl::Error,
    },
    /// A promotion count or timestamp exceeds the receipt's integer format.
    #[snafu(display("promotion measurement does not fit the receipt format"))]
    ReceiptLimit,
    /// The remote acknowledged a block under an unexpected digest.
    #[snafu(display("remote stored {cid} under a different digest"))]
    RemoteRekeyed {
        /// The expected block.
        cid: Cid,
    },
}

pub(super) fn cas_error(source: Error) -> covalence_cas_trait::Error {
    covalence_cas_trait::Error::Backend {
        source: Box::new(source),
    }
}

enum Backend {
    Memory(MemoryCas),
    Pack(Box<Pack>),
}

impl Backend {
    fn get(&self, cid: &Cid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
        match self {
            Self::Memory(store) => Get::get_unchecked(store, cid),
            Self::Pack(pack) => pack.get(cid).map_err(cas_error),
        }
    }

    fn commit(&self, blocks: Vec<PendingBlock>, head: Option<Cid<Bdasl>>) -> Result<(), Error> {
        match self {
            Self::Memory(store) => {
                for block in blocks {
                    Put::<Blake3>::put(store, block.bytes)?;
                }
                Ok(())
            }
            Self::Pack(pack) => pack.commit(blocks, head),
        }
    }
}

#[derive(Default)]
struct Pending {
    blocks: Vec<PendingBlock>,
    index: HashMap<Blake3, usize>,
}

// The builder sees the old CAS and writes into a per-commit overlay. No
// speculative node or value reaches the persistent store until build succeeds.
struct Staged {
    store: Arc<Backend>,
    pending: Mutex<Pending>,
}

impl Staged {
    fn new(store: Arc<Backend>) -> Self {
        Self {
            store,
            pending: Mutex::default(),
        }
    }

    fn stage(&self, bytes: Bytes, node: bool) -> Blake3 {
        let cid = Blake3::of(&bytes);
        let mut pending = self.pending.lock().unwrap();
        let next = pending.blocks.len();
        let slot = *pending.index.entry(cid).or_insert(next);
        if slot == next {
            pending.blocks.push(PendingBlock { cid, bytes, node });
        } else if node {
            pending.blocks[slot].node = true;
        }
        cid
    }

    fn commit(&self, head: Option<Cid<Bdasl>>) -> Result<(), Error> {
        let pending = std::mem::take(&mut *self.pending.lock().unwrap());
        self.store.commit(pending.blocks, head)
    }
}

impl Get for Staged {
    fn get_unchecked(&self, cid: &Cid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
        if let Some(raw) = cid.raw_blake3() {
            let pending = self.pending.lock().unwrap();
            if let Some(&slot) = pending.index.get(&raw) {
                return Ok(Some(pending.blocks[slot].bytes.clone()));
            }
        }
        self.store.get(cid)
    }
}

impl Put for Staged {
    fn put(&self, bytes: Bytes) -> Result<Cid, covalence_cas_trait::Error> {
        Ok(self.stage(bytes, true).into())
    }
}

impl AsyncGet for Staged {
    fn aget_unchecked<'a>(&'a self, cid: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(cid))
    }
}

impl AsyncPut for Staged {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for Staged {}

struct ReadCas(Arc<Backend>);

impl Get for ReadCas {
    fn get_unchecked(&self, cid: &Cid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
        self.0.get(cid)
    }
}

impl Put for ReadCas {
    fn put(&self, _: Bytes) -> Result<Cid, covalence_cas_trait::Error> {
        Err(covalence_cas_trait::Op::Put.unsupported())
    }
}

impl AsyncGet for ReadCas {
    fn aget_unchecked<'a>(&'a self, cid: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(cid))
    }
}

impl AsyncPut for ReadCas {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for ReadCas {}

struct Roots {
    head: Cid<Bdasl>,
    pins: HashMap<Cid<Bdasl>, usize>,
}

struct Inner {
    store: Arc<Backend>,
    reader: Arc<ReadCas>,
    roots: Mutex<Roots>,
    writer: Mutex<()>,
    writer_cache: Arc<Cache<LexiconLayout>>,
}

/// A single-writer byte map with immutable, reference-counted snapshot pins.
///
/// Keys and values may contain arbitrary bytes, including empty strings.
pub struct LiveKv(Arc<Inner>);

impl LiveKv {
    /// Create an empty byte map backed by an owned in-memory CAS.
    pub fn memory() -> Result<Self, Error> {
        Self::start(Backend::Memory(MemoryCas::default()), None)
    }

    /// Open or create a durable, exclusively owned SQLite-backed map.
    ///
    /// Set `max_delta_depth` to 0 to store all nodes whole, or 1 through 16
    /// to limit reconstruction. Reopen with the original setting. Keep the
    /// database and its SQLite sidecars together, and use this API for writes.
    pub fn open(path: impl AsRef<Path>, max_delta_depth: u8) -> Result<Self, Error> {
        let (pack, root) = Pack::open(path.as_ref(), max_delta_depth)?;
        Self::start(Backend::Pack(Box::new(pack)), root)
    }

    fn start(store: Backend, root: Option<Cid<Bdasl>>) -> Result<Self, Error> {
        let store = Arc::new(store);
        let head = match root {
            Some(root) => root,
            None => {
                let staged = Arc::new(Staged::new(store.clone()));
                let root = Map::empty(staged.clone())?.root();
                staged.commit(Some(root))?;
                root
            }
        };
        let reader = Arc::new(ReadCas(store.clone()));
        let writer_cache = Arc::new(Cache::read_through());
        Ok(Self(Arc::new(Inner {
            store,
            reader,
            roots: Mutex::new(Roots {
                head,
                pins: HashMap::new(),
            }),
            writer: Mutex::default(),
            writer_cache,
        })))
    }

    /// Insert or replace a value and return the committed live root.
    pub fn put(&self, key: Bytes, value: Bytes) -> Result<Cid<Bdasl>, Error> {
        self.apply([Mutation::Put(key, value)])
    }

    /// Delete a key if present and return the committed live root.
    pub fn delete(&self, key: Bytes) -> Result<Cid<Bdasl>, Error> {
        self.apply([Mutation::Delete(key)])
    }

    /// Atomically apply a batch and return the committed live root.
    ///
    /// The last mutation of each key in the batch wins.
    pub fn apply(
        &self,
        mutations: impl IntoIterator<Item = Mutation>,
    ) -> Result<Cid<Bdasl>, Error> {
        let mutations = collect(mutations);
        let _writer = self.0.writer.lock().unwrap();
        let base = self.0.roots.lock().unwrap().head;
        let root = self.write(base, mutations, true)?;
        self.0.roots.lock().unwrap().head = root;
        Ok(root)
    }

    /// Apply a batch to a snapshot of this map and pin the divergent root.
    pub fn fork(
        &self,
        base: &SnapshotPin,
        mutations: impl IntoIterator<Item = Mutation>,
    ) -> Result<SnapshotPin, Error> {
        if !Arc::ptr_eq(&self.0, &base.lease.owner) {
            return Err(Error::Unpinned { root: base.root() });
        }
        let mutations = collect(mutations);
        let _writer = self.0.writer.lock().unwrap();
        let root = self.write(base.root(), mutations, false)?;
        Ok(self.acquire(&mut self.0.roots.lock().unwrap(), root))
    }

    fn write(
        &self,
        base: Cid<Bdasl>,
        mutations: BTreeMap<Bytes, Option<Bytes>>,
        advance: bool,
    ) -> Result<Cid<Bdasl>, Error> {
        if mutations.is_empty() {
            return Ok(base);
        }
        let staged = Arc::new(Staged::new(self.0.store.clone()));
        let edits = mutations.into_iter().map(|(key, value)| match value {
            Some(bytes) => Edit::Insert(key, Value::Link(staged.stage(bytes, false).into())),
            None => Edit::Remove(key),
        });
        let map = Map {
            cas: staged.clone(),
            cache: self.0.writer_cache.clone(),
            root: base,
        };
        let root = map.apply(edits)?.root();
        if root != base {
            staged.commit(advance.then_some(root))?;
        }
        Ok(root)
    }

    /// Pin the exact live root at the time of the call, without store I/O.
    pub fn snapshot(&self) -> SnapshotPin {
        let mut roots = self.0.roots.lock().unwrap();
        let head = roots.head;
        self.acquire(&mut roots, head)
    }

    /// Acquire a pin for the current head or a root that still has a pin.
    pub fn pin(&self, root: Cid<Bdasl>) -> Result<SnapshotPin, Error> {
        let mut roots = self.0.roots.lock().unwrap();
        if roots.head != root && !roots.pins.contains_key(&root) {
            return Err(Error::Unpinned { root });
        }
        Ok(self.acquire(&mut roots, root))
    }

    fn acquire(&self, roots: &mut Roots, root: Cid<Bdasl>) -> SnapshotPin {
        *roots.pins.entry(root).or_default() += 1;
        SnapshotPin {
            map: Map::open_read_through(self.0.reader.clone(), root),
            lease: Arc::new(Lease {
                owner: self.0.clone(),
                root,
            }),
        }
    }

    /// Read the value at the current head.
    pub fn get(&self, key: &[u8]) -> Result<Option<Bytes>, Error> {
        self.snapshot().get(key)
    }

    /// Read a key at a live or pinned root, holding a pin for the read.
    pub fn get_at(&self, root: Cid<Bdasl>, key: &[u8]) -> Result<Option<Bytes>, Error> {
        self.pin(root)?.get(key)
    }

    /// Read a range at a live or pinned root, holding a pin through the scan.
    pub fn scan_at(
        &self,
        root: Cid<Bdasl>,
        range: impl RangeBounds<[u8]>,
    ) -> Result<Vec<(Bytes, Bytes)>, Error> {
        self.pin(root)?.scan(range)
    }

    /// Remove unreachable blocks and return the number physically removed.
    ///
    /// A pinned root remains protected through its last reader. Deltas whose
    /// bases would be removed are materialized before the deletion commits.
    pub fn gc(&self) -> Result<usize, Error> {
        let _writer = self.0.writer.lock().unwrap();
        let roots: Vec<_> = {
            let roots = self.0.roots.lock().unwrap();
            roots.pins.keys().copied().chain([roots.head]).collect()
        };
        let mut walk = Closure::new(&*self.0.reader, roots);
        let mut keep = HashSet::new();
        while let Some((cid, _)) = walk.next_block()? {
            keep.insert(cid.raw_blake3().expect("byte map uses BLAKE3"));
        }
        match &*self.0.store {
            Backend::Memory(store) => Ok(store.retain(&keep)),
            Backend::Pack(pack) => pack.retain(&keep),
        }
    }

    /// Read physical block accounting and reconstruction counters for a SQLite pack.
    ///
    /// An in-memory map returns `None`. Counters start at zero on each open.
    pub fn pack_stats(&self) -> Result<Option<PackStats>, Error> {
        match &*self.0.store {
            Backend::Memory(_) => Ok(None),
            Backend::Pack(pack) => pack.stats().map(Some),
        }
    }

    /// Repack SQLite rows into a new physical B-tree while preserving their CIDs.
    ///
    /// An in-memory map returns `None`. Use [`Self::gc`] to discard unreachable blocks.
    pub fn compact(&self) -> Result<Option<Compaction>, Error> {
        let _writer = self.0.writer.lock().unwrap();
        match &*self.0.store {
            Backend::Memory(_) => Ok(None),
            Backend::Pack(pack) => pack.compact().map(Some),
        }
    }

    /// Upload the missing closure of a live or pinned root and persist a receipt.
    ///
    /// The target controls its durability boundary and subsequent retention.
    pub fn promote(
        &self,
        root: Cid<Bdasl>,
        remote: &(impl PromotionTarget + ?Sized),
    ) -> Result<PromotionReceipt, Error> {
        let pin = self.pin(root)?;
        promotion::promote(&pin, remote)
    }
}

fn collect(mutations: impl IntoIterator<Item = Mutation>) -> BTreeMap<Bytes, Option<Bytes>> {
    mutations
        .into_iter()
        .map(|mutation| match mutation {
            Mutation::Put(key, value) => (key, Some(value)),
            Mutation::Delete(key) => (key, None),
        })
        .collect()
}

struct Lease {
    owner: Arc<Inner>,
    root: Cid<Bdasl>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut roots = self.owner.roots.lock().unwrap();
        let count = roots.pins.get_mut(&self.root).expect("registered lease");
        *count -= 1;
        if *count == 0 {
            roots.pins.remove(&self.root);
        }
    }
}

/// An immutable root and its process-local retention lease.
///
/// Clones share a lease. Dropping the last clone releases that lease.
#[derive(Clone)]
pub struct SnapshotPin {
    map: Map,
    lease: Arc<Lease>,
}

impl SnapshotPin {
    /// Return the pinned root's local content identifier.
    pub fn root(&self) -> Cid<Bdasl> {
        self.lease.root
    }

    /// Read a value from this pinned root.
    pub fn get(&self, key: &[u8]) -> Result<Option<Bytes>, Error> {
        let value = self.map.get(key)?;
        value.map(|value| self.value(&value)).transpose()
    }

    /// Read the entries in a byte-key range, in ascending key order.
    pub fn scan(&self, range: impl RangeBounds<[u8]>) -> Result<Vec<(Bytes, Bytes)>, Error> {
        self.map
            .range(range)?
            .map(|entry| {
                let (key, value) = entry?;
                Ok((key, self.value(&value)?))
            })
            .collect()
    }

    fn value(&self, value: &Value) -> Result<Bytes, Error> {
        let cid = value_link(value, self.root().into())?;
        checked(&*self.lease.owner.reader, cid)
    }
}

fn value_link(value: &Value, node: Cid) -> Result<Cid, Error> {
    match value {
        Value::Link(cid) if Blake3::try_from(*cid).is_ok() => Ok((*cid).into()),
        _ => Err(Error::InvalidBlock { cid: node }),
    }
}

fn checked(store: &dyn Cas, cid: Cid) -> Result<Bytes, Error> {
    Ok(store
        .get_fact(&cid)?
        .ok_or(Error::Missing { cid })?
        .bytes()
        .clone())
}

// The stack distinguishes discovery from emission so promotion uploads children
// before parents. The seen set uses typed CIDs because a byte value can contain
// the exact encoding of a node while having no outgoing edges of its own.
struct Closure<'a> {
    store: &'a dyn Cas,
    stack: Vec<(Cid, Option<Bytes>)>,
    seen: HashSet<Cid>,
}

impl<'a> Closure<'a> {
    fn new(store: &'a dyn Cas, roots: impl IntoIterator<Item = Cid<Bdasl>>) -> Self {
        Self {
            store,
            stack: roots.into_iter().map(|root| (root.into(), None)).collect(),
            seen: HashSet::new(),
        }
    }

    fn next_block(&mut self) -> Result<Option<(Cid, Bytes)>, Error> {
        while let Some((cid, ready)) = self.stack.pop() {
            if let Some(bytes) = ready {
                return Ok(Some((cid, bytes)));
            }
            if !self.seen.insert(cid) {
                continue;
            }
            let bytes = checked(self.store, cid)?;
            if Blake3::try_from(cid).is_ok() {
                return Ok(Some((cid, bytes)));
            }
            let node = decode::<LexiconLayout>(&bytes).ok_or(Error::InvalidBlock { cid })?;
            self.stack.push((cid, Some(bytes)));
            match node {
                Node::Leaf(entries) => {
                    for (_, value) in entries.iter().rev() {
                        self.stack.push((value_link(value, cid)?, None));
                    }
                }
                Node::Branch(children) => {
                    for child in children.iter().rev() {
                        self.stack.push((child.cid.into(), None));
                    }
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests;
