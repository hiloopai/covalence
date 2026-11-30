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
//! A child arena can hand off a root before releasing its writes.
//!
//! ```
//! use covalence_cas_memory::MemoryCas;
//! use covalence_cas_trait::{ArenaOptions, Cas, RetentionPolicy};
//! let store = MemoryCas::default().into_dyn();
//! let arena = store.arena(ArenaOptions {
//!     policy: RetentionPolicy::PinOnly,
//!     ..ArenaOptions::default()
//! })?;
//! let key = arena.put("keep".into())?;
//! arena.promote(&key)?;
//! assert_eq!(arena.close()?.blocks, 0);
//! assert_eq!(store.get(&key)?.unwrap(), "keep");
//! store.unpin(&key)?;
//! assert_eq!(store.gc()?.bytes, 4);
//! # Ok::<(), covalence_cas_trait::Error>(())
//! ```
#![deny(missing_docs)]

use std::sync::RwLock;

use covalence_cas_trait::{
    ArenaStorage, AsyncGet, AsyncPut, Cas, CasFuture, Error, Get, Put, map, ready,
};
use covalence_lib_cid::{Blake3, Cid, Fact};
use covalence_lib_dasl::Value;
use covalence_lib_data::{Bytes, HashTable};

mod arena;

/// An in-memory store of BLAKE3 facts; see the [crate] docs.
///
/// [`Cas::info`] is `{"name": "memory"}`, and [`Cas::stats`] counts `blocks`
/// and their `bytes`. Unscoped writes are durable unless released by an
/// explicit `retain` call.
#[derive(Default)]
pub struct MemoryCas(RwLock<Table>);

#[derive(Default)]
struct Table {
    blocks: HashTable<Block>,
    arenas: arena::Arenas,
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
    fn insert(&mut self, fact: Fact<Blake3>, durable: bool) {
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
    /// The number of stored blocks.
    pub fn len(&self) -> usize {
        self.0.read().unwrap().blocks.len()
    }

    /// Whether the store is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Get<Blake3> for MemoryCas {
    fn get_unchecked(&self, key: &Blake3) -> Result<Option<Bytes>, Error> {
        Ok(find(&self.0.read().unwrap().blocks, key).map(|block| block.fact.bytes().clone()))
    }

    fn get_fact_unchecked(&self, key: &Blake3) -> Result<Option<Fact<Blake3>>, Error> {
        Ok(find(&self.0.read().unwrap().blocks, key).map(|block| block.fact.clone()))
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
        self.0.write().unwrap().insert(fact, true);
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
    fn arena_storage(&self) -> Option<&dyn ArenaStorage> {
        Some(self)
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
    /// Ordinary arena claims, pins and reader guards still protect their blocks.
    pub fn retain(&self, live: &std::collections::HashSet<Blake3>) -> usize {
        let mut table = self.0.write().unwrap();
        for block in &mut table.blocks {
            block.durable = live.contains(block.fact.claim());
        }
        table.collect().blocks as usize
    }
}
