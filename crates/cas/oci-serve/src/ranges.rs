use std::sync::Mutex;

use covalence_cas_oci::Rosetta;
use covalence_lib_cache::MemoryLruCache;
use covalence_lib_cid::Blake3;
use covalence_oci_spec::Digest;
use hyper::body::Bytes;

use crate::Error;

// Cache bytes, not a verdict about the store: a later unchecked read could
// return different data. Never cache repository membership or authorization.
pub(crate) struct RangeCache {
    catalog: Mutex<Option<Rosetta>>,
    verified: MemoryLruCache<(Digest, Blake3, u64), Bytes>,
    loads: [Mutex<()>; 256],
}

impl RangeCache {
    pub(crate) fn new(budget: usize) -> Self {
        Self {
            catalog: Mutex::new(None),
            verified: MemoryLruCache::new(budget, None),
            loads: [const { Mutex::new(()) }; 256],
        }
    }

    pub(crate) fn get(&self, map: &Rosetta, digest: &Digest) -> Result<Bytes, Error> {
        // Each request opens a fresh snapshot. Reuse its bounded Prolly node
        // cache only for the same root, releasing the lock before any I/O.
        let map = {
            let mut catalog = self.catalog.lock().map_err(|_| Error::State)?;
            match &*catalog {
                Some(cached) if cached.root() == map.root() => cached.clone(),
                _ => catalog.insert(map.clone()).clone(),
            }
        };
        let info = map.info(digest)?.ok_or(Error::State)?;
        // Coalesce concurrent cold reads without holding a global lock over I/O.
        let _load = self.loads[usize::from(info.cid.digest()[0])]
            .lock()
            .map_err(|_| Error::State)?;
        self.verified.get_or_try_set(
            (info.digest, info.cid, info.size),
            || {
                // Rosetta checks both hashes and the length against this same snapshot.
                let bytes = map.get(digest)?.ok_or(Error::State)?;
                // Charge a minimum per entry to bound metadata for tiny blobs.
                let cost = bytes.len().max(4096);
                Ok((bytes, cost))
            },
            None,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Barrier, thread};

    use covalence_cas_memory::MemoryCas;
    use covalence_cas_trait::Cas;
    use covalence_lib_error::BoxError;

    use super::*;

    #[test]
    fn concurrent_ranges_share_one_load_until_eviction() -> Result<(), BoxError> {
        let mut map = Rosetta::empty(MemoryCas::default().into_dyn())?;
        let bytes = Bytes::from(vec![42; 8192]);
        let blob = map.put(&Digest::sha256(&bytes), "test", bytes.clone())?;
        let cache = RangeCache::new(bytes.len());
        let start = Barrier::new(8);
        thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    start.wait();
                    assert_eq!(cache.get(&map, &blob.digest).unwrap(), bytes);
                });
            }
        });
        assert_eq!(cache.verified.stats().misses, 1);
        assert_eq!(cache.verified.stats().hits, 7);

        let other = map.put(&Digest::sha256(b"other"), "test", "other".into())?;
        assert_eq!(cache.get(&map, &other.digest)?, "other");
        assert_eq!(cache.verified.stats().evictions, 1);
        assert_eq!(cache.get(&map, &blob.digest)?, bytes);
        assert_eq!(cache.verified.stats().misses, 3);
        Ok(())
    }
}
