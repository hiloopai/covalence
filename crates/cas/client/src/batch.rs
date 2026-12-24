use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error, Get, Put};
use covalence_lib_cid::{Blake3, Cid, Fact};
use covalence_lib_data::Bytes;

use crate::{BlockCache, VerifiedCas};

fn charge(bytes: &Bytes) -> usize {
    bytes.len() + 32
}

struct Pending {
    blocks: BTreeMap<Cid, Fact<Blake3>>,
    remaining: usize,
}

struct Staged(Mutex<Pending>);

impl BlockCache for Staged {
    fn lookup(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        Ok(self.lookup_fact(key)?.map(|fact| fact.bytes().clone()))
    }

    fn lookup_fact(&self, key: &Cid) -> Result<Option<Fact>, Error> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .blocks
            .get(key)
            .cloned()
            .map(Fact::widen))
    }

    fn retained_fact(&self, key: &Cid) -> Result<Option<Fact>, Error> {
        self.lookup_fact(key)
    }

    fn fill(&self, _: &Cid, _: Bytes) -> Result<(), Error> {
        // Only pending writes belong here. The upstream owns any shared cache.
        Ok(())
    }
}

/// Build linked blocks in a private buffer and send them together to one upstream.
///
/// Reads see pending writes and verify upstream misses. A returned CID may
/// still be local. Wait for all writes and [`Self::flush`] to succeed before
/// publishing links. Dropping the batch discards pending writes. Blocks sent
/// upstream remain there even if a later write fails.
pub struct WriteBatch {
    store: VerifiedCas<Arc<dyn Cas>, Staged>,
}

impl WriteBatch {
    /// Budget each distinct pending block by its length plus 32 digest bytes.
    ///
    /// Writes that do not fit go straight upstream. Zero disables buffering.
    /// Place any shared cache upstream so it only sees acknowledged writes.
    pub fn new(upstream: Arc<dyn Cas>, max_bytes: usize) -> Self {
        let pending = Pending {
            blocks: BTreeMap::new(),
            remaining: max_bytes,
        };
        Self {
            store: VerifiedCas::new(upstream).with_cache(Staged(Mutex::new(pending))),
        }
    }

    fn stage(&self, fact: &Fact<Blake3>) -> Option<Cid> {
        let cid = (*fact.claim()).into();
        let mut pending = self.store.cache.0.lock().unwrap();
        if !pending.blocks.contains_key(&cid) {
            pending.remaining = pending.remaining.checked_sub(charge(fact.bytes()))?;
            // A slice must not keep a larger backing allocation alive.
            let copy = Bytes::copy_from_slice(fact.bytes());
            pending
                .blocks
                .insert(cid, fact.clone().with_bytes(copy).expect("exact copy"));
        }
        Some(cid)
    }

    /// Send a snapshot of pending blocks and return their count.
    ///
    /// Checks all raw BLAKE3 receipts in order before removing any blocks.
    /// A failed flush leaves the snapshot pending even if some writes reached
    /// the upstream. Use one owner to flush after producers finish.
    pub fn flush(&self) -> Result<usize, Error> {
        let pending = &self.store.cache.0;
        let facts: Vec<_> = pending.lock().unwrap().blocks.values().cloned().collect();
        if facts.is_empty() {
            return Ok(0);
        }
        let blocks = facts.iter().map(|f| f.bytes().clone()).collect();
        super::check_receipts(
            &self.store.upstream,
            blocks,
            facts.iter().map(|f| *f.claim()),
        )?;
        let mut pending = pending.lock().unwrap();
        for fact in &facts {
            if pending.blocks.remove(&(*fact.claim()).into()).is_some() {
                pending.remaining += charge(fact.bytes());
            }
        }
        Ok(facts.len())
    }
}

impl Put for WriteBatch {
    fn put(&self, bytes: Bytes) -> Result<Cid, Error> {
        self.put_fact(Fact::<Blake3>::of(bytes).widen())
    }

    fn put_fact(&self, fact: Fact) -> Result<Cid, Error> {
        let raw = super::raw_fact(fact);
        match self.stage(&raw) {
            Some(cid) => Ok(cid),
            None => self.store.put_fact(raw.widen()),
        }
    }
}

impl AsyncPut for WriteBatch {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        Box::pin(async move { self.aput_fact(Fact::<Blake3>::of(bytes).widen()).await })
    }

    fn aput_fact(&self, fact: Fact) -> CasFuture<'_, Cid> {
        Box::pin(async move {
            let raw = super::raw_fact(fact);
            match self.stage(&raw) {
                Some(cid) => Ok(cid),
                None => self.store.aput_fact(raw.widen()).await,
            }
        })
    }
}

impl Get for WriteBatch {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        self.store.get_unchecked(key)
    }

    fn get_fact_unchecked(&self, key: &Cid) -> Result<Option<Fact>, Error> {
        self.store.get_fact_unchecked(key)
    }

    fn get_retained_fact(&self, key: &Cid, max_bytes: usize) -> Result<Option<Fact>, Error> {
        self.store.get_retained_fact(key, max_bytes)
    }
}

impl AsyncGet for WriteBatch {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        self.store.aget_unchecked(key)
    }

    fn aget_fact_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Fact>> {
        self.store.aget_fact_unchecked(key)
    }
}

impl Cas for WriteBatch {
    #[cfg(feature = "batch")]
    fn get_facts_unchecked(
        &self,
        keys: &[Cid],
        max_bytes: u64,
    ) -> Result<Vec<Option<Fact>>, Error> {
        self.store.get_facts_unchecked(keys, max_bytes)
    }
}
