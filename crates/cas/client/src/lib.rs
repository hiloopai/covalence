#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

mod batch;
pub mod exchange;
pub mod file;
mod read;
#[cfg(feature = "records")]
pub mod record;
mod traced;
mod walk;

pub use batch::WriteBatch;
pub use file::ChunkedFile;
pub use read::BlockRead;
#[cfg(feature = "batch")]
pub use read::verify_blocks;
pub use traced::Traced;
pub use walk::{BlockWalk, WalkError};

use covalence_cas_trait::{
    AsyncGet, AsyncGetExt, AsyncPut, Cas, CasFuture, Error, Get, GetExt, Key, Put,
};
use covalence_lib_cache::{Cache, NoopCache};
use covalence_lib_cid::{Bdasl, Blake3, Cid, Codec, Fact};
use covalence_lib_dasl::{DecodeProfile, Value};
use covalence_lib_data::{Bytes, MaybeSend, MaybeSync};

fn receipt(expected: Blake3, actual: Cid) -> Result<Blake3, Error> {
    if Cid::from(expected) != actual {
        return Err(Error::Mismatch);
    }
    Ok(expected)
}

/// Store bytes and require the exact raw BLAKE3 write receipt, including its codec.
pub fn put_verified(store: &(impl Put + ?Sized), data: Bytes) -> Result<Blake3, Error> {
    let fact = Fact::<Blake3>::of(data);
    receipt(*fact.claim(), store.put_fact(fact.widen())?)
}

/// Store blocks together and require the exact receipt of each, in order.
pub fn put_many_verified(
    store: &(impl Put + ?Sized),
    blocks: Vec<Bytes>,
) -> Result<Vec<Blake3>, Error> {
    let expected: Vec<_> = blocks.iter().map(|block| Blake3::of(block)).collect();
    check_receipts(store, blocks, expected.iter().copied())?;
    Ok(expected)
}

fn check_receipts(
    store: &(impl Put + ?Sized),
    blocks: Vec<Bytes>,
    expected: impl ExactSizeIterator<Item = Blake3>,
) -> Result<(), Error> {
    let receipts = store.put_many(blocks)?;
    if receipts.len() != expected.len() {
        return Err(Error::Mismatch);
    }
    for (cid, actual) in expected.zip(receipts) {
        receipt(cid, actual)?;
    }
    Ok(())
}

/// Store bytes asynchronously and require their exact raw BLAKE3 receipt.
pub async fn aput_verified(store: &(impl AsyncPut + ?Sized), data: Bytes) -> Result<Blake3, Error> {
    let fact = Fact::<Blake3>::of(data);
    receipt(*fact.claim(), store.aput_fact(fact.widen()).await?)
}

#[cfg(test)]
thread_local! {
    static CACHE_HASHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn check_cached_bytes(key: &Cid, bytes: Bytes) -> Result<Fact, Error> {
    #[cfg(test)]
    CACHE_HASHES.set(CACHE_HASHES.get() + 1);
    Ok(Fact::new(*key, bytes)?)
}

/// A fallible local block cache, private to one upstream authority.
///
/// Any [`Cache`] of CIDs and bytes implements this trait. All operations
/// are synchronous even for an asynchronous upstream.
pub trait BlockCache: MaybeSend + MaybeSync {
    /// Look up bytes to be verified by the caller. Only a miss returns None.
    fn lookup(&self, key: &Cid) -> Result<Option<Bytes>, Error>;

    /// Offer verified bytes for reuse. A cache may decline to retain them.
    fn fill(&self, key: &Cid, bytes: Bytes) -> Result<(), Error>;

    /// Return a retained fact or check the bytes from [`Self::lookup`].
    /// The client checks the returned multihash against the request.
    fn lookup_fact(&self, key: &Cid) -> Result<Option<Fact>, Error> {
        self.lookup(key)?
            .map(|bytes| check_cached_bytes(key, bytes))
            .transpose()
    }

    /// Return only an already verified in-memory block, without reading storage.
    fn retained_fact(&self, _key: &Cid) -> Result<Option<Fact>, Error> {
        Ok(None)
    }

    /// Retain an immutable fact, or offer its bytes to [`Self::fill`].
    fn fill_fact(&self, fact: Fact) -> Result<(), Error> {
        self.fill(fact.claim(), fact.bytes().clone())
    }
}

impl<C: Cache<Cid, Bytes> + MaybeSend + MaybeSync> BlockCache for C {
    fn lookup(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        Ok(self.get(key))
    }

    fn fill(&self, key: &Cid, bytes: Bytes) -> Result<(), Error> {
        let cost = bytes.len().max(1);
        self.set(*key, bytes, cost, None);
        Ok(())
    }
}

/// Keep verified blocks in a cache of immutable facts, without rehashing hits.
pub struct FactCache<C>(pub C);

impl<C: Cache<Cid, Fact> + MaybeSend + MaybeSync> BlockCache for FactCache<C> {
    fn lookup(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        Ok(self.0.get(key).map(|fact| fact.bytes().clone()))
    }

    fn fill(&self, key: &Cid, bytes: Bytes) -> Result<(), Error> {
        self.fill_fact(check_cached_bytes(key, bytes)?)
    }

    fn lookup_fact(&self, key: &Cid) -> Result<Option<Fact>, Error> {
        Ok(self.0.get(key))
    }

    fn retained_fact(&self, key: &Cid) -> Result<Option<Fact>, Error> {
        self.lookup_fact(key)
    }

    fn fill_fact(&self, fact: Fact) -> Result<(), Error> {
        let cost = fact.bytes().len().max(1);
        self.0.set(*fact.claim(), fact, cost, None);
        Ok(())
    }
}

/// Use a writable CAS as a block cache. It stores under raw BLAKE3 keys.
pub struct StoreCache<S>(pub S);

impl<S: Get + Put + MaybeSend + MaybeSync> BlockCache for StoreCache<S> {
    fn lookup(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        self.0.get(key)
    }

    fn lookup_fact(&self, key: &Cid) -> Result<Option<Fact>, Error> {
        self.0.get_fact(key)
    }

    fn fill_fact(&self, fact: Fact) -> Result<(), Error> {
        let raw = raw_fact(fact);
        let key = *raw.claim();
        receipt(key, self.0.put_fact(raw.widen())?)?;
        Ok(())
    }

    fn fill(&self, _: &Cid, bytes: Bytes) -> Result<(), Error> {
        put_verified(&self.0, bytes)?;
        Ok(())
    }
}

/// A client that verifies every read and raw BLAKE3 write receipt.
///
/// A cache hit bypasses upstream access and availability checks. Only a
/// miss falls through. A fill error propagates even after a successful write.
pub struct VerifiedCas<S, C = NoopCache> {
    upstream: S,
    cache: C,
}

impl<S> VerifiedCas<S> {
    /// Verify operations without retaining any blocks.
    pub fn new(upstream: S) -> Self {
        Self {
            upstream,
            cache: NoopCache,
        }
    }

    /// Enable verified read-through and write-through caching for this store.
    pub fn with_cache<C: BlockCache>(self, cache: C) -> VerifiedCas<S, C> {
        VerifiedCas {
            upstream: self.upstream,
            cache,
        }
    }
}

/// The cache key for a block. Raw and DRISL aliases share a raw BDASL key.
pub fn cache_key(cid: &Cid) -> Cid {
    if let Ok(link) = cid.cast::<Bdasl>() {
        link.with_codec(Codec::Raw).into()
    } else {
        *cid
    }
}

impl<S, C: BlockCache> VerifiedCas<S, C> {
    fn written(&self, fact: Fact<Blake3>, actual: Cid) -> Result<Cid, Error> {
        let cid = receipt(*fact.claim(), actual)?.into();
        self.cache.fill_fact(fact.widen())?;
        Ok(cid)
    }

    fn hit(&self, key: &Cid) -> Result<Option<Fact>, Error> {
        Self::checked_hit(key, self.cache.lookup_fact(&cache_key(key))?)
    }

    fn checked_hit(key: &Cid, fact: Option<Fact>) -> Result<Option<Fact>, Error> {
        let Some(fact) = fact else {
            return Ok(None);
        };
        // Even a cache of genuine facts can return one for the wrong block.
        if !fact.claim().same_multihash(key) {
            return Err(Error::Mismatch);
        }
        Ok(Some(key.relabel(fact)?))
    }

    fn retain(&self, fact: Option<Fact>) -> Result<Option<Fact>, Error> {
        if let Some(block) = &fact {
            self.cache
                .fill_fact(cache_key(block.claim()).relabel(block.clone())?)?;
        }
        Ok(fact)
    }
}

impl<S: Get, C: BlockCache> Get for VerifiedCas<S, C> {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        Ok(self.get_fact_unchecked(key)?.map(|f| f.bytes().clone()))
    }

    fn get_fact_unchecked(&self, key: &Cid) -> Result<Option<Fact>, Error> {
        if let Some(hit) = self.hit(key)? {
            return Ok(Some(hit));
        }
        self.retain(self.upstream.get_fact(key)?)
    }

    fn get_retained_fact(&self, key: &Cid, max_bytes: usize) -> Result<Option<Fact>, Error> {
        let fact = self.cache.retained_fact(&cache_key(key))?;
        Self::checked_hit(key, fact.filter(|f| f.bytes().len() <= max_bytes))
    }
}

impl<S: Put, C: BlockCache> Put for VerifiedCas<S, C> {
    fn put(&self, data: Bytes) -> Result<Cid, Error> {
        self.put_fact(Fact::<Blake3>::of(data).widen())
    }

    fn put_fact(&self, fact: Fact) -> Result<Cid, Error> {
        let raw = raw_fact(fact);
        let actual = self.upstream.put_fact(raw.clone().widen())?;
        self.written(raw, actual)
    }

    fn put_many(&self, values: Vec<Bytes>) -> Result<Vec<Cid>, Error> {
        if values.is_empty() {
            return Ok(Vec::new());
        }
        let facts: Vec<_> = values.iter().cloned().map(Fact::<Blake3>::of).collect();
        check_receipts(&self.upstream, values, facts.iter().map(|f| *f.claim()))?;
        facts
            .into_iter()
            .map(|fact| {
                let key = (*fact.claim()).into();
                self.cache.fill_fact(fact.widen())?;
                Ok(key)
            })
            .collect()
    }
}

fn raw_fact(fact: Fact) -> Fact<Blake3> {
    fact.raw_blake3()
        .unwrap_or_else(|| Fact::<Blake3>::of(fact.bytes().clone()))
}

impl<S: AsyncGet, C: BlockCache> AsyncGet for VerifiedCas<S, C> {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        Box::pin(async move {
            Ok(self
                .aget_fact_unchecked(key)
                .await?
                .map(|f| f.bytes().clone()))
        })
    }

    fn aget_fact_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Fact>> {
        Box::pin(async move {
            if let Some(hit) = self.hit(key)? {
                return Ok(Some(hit));
            }
            self.retain(self.upstream.aget_fact(key).await?)
        })
    }
}

impl<S: AsyncPut, C: BlockCache> AsyncPut for VerifiedCas<S, C> {
    fn aput(&self, data: Bytes) -> CasFuture<'_, Cid> {
        self.aput_fact(Fact::<Blake3>::of(data).widen())
    }

    fn aput_fact(&self, fact: Fact) -> CasFuture<'_, Cid> {
        Box::pin(async move {
            let raw = raw_fact(fact);
            let actual = self.upstream.aput_fact(raw.clone().widen()).await?;
            self.written(raw, actual)
        })
    }
}

impl<S: Cas, C: BlockCache> Cas for VerifiedCas<S, C> {
    #[cfg(feature = "batch")]
    fn get_facts_unchecked(
        &self,
        keys: &[Cid],
        mut max_bytes: u64,
    ) -> Result<Vec<Option<Fact>>, Error> {
        use covalence_cas_trait::CasExt;
        use std::collections::HashMap;

        let mut result = vec![None; keys.len()];
        let mut misses = Vec::new();
        let mut slots = HashMap::<Cid, Vec<usize>>::new();
        for (i, key) in keys.iter().enumerate() {
            if let Some(indices) = slots.get_mut(key) {
                indices.push(i);
            } else if let Some(hit) = self.hit(key)? {
                max_bytes = max_bytes
                    .checked_sub(hit.bytes().len() as u64)
                    .ok_or(Error::ByteLimit)?;
                result[i] = Some(hit);
            } else {
                misses.push(*key);
                slots.insert(*key, vec![i]);
            }
        }
        if !misses.is_empty() {
            let facts = self.upstream.get_facts(&misses, max_bytes)?;
            // Check the expanded size before offering any misses to the cache.
            for (key, fact) in misses.iter().zip(&facts) {
                if let Some(fact) = fact {
                    for &i in &slots[key] {
                        max_bytes = max_bytes
                            .checked_sub(fact.bytes().len() as u64)
                            .ok_or(Error::ByteLimit)?;
                        result[i] = Some(fact.clone());
                    }
                }
            }
            for fact in facts {
                self.retain(fact)?;
            }
        }
        Ok(result)
    }
}

fn record_key(cid: Cid) -> Result<Cid, Error> {
    let link = cid.cast::<Bdasl>()?;
    if link.codec() != Codec::Drisl.code() {
        return Err(covalence_lib_dasl::Error::Codec { codec: cid.codec() }.into());
    }
    Ok(link.with_codec(Codec::Raw).into())
}

fn decode(fact: Fact, profile: DecodeProfile) -> Result<Value, Error> {
    Ok(Value::decode_with_profile(fact.bytes(), profile)?)
}

/// Check supplied bytes against a DRISL CID and decode them under the link profile.
pub fn decode_drisl(cid: Cid, data: Bytes, profile: DecodeProfile) -> Result<Value, Error> {
    decode(Fact::new(record_key(cid)?, data)?, profile)
}

/// Read a DRISL record by its raw key and check the digest and link profile.
pub fn get_drisl(
    store: &(impl Get + ?Sized),
    cid: Cid,
    profile: DecodeProfile,
) -> Result<Option<Value>, Error> {
    store
        .get_fact(&record_key(cid)?)?
        .map(|fact| decode(fact, profile))
        .transpose()
}

/// Read a DRISL record asynchronously and check the digest and link profile.
pub async fn aget_drisl(
    store: &(impl AsyncGet + ?Sized),
    cid: Cid,
    profile: DecodeProfile,
) -> Result<Option<Value>, Error> {
    store
        .aget_fact(&record_key(cid)?)
        .await?
        .map(|fact| decode(fact, profile))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use covalence_lib_cache::MemoryLruCache;

    use covalence_cas_memory::MemoryCas;

    #[test]
    fn verified_hits_reuse_the_buffer_without_hashing() -> Result<(), Error> {
        let cache = FactCache(MemoryLruCache::new(1024, None));
        let upstream = MemoryCas::default();
        let key: Cid = upstream.put("abcdef".into())?;
        let alias = key.cast::<Bdasl>()?.with_codec(Codec::Drisl).into();
        let client = VerifiedCas::new(upstream).with_cache(cache);
        let cold = client.get_fact(&alias)?.unwrap();
        let ptr = cold.bytes().as_ptr();
        assert_eq!(client.get_fact(&key)?.unwrap().bytes().as_ptr(), ptr);
        assert_eq!(
            client.get_range(&alias, 1, 2)?.unwrap().as_ptr(),
            ptr.wrapping_add(1)
        );
        assert_eq!(
            pollster::block_on(client.aget_fact(&alias))?
                .unwrap()
                .claim(),
            &alias
        );
        assert_eq!(client.get_retained_fact(&alias, 6)?.unwrap(), cold);
        assert!(client.get_retained_fact(&key, 5)?.is_none());
        #[cfg(feature = "batch")]
        {
            use covalence_cas_trait::CasExt;
            assert!(matches!(
                client.get_facts(&[key, alias], 11),
                Err(Error::ByteLimit)
            ));
            assert_eq!(client.get_facts(&[key, alias], 12)?[1], Some(cold));
        }
        let written = client.put("new".into())?;
        assert_eq!(client.get(&written)?.unwrap(), "new");
        assert_eq!(CACHE_HASHES.get(), 0);
        Ok(())
    }

    #[test]
    fn reject_wrong_facts_and_hash_even_preloaded_bytes() -> Result<(), Error> {
        let key: Cid = Blake3::of(b"good").into();
        let cache = FactCache(MemoryLruCache::new(16, None));
        assert!(cache.fill(&key, "evil".into()).is_err());
        assert!(cache.0.is_empty());
        assert_eq!(CACHE_HASHES.get(), 1);
        cache
            .0
            .set(key, Fact::<Blake3>::of("evil".into()).widen(), 4, None);
        let client = VerifiedCas::new(MemoryCas::default()).with_cache(cache);
        assert!(matches!(client.get(&key), Err(Error::Mismatch)));
        assert!(matches!(
            client.get_retained_fact(&key, 4),
            Err(Error::Mismatch)
        ));
        let cache = MemoryLruCache::new(16, None);
        cache.set(key, Bytes::from_static(b"evil"), 4, None);
        let client = VerifiedCas::new(MemoryCas::default()).with_cache(cache);
        assert!(matches!(client.get(&key), Err(Error::Check { .. })));
        assert_eq!(CACHE_HASHES.get(), 2);
        Ok(())
    }

    struct Receipts(Vec<Cid>);

    impl Put for Receipts {
        fn put(&self, _: Bytes) -> Result<Cid, Error> {
            panic!("batch split into single writes")
        }

        fn put_many(&self, values: Vec<Bytes>) -> Result<Vec<Cid>, Error> {
            assert_eq!(values, ["a", "b", "a"]);
            Ok(self.0.clone())
        }
    }

    #[test]
    fn validate_all_batch_receipts_before_caching() {
        let a: Cid = Blake3::of(b"a").into();
        let b: Cid = Blake3::of(b"b").into();
        let wrong_codec = a.cast::<Bdasl>().unwrap().with_codec(Codec::Drisl).into();
        let values = vec!["a".into(), "b".into(), "a".into()];
        let client = |keys| {
            VerifiedCas::new(Receipts(keys)).with_cache(FactCache(MemoryLruCache::new(2, None)))
        };
        for keys in [
            vec![a, b],
            vec![a, b, a, b],
            vec![a, a, b],
            vec![a, b, wrong_codec],
        ] {
            let store = client(keys);
            assert!(matches!(
                store.put_many(values.clone()),
                Err(Error::Mismatch)
            ));
            assert!(store.hit(&a).unwrap().is_none());
            assert!(store.hit(&b).unwrap().is_none());
        }
        let store = client(vec![a, b, a]);
        assert!(store.put_many(vec![]).unwrap().is_empty());
        assert_eq!(store.put_many(values).unwrap(), [a, b, a]);
        assert_eq!(store.hit(&a).unwrap().unwrap().bytes(), "a");
        assert_eq!(store.hit(&b).unwrap().unwrap().bytes(), "b");
    }
}
