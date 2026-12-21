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
    blocks: BTreeMap<Cid, Bytes>,
    remaining: usize,
}

struct Staged(Mutex<Pending>);

impl BlockCache for Staged {
    fn lookup(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        Ok(self.0.lock().unwrap().blocks.get(key).cloned())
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

    fn stage(&self, bytes: &Bytes) -> Option<Cid> {
        let cid = Blake3::of(bytes).into();
        let mut pending = self.store.cache.0.lock().unwrap();
        if !pending.blocks.contains_key(&cid) {
            pending.remaining = pending.remaining.checked_sub(charge(bytes))?;
            // A slice must not keep a larger backing allocation alive.
            pending.blocks.insert(cid, Bytes::copy_from_slice(bytes));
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
        let blocks = pending.lock().unwrap().blocks.values().cloned().collect();
        let receipts = self.store.put_many(blocks)?;
        let mut pending = pending.lock().unwrap();
        for cid in &receipts {
            if let Some(bytes) = pending.blocks.remove(cid) {
                pending.remaining += charge(&bytes);
            }
        }
        Ok(receipts.len())
    }
}

impl Put for WriteBatch {
    fn put(&self, bytes: Bytes) -> Result<Cid, Error> {
        match self.stage(&bytes) {
            Some(cid) => Ok(cid),
            None => self.store.put(bytes),
        }
    }
}

impl AsyncPut for WriteBatch {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        Box::pin(async move {
            match self.stage(&bytes) {
                Some(cid) => Ok(cid),
                None => self.store.aput(bytes).await,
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
