//! The content-addressed storage traits.
//!
//! A content-addressed store (CAS) keeps blocks of bytes under keys computed
//! from the bytes. Keys are usually [CIDs](https://dasl.ing/cid.html): a CID
//! names a hash function, the hash's digest of the bytes, and a codec saying
//! how to read them. A [`Fact`] is bytes checked to hash to a CID's digest.
//!
//! - [DASL](https://dasl.ing/) (Data-Addressed Structures & Links) is a small
//!   set of specs for content-addressed data: CIDs, and DRISL for structured
//!   values. A DASL value here is null, a boolean, an integer, bytes, a
//!   string, a list, a map with string keys, or a CID link.
//! - [DRISL](https://dasl.ing/drisl.html) is DASL's deterministic CBOR
//!   encoding, so equal values encode to equal bytes and get equal CIDs.
//!
//! Each operation is its own trait, generic over the key type, so a store can
//! answer several key types:
//!
//! - [`Get`] and [`Put`] are sync; [`AsyncGet`] and [`AsyncPut`] are their
//!   async twins. As in Python, each async method is its sync name prefixed
//!   with `a`: `get` and `aget`, `put` and `aput`.
//! - [`Cas`] combines them over [`Cid`]. Hold a store as `Arc<dyn Cas>` (or
//!   take `&dyn Cas`) rather than being generic; [`Cas::into_dyn`] makes one.
//! - [`Cas::info`] and [`Cas::stats`] describe a store, for debugging, as a
//!   DASL value.
//! - Stores live in their own crates, such as `covalence-cas-memory`.
//!
//! Reads come at three levels:
//!
//! - `get_unchecked`: the fast path; the store need not check its answer.
//! - `get`: what the store vouches for. Checking means different things for
//!   different stores (a table of facts needs none, a remote store hashes), so
//!   stores override it; by default it is `get_unchecked`.
//! - `get_fact`, in [`GetExt`]: always checked, and cannot be overridden. It
//!   checks that the store's [`Fact`] has the key's hash and digest, then
//!   returns it under exactly the key asked for. A fact proves only the hash
//!   and digest; the codec says how to read the bytes, so asking for a DRISL
//!   CID gives a fact for that DRISL CID, however the store keeps the bytes.
//!
//! [`AsyncGet`] and [`AsyncGetExt`] mirror these.
//!
//! Sizes and byte ranges come at the first two levels, as `size_unchecked`
//! and `get_range_unchecked`, and `size` and `get_range`. By default they
//! fetch the whole value and measure or slice it; stores with native ranges
//! override them. Nothing in these traits checks a size or a range against
//! its key, as `get_fact` checks bytes.
//!
//! [`Cas::put_from`] and [`Cas::get_to`] move a block between the store and a
//! reader or writer, checked; by default they hold it in memory, and stores
//! that can stream override them. Readers and writers block, so their async
//! counterparts, [`Cas::aput_from`] and [`Cas::aget_stream`], move a
//! [`ByteStream`] of chunks instead; by default they return
//! [`Error::Unsupported`] rather than hold the block in memory.
//!
//! Futures and streams are `Send`, and stores `Send` and `Sync`, except on
//! `wasm32`, where stores backed by JavaScript are neither (see
//! [`MaybeSend`]).
//!
//! Storage scopes track write lifetimes and keep reads store-wide. Open an
//! scope on a shared store with [`ScopedCas::create`] or the equivalent
//! `store.scope(options)` method. Memory and SQLite can collect blocks
//! after scopes release their claims. Other stores can forward scope I/O.
//! Pinning follows DRISL links and verifies the bytes of every block.
//!
//! A store needs only `get_unchecked`, `aget_unchecked`, `put` and `aput`;
//! the defaults supply the rest. Here a store answers with corrupted bytes:
//! `get` passes them on, as it does by default, but `get_fact` catches them.
//!
//! ```
//! use std::{collections::HashMap, sync::RwLock};
//!
//! use covalence_cas_trait::{
//!     AsyncGet, AsyncPut, Cas, CasFuture, Error, Get, GetExt, Put, ready,
//! };
//! use covalence_lib_cid::{Blake3, Cid};
//! use covalence_lib_data::Bytes;
//!
//! #[derive(Default)]
//! struct Map(RwLock<HashMap<Cid, Bytes>>);
//!
//! impl Get for Map {
//!     fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
//!         Ok(self.0.read().unwrap().get(key).cloned())
//!     }
//! }
//! impl AsyncGet for Map {
//!     fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
//!         ready(self.get_unchecked(key))
//!     }
//! }
//! impl Put for Map {
//!     fn put(&self, bytes: Bytes) -> Result<Cid, Error> {
//!         let key = Blake3::of(&bytes).into();
//!         self.0.write().unwrap().insert(key, bytes);
//!         Ok(key)
//!     }
//! }
//! impl AsyncPut for Map {
//!     fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
//!         ready(self.put(bytes))
//!     }
//! }
//! impl Cas for Map {}
//!
//! let store = Map::default();
//! let cid = store.put("hello".into())?;
//! assert_eq!(store.size(&cid)?, Some(5));
//! assert_eq!(store.get_range(&cid, 1, 3)?.unwrap(), "ell");
//! assert_eq!(store.get_fact(&cid)?.unwrap().bytes(), "hello");
//!
//! store.0.write().unwrap().insert(cid, "jello".into());
//! assert_eq!(store.get(&cid)?.unwrap(), "jello");
//! assert!(matches!(store.get_fact(&cid), Err(Error::Check { .. })));
//! # Ok::<(), Error>(())
//! ```
#![deny(missing_docs)]

use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
    pin::Pin,
    sync::Arc,
};

use covalence_lib_cid::{Bdasl, Blake3, Cid, CidFormat, Claim, Codec, Fact};
use covalence_lib_dasl::{DecodeProfile, Value};
use covalence_lib_data::{ByteStream, Bytes, MaybeSend, MaybeSync};
use covalence_lib_error::{
    BoxError,
    snafu::{Snafu, ensure},
};

mod scope;
pub use scope::{
    Reclaimed, RetentionPolicy, ScopeError, ScopeId, ScopeInfo, ScopeOptions, ScopeReader,
    ScopedCas,
};
#[doc(hidden)]
pub use scope::{ScopeStorage, storage as scope_storage};

/// The future an async store method returns: `Send`, except on `wasm32`.
#[cfg(not(target_arch = "wasm32"))]
pub type CasFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, Error>> + Send + 'a>>;

/// The future an async store method returns: `Send`, except on `wasm32`.
#[cfg(target_arch = "wasm32")]
pub type CasFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, Error>> + 'a>>;

/// A [`CasFuture`] already holding `result`.
pub fn ready<'a, T: MaybeSend + 'a>(result: Result<T, Error>) -> CasFuture<'a, T> {
    Box::pin(std::future::ready(result))
}

/// A DASL map from `entries`, for [`Cas::info`] and [`Cas::stats`].
pub fn map<const N: usize>(entries: [(&str, Value); N]) -> Value {
    Value::Map(BTreeMap::from(
        entries.map(|(key, value)| (key.into(), value)),
    ))
}

/// A key stores can be asked for.
pub trait Key: Claim<Error = covalence_lib_cid::Error> + Clone + MaybeSend + MaybeSync {
    /// Whether a fact for `self` also proves `key` (for CIDs: the same hash
    /// and digest).
    fn same_multihash(&self, key: &Self) -> bool;

    /// `fact`, which proves `self`, relabelled as a fact for `self` (for
    /// CIDs: the same bytes with `self`'s codec).
    fn relabel(&self, fact: Fact<Self>) -> Result<Fact<Self>, covalence_lib_cid::Error>;
}

/// A fact proves only a CID's hash and digest, so it proves any CID with the
/// same ones, and relabelling only changes the codec.
impl<S: CidFormat> Key for Cid<S>
where
    Self: MaybeSend + MaybeSync,
{
    fn same_multihash(&self, key: &Self) -> bool {
        Cid::same_multihash(self, key)
    }

    fn relabel(&self, fact: Fact<Self>) -> Result<Fact<Self>, covalence_lib_cid::Error> {
        if fact.claim().codec() == self.codec() {
            return Ok(fact);
        }
        fact.with_codec(self.codec())
    }
}

/// Reads, blocking.
pub trait Get<K: Key = Cid> {
    /// The bytes under `key`, or `None` if missing. Not checked.
    fn get_unchecked(&self, key: &K) -> Result<Option<Bytes>, Error>;

    /// The size in bytes of the value under `key`, or `None` if missing. Not
    /// checked. The length of [`Get::get_unchecked`] by default.
    fn size_unchecked(&self, key: &K) -> Result<Option<u64>, Error> {
        Ok(self.get_unchecked(key)?.map(|bytes| bytes.len() as u64))
    }

    /// Up to `len` bytes under `key` from `start`, or `None` if missing. Not
    /// checked. Slices [`Get::get_unchecked`] by default.
    ///
    /// - Fewer bytes at the end, and empty bytes at or past it.
    /// - Range ends beyond `u64::MAX` are clipped; replies never exceed `len`.
    fn get_range_unchecked(&self, key: &K, start: u64, len: u64) -> Result<Option<Bytes>, Error> {
        Ok(self
            .get_unchecked(key)?
            .map(|bytes| slice(&bytes, start, len)))
    }

    /// The bytes under `key`, as the store vouches for them.
    /// [`Get::get_unchecked`] by default.
    fn get(&self, key: &K) -> Result<Option<Bytes>, Error> {
        self.get_unchecked(key)
    }

    /// The size under `key`, as the store vouches for it.
    /// [`Get::size_unchecked`] by default.
    fn size(&self, key: &K) -> Result<Option<u64>, Error> {
        self.size_unchecked(key)
    }

    /// A range under `key`, as the store vouches for it.
    /// [`Get::get_range_unchecked`] by default.
    fn get_range(&self, key: &K, start: u64, len: u64) -> Result<Option<Bytes>, Error> {
        self.get_range_unchecked(key, start, len)
    }

    /// A fact the store holds for `key`, perhaps for another key. Hashes
    /// [`Get::get_unchecked`] by default.
    fn get_fact_unchecked(&self, key: &K) -> Result<Option<Fact<K>>, Error> {
        to_fact(key, self.get_unchecked(key)?)
    }

    /// Return an already verified whole fact that fits within `max_bytes`.
    ///
    /// The default returns `None`. `None` only means this fast path could not
    /// answer; use a bounded byte read to distinguish absence from other cases.
    /// The returned fact may use another codec for the same multihash.
    fn get_retained_fact(&self, _key: &K, _max_bytes: usize) -> Result<Option<Fact<K>>, Error> {
        Ok(None)
    }
}

/// Reads, async.
pub trait AsyncGet<K: Key = Cid>: MaybeSend + MaybeSync {
    /// The bytes under `key`, or `None` if missing. Not checked.
    fn aget_unchecked<'a>(&'a self, key: &'a K) -> CasFuture<'a, Option<Bytes>>;

    /// As [`Get::size_unchecked`]. The length of [`AsyncGet::aget_unchecked`]
    /// by default.
    fn asize_unchecked<'a>(&'a self, key: &'a K) -> CasFuture<'a, Option<u64>> {
        Box::pin(async move {
            Ok(self
                .aget_unchecked(key)
                .await?
                .map(|bytes| bytes.len() as u64))
        })
    }

    /// As [`Get::get_range_unchecked`]. Slices [`AsyncGet::aget_unchecked`]
    /// by default.
    fn aget_range_unchecked<'a>(
        &'a self,
        key: &'a K,
        start: u64,
        len: u64,
    ) -> CasFuture<'a, Option<Bytes>> {
        Box::pin(async move {
            Ok(self
                .aget_unchecked(key)
                .await?
                .map(|bytes| slice(&bytes, start, len)))
        })
    }

    /// The bytes under `key`, as the store vouches for them.
    /// [`AsyncGet::aget_unchecked`] by default.
    fn aget<'a>(&'a self, key: &'a K) -> CasFuture<'a, Option<Bytes>> {
        self.aget_unchecked(key)
    }

    /// The size under `key`, as the store vouches for it.
    /// [`AsyncGet::asize_unchecked`] by default.
    fn asize<'a>(&'a self, key: &'a K) -> CasFuture<'a, Option<u64>> {
        self.asize_unchecked(key)
    }

    /// A range under `key`, as the store vouches for it.
    /// [`AsyncGet::aget_range_unchecked`] by default.
    fn aget_range<'a>(&'a self, key: &'a K, start: u64, len: u64) -> CasFuture<'a, Option<Bytes>> {
        self.aget_range_unchecked(key, start, len)
    }

    /// A fact the store holds for `key`, perhaps for another key. Hashes
    /// [`AsyncGet::aget_unchecked`] by default.
    fn aget_fact_unchecked<'a>(&'a self, key: &'a K) -> CasFuture<'a, Option<Fact<K>>> {
        Box::pin(async move { to_fact(key, self.aget_unchecked(key).await?) })
    }
}

/// Writes, blocking.
pub trait Put<K = Cid> {
    /// Store `bytes` and return their key.
    fn put(&self, bytes: Bytes) -> Result<K, Error>;

    /// Store `fact`'s bytes and return the key [`Put::put`] would, which has
    /// the same multihash as the fact's claim when the store keys by the claim's hash. The
    /// claim already holds, so a store may skip hashing. [`Put::put`] by
    /// default.
    ///
    /// Use [`PutDrisl`] when the input is a DRISL block to admit.
    fn put_fact(&self, fact: Fact<K>) -> Result<K, Error>
    where
        K: Claim,
    {
        self.put(fact.bytes().clone())
    }

    /// Store each of `values` and return their keys, in order. One
    /// [`Put::put`] each by default; a store may write them all at once,
    /// such as in one transaction. On an error, some may be stored.
    fn put_many(&self, values: Vec<Bytes>) -> Result<Vec<K>, Error> {
        values.into_iter().map(|bytes| self.put(bytes)).collect()
    }
}

/// Writes, async.
pub trait AsyncPut<K = Cid>: MaybeSend + MaybeSync {
    /// Store `bytes` and return their key.
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, K>;

    /// Store `fact`'s bytes and return the key [`AsyncPut::aput`] would, as
    /// [`Put::put_fact`]. [`AsyncPut::aput`] by default.
    ///
    /// Use [`AsyncPutDrisl`] when the input is a DRISL block to admit.
    fn aput_fact(&self, fact: Fact<K>) -> CasFuture<'_, K>
    where
        K: Claim,
    {
        self.aput(fact.bytes().clone())
    }
}

/// Admit DRISL blocks to a byte store and return their typed BLAKE3 CIDs.
pub trait PutDrisl: Put {
    /// Check strict DRISL before storing the block.
    fn put_drisl(&self, bytes: Bytes) -> Result<Cid<Bdasl>, Error> {
        put_drisl(self, bytes, DecodeProfile::Strict)
    }

    /// Check BDASL before storing a block in a format that allows BLAKE3 links.
    fn put_bdasl(&self, bytes: Bytes) -> Result<Cid<Bdasl>, Error> {
        put_drisl(self, bytes, DecodeProfile::Bdasl)
    }
}

impl<T: Put + ?Sized> PutDrisl for T {}

/// Admit DRISL blocks to an async byte store and return their typed BLAKE3 CIDs.
pub trait AsyncPutDrisl: AsyncPut {
    /// Check strict DRISL before storing the block.
    fn aput_drisl(&self, bytes: Bytes) -> CasFuture<'_, Cid<Bdasl>> {
        aput_drisl(self, bytes, DecodeProfile::Strict)
    }

    /// Check BDASL before storing a block in a format that allows BLAKE3 links.
    fn aput_bdasl(&self, bytes: Bytes) -> CasFuture<'_, Cid<Bdasl>> {
        aput_drisl(self, bytes, DecodeProfile::Bdasl)
    }
}

impl<T: AsyncPut + ?Sized> AsyncPutDrisl for T {}

fn put_drisl(
    store: &(impl Put + ?Sized),
    bytes: Bytes,
    profile: DecodeProfile,
) -> Result<Cid<Bdasl>, Error> {
    let (fact, cid) = drisl_fact(bytes, profile)?;
    check_drisl_key(cid, store.put_fact(fact)?)
}

fn aput_drisl(
    store: &(impl AsyncPut + ?Sized),
    bytes: Bytes,
    profile: DecodeProfile,
) -> CasFuture<'_, Cid<Bdasl>> {
    Box::pin(async move {
        let (fact, cid) = drisl_fact(bytes, profile)?;
        check_drisl_key(cid, store.aput_fact(fact).await?)
    })
}

fn drisl_fact(bytes: Bytes, profile: DecodeProfile) -> Result<(Fact, Cid<Bdasl>), Error> {
    Value::decode_with_profile(&bytes, profile)?;
    let fact = Fact::<Blake3>::of(bytes);
    let cid = Cid::<Bdasl>::from(*fact.claim()).with_codec(Codec::Drisl);
    Ok((fact.widen(), cid))
}

fn check_drisl_key(cid: Cid<Bdasl>, stored: Cid) -> Result<Cid<Bdasl>, Error> {
    if !stored.same_multihash(&cid.into()) {
        return Err(Error::Mismatch);
    }
    Ok(cid)
}

/// Checked blocking reads, for every [`Get`]. Stores cannot override them.
pub trait GetExt<K: Key>: Get<K> {
    /// The fact under `key`, checked, for exactly `key`.
    fn get_fact(&self, key: &K) -> Result<Option<Fact<K>>, Error> {
        check(key, self.get_fact_unchecked(key)?)
    }
}

impl<K: Key, T: Get<K> + ?Sized> GetExt<K> for T {}

/// Checked async reads, for every [`AsyncGet`]. Stores cannot override them.
pub trait AsyncGetExt<K: Key>: AsyncGet<K> {
    /// The fact under `key`, checked, for exactly `key`.
    fn aget_fact<'a>(&'a self, key: &'a K) -> CasFuture<'a, Option<Fact<K>>> {
        Box::pin(async move { check(key, self.aget_fact_unchecked(key).await?) })
    }
}

impl<K: Key, T: AsyncGet<K> + ?Sized> AsyncGetExt<K> for T {}

/// A store of bytes by CID, sync and async.
///
/// Sync and async methods may see different data (sync might read only a
/// local cache), but `get_fact` and `aget_fact` are correct either way. Do not
/// call the sync methods on an async runtime thread: they may block.
pub trait Cas: Get + Put + AsyncGet + AsyncPut {
    /// The storage authority for collecting scope views.
    #[doc(hidden)]
    fn scope_storage(&self) -> Option<&dyn ScopeStorage> {
        None
    }

    /// Whether this store implements scope collection.
    fn collects_scopes(&self) -> bool {
        self.scope_storage().is_some()
    }

    /// This collecting scope's ID, or `None` for a store or forwarding view.
    fn scope_id(&self) -> Option<ScopeId> {
        None
    }

    /// The handle this scope was opened on, if any.
    fn parent(&self) -> Option<Arc<dyn Cas>> {
        None
    }

    /// The options and lifecycle state of this collecting scope.
    fn scope_info(&self) -> Result<ScopeInfo, Error> {
        self.scope_storage()
            .ok_or_else(|| Op::ScopeInfo.unsupported())?
            .describe(self.scope_id().unwrap_or(ScopeId::ROOT))
    }

    /// Close this scope and apply its close policy.
    ///
    /// Close is explicit and idempotent. A collecting scope must have no
    /// open children. Its pins and reader guards survive. Reads still see
    /// the store, and new writes fail. For the root and forwarding views
    /// close does nothing.
    fn close(&self) -> Result<Reclaimed, Error> {
        match (self.scope_id(), self.scope_storage()) {
            (Some(id), Some(storage)) => storage.close_scope(id),
            _ => Ok(Reclaimed::default()),
        }
    }

    /// Close this scope asynchronously. Local stores may block.
    fn aclose(&self) -> CasFuture<'_, Reclaimed> {
        ready(self.close())
    }

    /// Release this scope's ordinary claim on a block, if present.
    ///
    /// Does not release pins or reader guards. Collect with [`Cas::gc`].
    fn delete(&self, key: &Cid) -> Result<bool, Error> {
        match (self.scope_id(), self.scope_storage()) {
            (Some(id), Some(storage)) => storage.delete_in(id, key),
            _ => Err(Op::Delete.unsupported()),
        }
    }

    /// Remove the bytes of blocks from this store for good, whoever stored them.
    ///
    /// For data that must not be kept, such as a record its owner deleted.
    /// Unlike [`Cas::delete`], which releases one scope's claim and leaves
    /// the bytes to [`Cas::gc`], this ignores who else relies on a block.
    ///
    /// - A block is stored once however many objects link to it, under every
    ///   codec, so erasing it takes it from all of them. Check first that
    ///   nothing live links to it.
    /// - Success means the store no longer holds the bytes. Missing blocks
    ///   are not an error, so a call that failed partway can be repeated.
    /// - Fails with [`ScopeError::Held`], changing nothing, if a scope claim,
    ///   pin or reader guard covers any of the blocks.
    /// - Reaches this store only, not caches, replicas, backups or readers
    ///   that already have the bytes. A concurrent writer can store them again.
    /// - Unsupported by default, and through a scope or a cache.
    fn erase(&self, _keys: &[Blake3]) -> Result<(), Error> {
        Err(Op::Erase.unsupported())
    }

    /// Apply this scope's sweep policy and reclaim unclaimed physical blocks.
    ///
    /// Policies in other scopes are left alone. Sweeping the root only
    /// reclaims already unclaimed blocks. Returned counts describe payloads,
    /// regardless of when storage pages or allocator memory are reused.
    fn gc(&self) -> Result<Reclaimed, Error> {
        self.scope_storage()
            .ok_or_else(|| Op::Gc.unsupported())?
            .sweep(self.scope_id().unwrap_or(ScopeId::ROOT))
    }

    /// Pin a checked root and its transitive DRISL links in this scope.
    ///
    /// Repeated pins of the same CID in the same scope are idempotent.
    /// Other codecs are leaves. A missing, corrupt or invalid block fails
    /// the entire operation. Walks allow up to 1,048,576 distinct CIDs and
    /// 1 GiB of checked payload, counting codec and hash aliases separately.
    fn pin(&self, root: &Cid) -> Result<(), Error> {
        self.scope_storage()
            .ok_or_else(|| Op::Pin.unsupported())?
            .pin_root(self.scope_id().unwrap_or(ScopeId::ROOT), root, false)
    }

    /// Release this scope's pin on a root, even after close.
    fn unpin(&self, root: &Cid) -> Result<bool, Error> {
        self.scope_storage()
            .ok_or_else(|| Op::Unpin.unsupported())?
            .unpin_root(self.scope_id().unwrap_or(ScopeId::ROOT), root)
    }

    /// Atomically pin a checked root closure in this scope's parent.
    ///
    /// Both scopes must be open. The parent's pin survives closure or
    /// collection of the source scope. Release it with [`Cas::unpin`]
    /// on the parent. Uses the same walk and limits as [`Cas::pin`].
    fn promote(&self, root: &Cid) -> Result<(), Error> {
        match (self.scope_id(), self.scope_storage()) {
            (Some(id), Some(storage)) => storage.pin_root(id, root, true),
            _ => Err(Op::Promote.unsupported()),
        }
    }

    /// Protect a checked root closure for the lifetime of a reader guard.
    ///
    /// Acquire the guard before other threads release claims on the root.
    /// Uses the same walk and limits as [`Cas::pin`].
    fn hold(&self, root: &Cid) -> Result<ScopeReader<'_>, Error> {
        let storage = self.scope_storage().ok_or_else(|| Op::Hold.unsupported())?;
        ScopeReader::new(storage, self.scope_id().unwrap_or(ScopeId::ROOT), root)
    }

    /// Read facts in input order within a total payload limit.
    ///
    /// Backends may overlap reads. The default checks the limit after each
    /// whole read. Use [`CasExt::get_facts`] to verify the returned keys.
    #[cfg(feature = "batch")]
    fn get_facts_unchecked(
        &self,
        keys: &[Cid],
        mut max_bytes: u64,
    ) -> Result<Vec<Option<Fact>>, Error> {
        keys.iter()
            .map(|key| {
                let fact = self.get_fact_unchecked(key)?;
                charge(&mut max_bytes, &fact)?;
                Ok(fact)
            })
            .collect()
    }

    /// Whether the store holds bytes for `key`, unchecked, as
    /// [`Get::get_unchecked`] would find them. Reads them by default; stores
    /// override it to avoid that.
    fn has(&self, key: &Cid) -> Result<bool, Error> {
        Ok(self.get_unchecked(key)?.is_some())
    }

    /// Those of `keys` that [`Cas::has`] says the store lacks, in order.
    fn missing(&self, keys: &[Cid]) -> Result<Vec<Cid>, Error> {
        let mut missing = Vec::new();
        for key in keys {
            if !self.has(key)? {
                missing.push(*key);
            }
        }
        Ok(missing)
    }

    /// A DASL value describing the store, for debugging: `null` or a map.
    /// `null` by default; an error if the store cannot answer.
    fn info(&self) -> Result<Value, Error> {
        Ok(Value::Null)
    }

    /// A DASL value of whatever the store counts, for debugging: `null` or a
    /// map. `null` by default; an error if the store cannot answer.
    fn stats(&self) -> Result<Value, Error> {
        Ok(Value::Null)
    }

    /// Store the next `len` bytes of `reader`, whose raw BLAKE3 CID is `cid`,
    /// and return the key [`Put::put_fact`] would.
    ///
    /// - Reads and checks every byte, even if the block already exists, so
    ///   success shows the caller had the bytes, not only the CID.
    /// - Reads exactly `len` bytes and no further. Stores nothing and fails
    ///   with [`Error::Check`] if the bytes have another CID, or with
    ///   [`Error::Io`] if `reader` fails or ends early.
    /// - Reads into memory by default; stores that can stream override it.
    ///
    /// The CID comes first because a store may derive where it writes from
    /// it before the first byte arrives, as `KvCas` derives its key. A caller
    /// that does not know the CID must learn it before calling: from a client
    /// that declares it, which this method then checks, or by hashing the
    /// bytes in an earlier pass over them. This method does not compute an
    /// unknown CID.
    fn put_from(&self, cid: Blake3, reader: &mut dyn Read, len: u64) -> Result<Cid, Error> {
        put_from(self, cid, reader, len)
    }

    /// Write the bytes under `key` to `writer`, checked as
    /// [`GetExt::get_fact`] checks them, and return their length, or `None`,
    /// writing nothing, if missing. Fails with [`Error::Check`] if they do not
    /// match `key`, or with [`Error::Io`] if `writer` fails; after a failure
    /// `writer` may hold unchecked bytes, so discard them. Writes
    /// [`GetExt::get_fact`] by default; stores that can stream override it.
    fn get_to(&self, key: &Cid, writer: &mut dyn Write) -> Result<Option<u64>, Error> {
        let Some(fact) = self.get_fact(key)? else {
            return Ok(None);
        };
        writer
            .write_all(fact.bytes())
            .map_err(|source| Error::Io { source })?;
        Ok(Some(fact.bytes().len() as u64))
    }

    /// As [`Cas::put_from`], async: store the `len` bytes of `stream`, whose
    /// raw BLAKE3 CID is `cid`, and return the key [`Put::put_fact`] would.
    ///
    /// - Reads and checks every byte, even if the block already exists, so
    ///   success shows the caller had the bytes, not only the CID.
    /// - Reads `stream` to its end. Stores nothing and fails with
    ///   [`Error::Check`] if the bytes have another CID, or with
    ///   [`Error::Io`], carrying the stream's own error where it gave one, if
    ///   `stream` fails or does not yield exactly `len` bytes.
    /// - The CID comes first, as for [`Cas::put_from`].
    ///
    /// The default returns [`Error::Unsupported`] without reading `stream`;
    /// stores that can stream override it.
    fn aput_from<'a>(
        &'a self,
        _cid: Blake3,
        _stream: ByteStream<'static>,
        _len: u64,
    ) -> CasFuture<'a, Cid> {
        ready(Err(Op::Put.unsupported()))
    }

    /// The length of the block under `key` and a stream of its bytes, checked
    /// as [`GetExt::get_fact`] checks them, or `None` if missing.
    ///
    /// - The stream yields the block in chunks, but holds back the last one
    ///   until every byte has arrived, the source has ended and the bytes
    ///   match `key`.
    /// - If they do not, the stream yields an error of kind
    ///   [`io::ErrorKind::InvalidData`] in place of the last chunk (the only
    ///   item, for an empty block), or one of
    ///   kind [`io::ErrorKind::UnexpectedEof`] if the source ended early,
    ///   and then ends. A failure of the store also ends it with an error.
    ///   After an error, discard the chunks it yielded before.
    ///
    /// The default returns [`Error::Unsupported`] without reading the store,
    /// rather than holding the block in memory; stores that can stream
    /// override it.
    fn aget_stream<'a>(
        &'a self,
        _key: &'a Cid,
    ) -> CasFuture<'a, Option<(u64, ByteStream<'static>)>> {
        ready(Err(Op::Get.unsupported()))
    }

    /// This store as an `Arc<dyn Cas>`: wrapped in a new `Arc`, except that an
    /// `Arc<dyn Cas>` returns itself.
    fn into_dyn(self) -> Arc<dyn Cas>
    where
        Self: Sized + 'static,
    {
        Arc::new(self)
    }
}

fn put_from(
    store: &(impl Put + ?Sized),
    cid: Blake3,
    reader: &mut dyn Read,
    len: u64,
) -> Result<Cid, Error> {
    let mut bytes = Vec::new();
    let read = reader
        .take(len)
        .read_to_end(&mut bytes)
        .map_err(|source| Error::Io { source })?;
    if (read as u64) < len {
        return Err(Error::Io {
            source: io::ErrorKind::UnexpectedEof.into(),
        });
    }
    store.put_fact(Fact::new(cid, bytes.into())?.widen())
}

/// Up to `len` bytes of `bytes` from `start`, clipped at the end.
fn slice(bytes: &Bytes, start: u64, len: u64) -> Bytes {
    let size = bytes.len() as u64;
    let first = start.min(size) as usize;
    let last = start.saturating_add(len).min(size) as usize;
    bytes.slice(first..last)
}

/// `bytes` as a fact for `key`.
fn to_fact<K: Key>(key: &K, bytes: Option<Bytes>) -> Result<Option<Fact<K>>, Error> {
    Ok(bytes
        .map(|bytes| Fact::new(key.clone(), bytes))
        .transpose()?)
}

/// `fact` relabelled for `key`, or `Mismatch` if it proves another key.
fn check<K: Key>(key: &K, fact: Option<Fact<K>>) -> Result<Option<Fact<K>>, Error> {
    let Some(fact) = fact else {
        return Ok(None);
    };
    ensure!(fact.claim().same_multihash(key), MismatchSnafu);
    Ok(Some(key.relabel(fact)?))
}

/// Checked batch reads for every [`Cas`] with the `batch` feature.
#[cfg(feature = "batch")]
pub trait CasExt: Cas {
    /// Read verified facts in input order, retaining duplicates and missing entries.
    ///
    /// Each occurrence counts against `max_bytes`. Failure returns no partial batch.
    fn get_facts(&self, keys: &[Cid], mut max_bytes: u64) -> Result<Vec<Option<Fact>>, Error> {
        let mut facts = self.get_facts_unchecked(keys, max_bytes)?;
        ensure!(facts.len() == keys.len(), MismatchSnafu);
        for (key, fact) in keys.iter().zip(&mut facts) {
            charge(&mut max_bytes, fact)?;
            *fact = check(key, fact.take())?;
        }
        Ok(facts)
    }
}

#[cfg(feature = "batch")]
impl<T: Cas + ?Sized> CasExt for T {}

#[cfg(feature = "batch")]
fn charge(remaining: &mut u64, fact: &Option<Fact>) -> Result<(), Error> {
    if let Some(fact) = fact {
        *remaining = remaining
            .checked_sub(fact.bytes().len() as u64)
            .ok_or(Error::ByteLimit)?;
    }
    Ok(())
}

/// A shared store is a store: each method forwards to it.
impl Get for Arc<dyn Cas> {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        (**self).get_unchecked(key)
    }
    fn size_unchecked(&self, key: &Cid) -> Result<Option<u64>, Error> {
        (**self).size_unchecked(key)
    }
    fn get_range_unchecked(&self, key: &Cid, start: u64, len: u64) -> Result<Option<Bytes>, Error> {
        (**self).get_range_unchecked(key, start, len)
    }
    fn size(&self, key: &Cid) -> Result<Option<u64>, Error> {
        (**self).size(key)
    }
    fn get_range(&self, key: &Cid, start: u64, len: u64) -> Result<Option<Bytes>, Error> {
        (**self).get_range(key, start, len)
    }
    fn get(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        (**self).get(key)
    }
    fn get_fact_unchecked(&self, key: &Cid) -> Result<Option<Fact>, Error> {
        (**self).get_fact_unchecked(key)
    }
    fn get_retained_fact(&self, key: &Cid, max_bytes: usize) -> Result<Option<Fact>, Error> {
        (**self).get_retained_fact(key, max_bytes)
    }
}

impl AsyncGet for Arc<dyn Cas> {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        (**self).aget_unchecked(key)
    }
    fn asize_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<u64>> {
        (**self).asize_unchecked(key)
    }
    fn aget_range_unchecked<'a>(
        &'a self,
        key: &'a Cid,
        start: u64,
        len: u64,
    ) -> CasFuture<'a, Option<Bytes>> {
        (**self).aget_range_unchecked(key, start, len)
    }
    fn asize<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<u64>> {
        (**self).asize(key)
    }
    fn aget_range<'a>(
        &'a self,
        key: &'a Cid,
        start: u64,
        len: u64,
    ) -> CasFuture<'a, Option<Bytes>> {
        (**self).aget_range(key, start, len)
    }
    fn aget<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        (**self).aget(key)
    }
    fn aget_fact_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Fact>> {
        (**self).aget_fact_unchecked(key)
    }
}

impl Put for Arc<dyn Cas> {
    fn put(&self, bytes: Bytes) -> Result<Cid, Error> {
        (**self).put(bytes)
    }
    fn put_fact(&self, fact: Fact) -> Result<Cid, Error> {
        (**self).put_fact(fact)
    }
    fn put_many(&self, values: Vec<Bytes>) -> Result<Vec<Cid>, Error> {
        (**self).put_many(values)
    }
}

impl AsyncPut for Arc<dyn Cas> {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        (**self).aput(bytes)
    }
    fn aput_fact(&self, fact: Fact) -> CasFuture<'_, Cid> {
        (**self).aput_fact(fact)
    }
}

impl Cas for Arc<dyn Cas> {
    fn scope_storage(&self) -> Option<&dyn ScopeStorage> {
        (**self).scope_storage()
    }
    fn scope_id(&self) -> Option<ScopeId> {
        (**self).scope_id()
    }
    fn parent(&self) -> Option<Arc<dyn Cas>> {
        (**self).parent()
    }
    fn collects_scopes(&self) -> bool {
        (**self).collects_scopes()
    }
    fn scope_info(&self) -> Result<ScopeInfo, Error> {
        (**self).scope_info()
    }
    fn close(&self) -> Result<Reclaimed, Error> {
        (**self).close()
    }
    fn delete(&self, key: &Cid) -> Result<bool, Error> {
        (**self).delete(key)
    }
    fn erase(&self, keys: &[Blake3]) -> Result<(), Error> {
        (**self).erase(keys)
    }
    fn gc(&self) -> Result<Reclaimed, Error> {
        (**self).gc()
    }
    fn pin(&self, root: &Cid) -> Result<(), Error> {
        (**self).pin(root)
    }
    fn unpin(&self, root: &Cid) -> Result<bool, Error> {
        (**self).unpin(root)
    }
    fn promote(&self, root: &Cid) -> Result<(), Error> {
        (**self).promote(root)
    }
    fn hold(&self, root: &Cid) -> Result<ScopeReader<'_>, Error> {
        (**self).hold(root)
    }
    fn aclose(&self) -> CasFuture<'_, Reclaimed> {
        (**self).aclose()
    }
    #[cfg(feature = "batch")]
    fn get_facts_unchecked(
        &self,
        keys: &[Cid],
        max_bytes: u64,
    ) -> Result<Vec<Option<Fact>>, Error> {
        (**self).get_facts_unchecked(keys, max_bytes)
    }
    fn has(&self, key: &Cid) -> Result<bool, Error> {
        (**self).has(key)
    }
    fn missing(&self, keys: &[Cid]) -> Result<Vec<Cid>, Error> {
        (**self).missing(keys)
    }
    fn info(&self) -> Result<Value, Error> {
        (**self).info()
    }
    fn stats(&self) -> Result<Value, Error> {
        (**self).stats()
    }
    fn put_from(&self, cid: Blake3, reader: &mut dyn Read, len: u64) -> Result<Cid, Error> {
        (**self).put_from(cid, reader, len)
    }
    fn get_to(&self, key: &Cid, writer: &mut dyn Write) -> Result<Option<u64>, Error> {
        (**self).get_to(key, writer)
    }
    fn aput_from<'a>(
        &'a self,
        cid: Blake3,
        stream: ByteStream<'static>,
        len: u64,
    ) -> CasFuture<'a, Cid> {
        (**self).aput_from(cid, stream, len)
    }
    fn aget_stream<'a>(
        &'a self,
        key: &'a Cid,
    ) -> CasFuture<'a, Option<(u64, ByteStream<'static>)>> {
        (**self).aget_stream(key)
    }
    fn into_dyn(self) -> Arc<dyn Cas> {
        self
    }
}

/// A store operation, named in [`Error::Unsupported`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Op {
    /// A read.
    Get,
    /// A write.
    Put,
    /// A scope query or reopen.
    ScopeInfo,
    /// A scoped claim release.
    Delete,
    /// The removal of blocks for every holder.
    Erase,
    /// A garbage collection sweep.
    Gc,
    /// A root pin.
    Pin,
    /// A root pin release.
    Unpin,
    /// Promotion to a parent scope.
    Promote,
    /// A reader guard acquisition.
    Hold,
}

impl Op {
    /// The error for a store that does not support this operation.
    pub fn unsupported(self) -> Error {
        Error::Unsupported { op: self }
    }
}

/// Errors from reading, checking and storing. Large payloads are boxed to
/// keep it small.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The store returned a fact for another multihash than the key asked for.
    #[snafu(display("the store returned a fact for another key"))]
    Mismatch,
    /// The bytes do not match their key.
    #[snafu(context(false), display("{source}"))]
    Check {
        /// The check that failed.
        #[snafu(source(from(covalence_lib_cid::Error, Box::new)))]
        source: Box<covalence_lib_cid::Error>,
    },
    /// A DRISL block fails the wire profile checked before storage.
    #[snafu(context(false), display("{source}"))]
    InvalidDrisl {
        /// The wire validation error.
        #[snafu(source(from(covalence_lib_dasl::Error, Box::new)))]
        source: Box<covalence_lib_dasl::Error>,
    },
    /// The store does not support `op`.
    #[snafu(display("unsupported: {op:?}"))]
    Unsupported {
        /// The operation.
        op: Op,
    },
    /// A scope operation failed.
    #[snafu(display("{source}"))]
    Scope {
        /// The scope failure.
        source: Box<ScopeError>,
    },
    /// A failure in the storage under a store.
    #[snafu(display("backend: {source}"))]
    Backend {
        /// The store's own error.
        source: BoxError,
    },
    /// The reader [`Cas::put_from`] reads, the writer [`Cas::get_to`] writes
    /// or the stream [`Cas::aput_from`] reads failed, or the reader or stream
    /// had the wrong length.
    #[snafu(display("{source}"))]
    Io {
        /// The I/O error.
        source: io::Error,
    },
    /// The sum of block payloads exceeds the caller's byte limit.
    #[snafu(display("batch exceeds max_bytes"))]
    #[cfg(feature = "batch")]
    ByteLimit,
}
