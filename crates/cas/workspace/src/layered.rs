//! A local block store with an optional read-only upstream.

use std::sync::Arc;

use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error, Get, Put};
use covalence_lib_cid::{Blake3, Cid, Fact};
use covalence_lib_data::Bytes;

/// Reads the local store first and falls through to `upstream` on a miss;
/// writes go to the local store.
///
/// A layered read view: a miss is the only outcome that falls
/// through, and an error from either store is returned as it is.
pub(crate) struct Layered {
    pub(crate) local: Arc<dyn Cas>,
    pub(crate) upstream: Arc<dyn Cas>,
}

impl Get for Layered {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        match self.local.get_unchecked(key)? {
            Some(bytes) => Ok(Some(bytes)),
            None => self.upstream.get_unchecked(key),
        }
    }

    fn size_unchecked(&self, key: &Cid) -> Result<Option<u64>, Error> {
        match self.local.size_unchecked(key)? {
            Some(size) => Ok(Some(size)),
            None => self.upstream.size_unchecked(key),
        }
    }

    fn get_range_unchecked(&self, key: &Cid, start: u64, len: u64) -> Result<Option<Bytes>, Error> {
        match self.local.get_range_unchecked(key, start, len)? {
            Some(bytes) => Ok(Some(bytes)),
            None => self.upstream.get_range_unchecked(key, start, len),
        }
    }

    fn get(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        match self.local.get(key)? {
            Some(bytes) => Ok(Some(bytes)),
            None => self.upstream.get(key),
        }
    }

    fn get_fact_unchecked(&self, key: &Cid) -> Result<Option<Fact>, Error> {
        match self.local.get_fact_unchecked(key)? {
            Some(fact) => Ok(Some(fact)),
            None => self.upstream.get_fact_unchecked(key),
        }
    }
}

impl AsyncGet for Layered {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        Box::pin(async move {
            match self.local.aget_unchecked(key).await? {
                Some(bytes) => Ok(Some(bytes)),
                None => self.upstream.aget_unchecked(key).await,
            }
        })
    }
}

impl Put for Layered {
    fn put(&self, bytes: Bytes) -> Result<Cid, Error> {
        self.local.put(bytes)
    }

    fn put_fact(&self, fact: Fact) -> Result<Cid, Error> {
        self.local.put_fact(fact)
    }
}

impl AsyncPut for Layered {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        self.local.aput(bytes)
    }
}

impl Cas for Layered {
    fn has(&self, key: &Cid) -> Result<bool, Error> {
        Ok(self.local.has(key)? || self.upstream.has(key)?)
    }

    fn put_from(
        &self,
        cid: Blake3,
        reader: &mut dyn std::io::Read,
        len: u64,
    ) -> Result<Cid, Error> {
        self.local.put_from(cid, reader, len)
    }
}
