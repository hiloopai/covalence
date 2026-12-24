//! An in-memory content-addressed store.
//!
//! [`MemoryCas`] keeps each block once, as a [`Fact`] for its raw BLAKE3 CID.
//!
//! - A CID with a 32-byte [BLAKE3](https://github.com/BLAKE3-team/BLAKE3-specs)
//!   digest finds its bytes whatever its codec; other CIDs find nothing.
//! - [`Put`] returns the raw BLAKE3 CID, and `put_fact` of a BLAKE3 fact
//!   stores it without hashing again.
//! - The async methods return ready futures.
//!
//! ```
//! use covalence_cas_memory::MemoryCas;
//! use covalence_cas_trait::{GetExt, Put};
//! use covalence_lib_cid::{Cid, Format};
//! let store = MemoryCas::default();
//! let cid: Cid = store.put("hello".into())?;
//! assert_eq!(store.get_fact(&cid)?.unwrap().bytes(), "hello");
//! // The same digest under another codec finds the same bytes.
//! let drisl: Cid = Cid::new(Format::DRISL_BLAKE3, cid.digest())?;
//! assert_eq!(store.get_fact(&drisl)?.unwrap().claim(), &drisl);
//! // A block is stored once.
//! let _: Cid = store.put("hello".into())?;
//! assert_eq!(store.len(), 1);
//! # Ok::<(), covalence_cas_trait::Error>(())
//! ```
//!
//! A child scope can hand off a root before releasing its writes.
//!
//! ```
//! use covalence_cas_memory::MemoryCas;
//! use covalence_cas_trait::{ScopeOptions, Cas, RetentionPolicy};
//! let store = MemoryCas::default().into_dyn();
//! let scope = store.scope(ScopeOptions {
//!     policy: RetentionPolicy::PinOnly,
//!     ..ScopeOptions::default()
//! })?;
//! let key = scope.put("keep".into())?;
//! scope.promote(&key)?;
//! assert_eq!(scope.close()?.blocks, 0);
//! assert_eq!(store.get(&key)?.unwrap(), "keep");
//! store.unpin(&key)?;
//! assert_eq!(store.gc()?.bytes, 4);
//! # Ok::<(), covalence_cas_trait::Error>(())
//! ```
#![deny(missing_docs)]

use std::sync::RwLock;

use covalence_cas_trait::{
    AsyncGet, AsyncPut, Cas, CasFuture, Error, Get, Put, ScopeStorage, map, ready,
};
use covalence_lib_cid::{Blake3, Cid, Fact};
use covalence_lib_dasl::Value;
use covalence_lib_data::{Bytes, HashTable};

mod scope;

/// An in-memory store of BLAKE3 facts; see the [crate] docs.
///
/// [`Cas::info`] is `{"name": "memory"}`, and [`Cas::stats`] counts `blocks`
/// and their `bytes`. Unscoped writes are durable unless released by an
/// explicit `retain` call.
#[derive(Default)]
pub struct MemoryCas(RwLock<Table>);

/// An in-memory table of verified blocks keyed by raw BLAKE3 CIDs.
///
/// Use [`Default`] to create an empty table. Inserts require exclusive access.
/// For shared access through the store traits, use [`MemoryCas`].
///
/// Keys are raw [`Blake3`] CIDs. Internal positions are private. For other
/// codecs, [`Cid::raw_blake3`] gives a key only for a 32-byte BLAKE3 digest.
/// Lookups return facts with their raw CIDs.
///
/// ```
/// use covalence_cas_memory::Table;
/// use covalence_lib_cid::{Blake3, Cid, Fact, Format};
///
/// let mut table = Table::default();
/// assert!(table.is_empty());
/// let fact = Fact::<Blake3>::of("hello".into());
/// let key = *fact.claim();
/// assert!(table.find(&key).is_none());
/// table.insert(fact.clone());
/// table.insert(fact.clone());
/// assert_eq!(table.len(), 1);
///
/// let cid: Cid = Cid::new(Format::DRISL_BLAKE3, key.digest())?;
/// assert_eq!(table.find(&cid.raw_blake3().unwrap()), Some(&fact));
/// let sha256: Cid = Cid::new(Format::SHA2_256, key.digest())?;
/// assert!(sha256.raw_blake3().is_none());
/// # Ok::<(), covalence_lib_cid::Error>(())
/// ```
#[derive(Default)]
pub struct Table {
    blocks: HashTable<Block>,
    scopes: scope::Scopes,
}

struct Block {
    fact: Fact<Blake3>,
    durable: bool,
}

/// A BLAKE3 digest already has uniformly distributed bits.
fn hash(key: &Blake3) -> u64 {
    u64::from_le_bytes(key.digest()[..8].try_into().unwrap())
}

fn find<'a>(blocks: &'a HashTable<Block>, key: &Blake3) -> Option<&'a Block> {
    blocks.find(hash(key), |block| block.fact.claim() == key)
}

impl Table {
    /// Returns the stored fact for `key` if present.
    pub fn find(&self, key: &Blake3) -> Option<&Fact<Blake3>> {
        find(&self.blocks, key).map(|block| &block.fact)
    }

    /// Stores `fact` without rehashing its bytes, keeping the first fact for its CID.
    pub fn insert(&mut self, fact: Fact<Blake3>) {
        self.insert_block(fact, true);
    }

    /// Returns the number of stored blocks.
    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    /// Returns whether the table is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn insert_block(&mut self, fact: Fact<Blake3>, durable: bool) {
        let key = fact.claim();
        if let Some(block) = self
            .blocks
            .find_mut(hash(key), |block| block.fact.claim() == key)
        {
            block.durable |= durable;
        } else {
            self.blocks
                .insert_unique(hash(key), Block { fact, durable }, |block| {
                    hash(block.fact.claim())
                });
        }
    }
}

impl MemoryCas {
    /// Clone a snapshot of the stored facts in raw CID order.
    pub fn facts(&self) -> Vec<Fact<Blake3>> {
        let mut facts: Vec<_> = self
            .0
            .read()
            .unwrap()
            .blocks
            .iter()
            .map(|block| block.fact.clone())
            .collect();
        facts.sort_unstable_by_key(|fact| *fact.claim());
        facts
    }

    /// The number of stored blocks.
    pub fn len(&self) -> usize {
        self.0.read().unwrap().len()
    }

    /// Whether the store is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Get<Blake3> for MemoryCas {
    fn get_unchecked(&self, key: &Blake3) -> Result<Option<Bytes>, Error> {
        Ok(self
            .0
            .read()
            .unwrap()
            .find(key)
            .map(|fact| fact.bytes().clone()))
    }

    fn get_fact_unchecked(&self, key: &Blake3) -> Result<Option<Fact<Blake3>>, Error> {
        Ok(self.0.read().unwrap().find(key).cloned())
    }

    fn get_retained_fact(
        &self,
        key: &Blake3,
        max_bytes: usize,
    ) -> Result<Option<Fact<Blake3>>, Error> {
        let table = self.0.read().unwrap();
        Ok(find(&table.blocks, key)
            .filter(|block| block.fact.bytes().len() <= max_bytes)
            .map(|block| block.fact.clone()))
    }
}

impl Get for MemoryCas {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        key.raw_blake3()
            .map_or(Ok(None), |key| self.get_unchecked(&key))
    }

    fn get_fact_unchecked(&self, key: &Cid) -> Result<Option<Fact>, Error> {
        let Some(key) = key.raw_blake3() else {
            return Ok(None);
        };
        Ok(self.get_fact_unchecked(&key)?.map(Fact::widen))
    }

    fn get_retained_fact(&self, key: &Cid, max_bytes: usize) -> Result<Option<Fact>, Error> {
        let Some(key) = key.raw_blake3() else {
            return Ok(None);
        };
        Ok(self.get_retained_fact(&key, max_bytes)?.map(Fact::widen))
    }
}

impl AsyncGet for MemoryCas {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }

    fn aget_fact_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Fact>> {
        ready(self.get_fact_unchecked(key))
    }
}

impl Put<Blake3> for MemoryCas {
    fn put(&self, bytes: Bytes) -> Result<Blake3, Error> {
        self.put_fact(Fact::of(bytes))
    }

    /// Stores `fact` without hashing.
    fn put_fact(&self, fact: Fact<Blake3>) -> Result<Blake3, Error> {
        let key = *fact.claim();
        self.0.write().unwrap().insert(fact);
        Ok(key)
    }
}

impl Put for MemoryCas {
    fn put(&self, bytes: Bytes) -> Result<Cid, Error> {
        Ok(Put::<Blake3>::put(self, bytes)?.into())
    }

    /// Stores a BLAKE3 `fact` without hashing; puts any other.
    fn put_fact(&self, fact: Fact) -> Result<Cid, Error> {
        match fact.raw_blake3() {
            Some(fact) => Ok(self.put_fact(fact)?.into()),
            None => self.put(fact.bytes().clone()),
        }
    }
}

impl AsyncPut for MemoryCas {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }

    fn aput_fact(&self, fact: Fact) -> CasFuture<'_, Cid> {
        ready(self.put_fact(fact))
    }
}

impl Cas for MemoryCas {
    fn scope_storage(&self) -> Option<&dyn ScopeStorage> {
        Some(self)
    }

    /// Drops the store's copies. A [`Fact`] a reader already has keeps its bytes.
    fn erase(&self, keys: &[Blake3]) -> Result<(), Error> {
        self.0.write().unwrap().erase(keys)
    }

    fn info(&self) -> Result<Value, Error> {
        Ok(map([("name", Value::String("memory".into()))]))
    }

    fn stats(&self) -> Result<Value, Error> {
        let table = self.0.read().unwrap();
        let bytes = table
            .blocks
            .iter()
            .map(|b| b.fact.bytes().len())
            .sum::<usize>();
        Ok(map([
            ("blocks", Value::Integer(table.blocks.len() as i64)),
            ("bytes", Value::Integer(bytes as i64)),
        ]))
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl MemoryCas {
    /// Replace the unscoped live set and return the count of blocks removed.
    ///
    /// The caller supplies every unscoped root and in-flight write it needs.
    /// Ordinary scope claims, pins and reader guards still protect their blocks.
    pub fn retain(&self, live: &std::collections::HashSet<Blake3>) -> usize {
        let mut table = self.0.write().unwrap();
        for block in &mut table.blocks {
            block.durable = live.contains(block.fact.claim());
        }
        table.collect().blocks as usize
    }
}
