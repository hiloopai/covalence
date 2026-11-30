//! Storage lifetime scopes for a CAS.

use std::{
    collections::{HashSet, VecDeque},
    io::{Read, Write},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use covalence_lib_cid::{Blake3, Cid, Codec, Fact};
use covalence_lib_dasl::{Event, Value};
use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::Snafu;

use crate::{AsyncGet, AsyncPut, Cas, CasFuture, Error, Get, Op, Put, ready};

/// A scope identifier local to one store.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ArenaId(i64);

impl ArenaId {
    /// The permanent, unscoped store.
    pub const ROOT: Self = Self(0);

    /// Decode a store-local identifier, such as one saved before reopening SQLite.
    pub const fn new(id: i64) -> Option<Self> {
        if id < 0 { None } else { Some(Self(id)) }
    }

    /// The store-local number to save for reopening.
    pub const fn number(self) -> i64 {
        self.0
    }
}

/// When a scope releases ordinary write claims.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum RetentionPolicy {
    /// Keep ordinary claims until close, then sweep.
    #[default]
    RetainAll,
    /// Release ordinary claims on each sweep and on close.
    PinOnly,
    /// Release claims this long after the last write, during a sweep.
    Ttl {
        /// Claim lifetime in milliseconds on the store's wall clock.
        milliseconds: u64,
    },
    /// On sweep, release oldest ordinary claims until within the byte budget.
    ///
    /// The budget counts logical payload bytes of distinct write claims in
    /// this scope. Pins and readers independently protect their closures.
    Quota {
        /// Maximum logical payload bytes in ordinary claims after sweeping.
        bytes: u64,
    },
    /// Keep ordinary claims until close and defer physical reclamation.
    ExplicitSweep,
    /// On close, atomically move ordinary claims to the parent.
    ///
    /// These become ordinary claims under the parent's policy. Use
    /// [promotion](Cas::promote) for a root that must survive that policy.
    PromoteOnClose,
}

/// Options for a new arena.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArenaOptions {
    /// How the store collects ordinary write claims.
    pub policy: RetentionPolicy,
    /// A DASL hint for the store, limited to 4 KiB when encoded.
    pub meta: Value,
}

impl Default for ArenaOptions {
    fn default() -> Self {
        Self {
            policy: RetentionPolicy::RetainAll,
            meta: Value::Null,
        }
    }
}

/// Recorded state of a collecting scope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArenaInfo {
    /// This scope's store-local identifier.
    pub id: ArenaId,
    /// The scope it was created on, if any.
    pub parent: Option<ArenaId>,
    /// The options recorded when the scope was created.
    pub options: ArenaOptions,
    /// Whether the scope has been closed to writes.
    pub closed: bool,
}

/// Physical blocks and payload bytes removed by one operation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reclaimed {
    /// The number of distinct payloads removed.
    pub blocks: u64,
    /// The sum of their payload lengths.
    pub bytes: u64,
}

/// A failure to change an arena or retain a closure.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum ArenaError {
    /// The scope is unknown or belongs to another parent.
    #[snafu(display("unknown arena {id:?} for this parent"))]
    Unknown {
        /// The requested scope.
        id: ArenaId,
    },
    /// The operation needs an open scope.
    #[snafu(display("arena {id:?} is closed"))]
    Closed {
        /// The closed scope.
        id: ArenaId,
    },
    /// Close the children before closing this scope.
    #[snafu(display("arena {id:?} has open children"))]
    OpenChildren {
        /// The scope with open children.
        id: ArenaId,
    },
    /// The closure could not be retained because a block was missing.
    #[snafu(display("missing arena closure block {key}"))]
    Missing {
        /// The missing block.
        key: Cid,
    },
    /// The closure or metadata exceeded an arena limit.
    #[snafu(display("arena limit exceeded: {what}"))]
    Limit {
        /// The limit that was exceeded.
        what: &'static str,
    },
    /// A DASL value could not be encoded or decoded.
    #[snafu(context(false), display("{source}"))]
    Dasl {
        /// The DASL failure.
        source: covalence_lib_dasl::Error,
    },
}

impl From<ArenaError> for Error {
    fn from(error: ArenaError) -> Self {
        Self::Arena {
            source: Box::new(error),
        }
    }
}

/// Holds a checked closure in the store until released.
///
/// The guard can outlive closure of the scope that issued it. Read through
/// that scope or any view of the same store while holding the guard.
pub struct ArenaReader<'a> {
    storage: &'a dyn ArenaStorage,
    id: Option<i64>,
}

impl<'a> ArenaReader<'a> {
    pub(crate) fn new(
        storage: &'a dyn ArenaStorage,
        scope: ArenaId,
        root: &Cid,
    ) -> Result<Self, Error> {
        Ok(Self {
            storage,
            id: Some(storage.hold(scope, root)?),
        })
    }

    /// Release the guard, reporting storage errors.
    ///
    /// Dropping a guard also attempts to release it.
    pub fn release(mut self) -> Result<(), Error> {
        self.release_inner()
    }

    fn release_inner(&mut self) -> Result<(), Error> {
        if let Some(id) = self.id {
            self.storage.release(id)?;
            self.id = None;
        }
        Ok(())
    }
}

impl Drop for ArenaReader<'_> {
    fn drop(&mut self) {
        let _ = self.release_inner();
    }
}

/// The storage operations behind a collecting CAS implementation.
#[doc(hidden)]
pub trait ArenaStorage: Send + Sync {
    /// Register a new child of an open scope.
    fn create(&self, parent: ArenaId, options: ArenaOptions) -> Result<ArenaId, Error>;
    /// Read persisted options and lifecycle state.
    fn describe(&self, id: ArenaId) -> Result<ArenaInfo, Error>;
    /// Store a fact and register its write claim atomically.
    fn put_in(&self, id: ArenaId, fact: Fact) -> Result<Cid, Error>;
    /// Release an ordinary write claim.
    fn delete_in(&self, id: ArenaId, key: &Cid) -> Result<bool, Error>;
    /// Close a scope and apply its close policy.
    fn close_scope(&self, id: ArenaId) -> Result<Reclaimed, Error>;
    /// Apply one scope policy and collect unclaimed blocks.
    fn sweep(&self, id: ArenaId) -> Result<Reclaimed, Error>;
    /// Pin a checked closure in this scope or its parent.
    fn pin_root(&self, id: ArenaId, root: &Cid, promote: bool) -> Result<(), Error>;
    /// Release one root pin.
    fn unpin_root(&self, id: ArenaId, root: &Cid) -> Result<bool, Error>;
    /// Acquire an independent checked reader claim.
    fn hold(&self, id: ArenaId, root: &Cid) -> Result<i64, Error>;
    /// Release an independent reader claim.
    fn release(&self, reader: i64) -> Result<(), Error>;
}

/// A CAS view whose writes are attributed to one storage lifetime.
pub struct ArenaScope {
    parent: Arc<dyn Cas>,
    id: Option<ArenaId>,
}

impl ArenaScope {
    /// Create a child scope on a shared CAS.
    ///
    /// A store without collection returns a forwarding view. Use
    /// [`Cas::collects_arenas`] to distinguish collecting stores.
    pub fn create(parent: Arc<dyn Cas>, options: ArenaOptions) -> Result<Self, Error> {
        let id = parent
            .arena_storage()
            .map(|storage| storage.create(parent.arena_id().unwrap_or(ArenaId::ROOT), options))
            .transpose()?;
        Ok(Self { parent, id })
    }

    /// Reopen a recorded direct child, including one that has closed.
    pub fn open(parent: Arc<dyn Cas>, id: ArenaId) -> Result<Self, Error> {
        let storage = parent
            .arena_storage()
            .ok_or_else(|| Op::ArenaInfo.unsupported())?;
        let parent_id = parent.arena_id().unwrap_or(ArenaId::ROOT);
        if storage.describe(id)?.parent != Some(parent_id) {
            return Err(ArenaError::Unknown { id }.into());
        }
        Ok(Self {
            parent,
            id: Some(id),
        })
    }
}

impl dyn Cas {
    /// Create a child CAS with store-wide reads and scope-specific writes.
    ///
    /// The scope stays open until explicitly closed. See [`ArenaScope::create`].
    pub fn arena(self: &Arc<Self>, options: ArenaOptions) -> Result<Arc<dyn Cas>, Error> {
        Ok(ArenaScope::create(self.clone(), options)?.into_dyn())
    }

    /// Reopen a recorded direct child of this CAS.
    pub fn open_arena(self: &Arc<Self>, id: ArenaId) -> Result<Arc<dyn Cas>, Error> {
        Ok(ArenaScope::open(self.clone(), id)?.into_dyn())
    }
}

impl Get for ArenaScope {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        self.parent.get_unchecked(key)
    }
    fn size_unchecked(&self, key: &Cid) -> Result<Option<u64>, Error> {
        self.parent.size_unchecked(key)
    }
    fn get_range_unchecked(&self, key: &Cid, start: u64, len: u64) -> Result<Option<Bytes>, Error> {
        self.parent.get_range_unchecked(key, start, len)
    }
    fn get(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        self.parent.get(key)
    }
    fn size(&self, key: &Cid) -> Result<Option<u64>, Error> {
        self.parent.size(key)
    }
    fn get_range(&self, key: &Cid, start: u64, len: u64) -> Result<Option<Bytes>, Error> {
        self.parent.get_range(key, start, len)
    }
    fn get_fact_unchecked(&self, key: &Cid) -> Result<Option<Fact>, Error> {
        self.parent.get_fact_unchecked(key)
    }
    fn get_retained_fact(&self, key: &Cid, max_bytes: usize) -> Result<Option<Fact>, Error> {
        self.parent.get_retained_fact(key, max_bytes)
    }
}

impl AsyncGet for ArenaScope {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        self.parent.aget_unchecked(key)
    }
    fn asize_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<u64>> {
        self.parent.asize_unchecked(key)
    }
    fn aget_range_unchecked<'a>(
        &'a self,
        key: &'a Cid,
        start: u64,
        len: u64,
    ) -> CasFuture<'a, Option<Bytes>> {
        self.parent.aget_range_unchecked(key, start, len)
    }
    fn aget<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        self.parent.aget(key)
    }
    fn asize<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<u64>> {
        self.parent.asize(key)
    }
    fn aget_range<'a>(
        &'a self,
        key: &'a Cid,
        start: u64,
        len: u64,
    ) -> CasFuture<'a, Option<Bytes>> {
        self.parent.aget_range(key, start, len)
    }
    fn aget_fact_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Fact>> {
        self.parent.aget_fact_unchecked(key)
    }
}

impl Put for ArenaScope {
    fn put(&self, bytes: Bytes) -> Result<Cid, Error> {
        match (self.id, self.arena_storage()) {
            (Some(id), Some(storage)) => storage.put_in(id, Fact::<Blake3>::of(bytes).widen()),
            _ => self.parent.put(bytes),
        }
    }

    fn put_fact(&self, fact: Fact) -> Result<Cid, Error> {
        match (self.id, self.arena_storage()) {
            (Some(id), Some(storage)) => storage.put_in(id, fact),
            _ => self.parent.put_fact(fact),
        }
    }
}

impl AsyncPut for ArenaScope {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        if self.id.is_some() {
            ready(self.put(bytes))
        } else {
            self.parent.aput(bytes)
        }
    }

    fn aput_fact(&self, fact: Fact) -> CasFuture<'_, Cid> {
        if self.id.is_some() {
            ready(self.put_fact(fact))
        } else {
            self.parent.aput_fact(fact)
        }
    }
}

impl Cas for ArenaScope {
    fn arena_storage(&self) -> Option<&dyn ArenaStorage> {
        self.parent.arena_storage()
    }
    fn arena_id(&self) -> Option<ArenaId> {
        self.id
    }
    fn parent(&self) -> Option<Arc<dyn Cas>> {
        Some(self.parent.clone())
    }
    fn has(&self, key: &Cid) -> Result<bool, Error> {
        self.parent.has(key)
    }
    fn missing(&self, keys: &[Cid]) -> Result<Vec<Cid>, Error> {
        self.parent.missing(keys)
    }
    fn info(&self) -> Result<Value, Error> {
        self.parent.info()
    }
    fn stats(&self) -> Result<Value, Error> {
        self.parent.stats()
    }
    fn put_from(&self, cid: Blake3, reader: &mut dyn Read, len: u64) -> Result<Cid, Error> {
        if self.id.is_none() {
            return self.parent.put_from(cid, reader, len);
        }
        crate::put_from(self, cid, reader, len)
    }
    fn get_to(&self, key: &Cid, writer: &mut dyn Write) -> Result<Option<u64>, Error> {
        self.parent.get_to(key, writer)
    }
}

/// Store implementation helpers.
#[doc(hidden)]
pub mod storage {
    use super::*;

    /// Encode the DASL metadata within the arena metadata limit.
    pub fn encode_meta(meta: &Value) -> Result<Vec<u8>, Error> {
        let bytes = meta.encode().map_err(ArenaError::from)?;
        if bytes.len() > 4096 {
            return Err(ArenaError::Limit {
                what: "encoded metadata bytes",
            }
            .into());
        }
        Ok(bytes)
    }

    /// Return Unix time in milliseconds, clamped to the stored range.
    pub fn now() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .try_into()
            .unwrap_or(i64::MAX)
    }

    /// Compute a claim deadline for a TTL policy.
    pub fn deadline(policy: RetentionPolicy) -> Option<i64> {
        match policy {
            RetentionPolicy::Ttl { milliseconds } => {
                Some(now().saturating_add(i64::try_from(milliseconds).unwrap_or(i64::MAX)))
            }
            _ => None,
        }
    }

    /// Walk and verify a root closure, returning its distinct storage keys.
    pub fn closure<T: Eq + std::hash::Hash>(
        root: &Cid,
        mut fetch: impl FnMut(&Cid) -> Result<Option<(T, Bytes)>, Error>,
    ) -> Result<HashSet<T>, Error> {
        // Keep codec in the visit key. The same payload can appear as both
        // raw bytes and a DRISL node, with different traversal semantics.
        const MAX_KEYS: usize = 1 << 20;
        const MAX_BYTES: u64 = 1 << 30;
        let mut visited = HashSet::from([*root]);
        let mut pending = VecDeque::from([*root]);
        let mut blocks = HashSet::new();
        let mut total = 0;
        while let Some(key) = pending.pop_front() {
            let (id, bytes) = fetch(&key)?.ok_or(ArenaError::Missing { key })?;
            total += bytes.len() as u64;
            if total > MAX_BYTES {
                return Err(ArenaError::Limit {
                    what: "closure bytes",
                }
                .into());
            }
            let fact = Fact::new(key, bytes)?;
            if Codec::from_code(key.codec()) == Some(Codec::Drisl) {
                let value = Value::from_fact(&fact).map_err(ArenaError::from)?;
                for event in value.events() {
                    if let Event::Link(child) = event
                        && visited.insert(child.into())
                    {
                        if visited.len() > MAX_KEYS {
                            return Err(ArenaError::Limit {
                                what: "closure keys",
                            }
                            .into());
                        }
                        pending.push_back(child.into());
                    }
                }
            }
            blocks.insert(id);
        }
        Ok(blocks)
    }
}
