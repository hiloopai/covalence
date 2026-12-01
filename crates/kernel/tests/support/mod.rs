use std::{
    collections::BTreeMap,
    ops::{Deref, DerefMut},
    sync::{Arc, RwLock},
};

use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error, Get, Put, ready};
use covalence_kernel::{Cid, KernelSession};
use covalence_lib_cid::{Blake3, Fact};
use covalence_lib_data::Bytes;

/// Application-side storage and enumeration; neither is part of the kernel.
#[derive(Default)]
pub struct TrackedCas(RwLock<BTreeMap<Cid, Fact>>);

impl Get for TrackedCas {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, Error> {
        Ok(self
            .0
            .read()
            .unwrap()
            .get(key)
            .map(|fact| fact.bytes().clone()))
    }

    fn get_fact_unchecked(&self, key: &Cid) -> Result<Option<Fact>, Error> {
        Ok(self.0.read().unwrap().get(key).cloned())
    }
}

impl Put for TrackedCas {
    fn put(&self, bytes: Bytes) -> Result<Cid, Error> {
        self.put_fact(Fact::<Blake3>::of(bytes).widen())
    }

    fn put_fact(&self, fact: Fact) -> Result<Cid, Error> {
        let key = *fact.claim();
        self.0.write().unwrap().insert(key, fact);
        Ok(key)
    }
}

impl AsyncGet for TrackedCas {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }

    fn aget_fact_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Fact>> {
        ready(self.get_fact_unchecked(key))
    }
}

impl AsyncPut for TrackedCas {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }

    fn aput_fact(&self, fact: Fact) -> CasFuture<'_, Cid> {
        ready(self.put_fact(fact))
    }
}

impl Cas for TrackedCas {}

pub struct Session {
    kernel: KernelSession,
    store: Arc<TrackedCas>,
}

impl Session {
    pub fn blocks(&self) -> impl Iterator<Item = (Cid, Bytes)> {
        self.store
            .0
            .read()
            .unwrap()
            .iter()
            .map(|(cid, fact)| (*cid, fact.bytes().clone()))
            .collect::<Vec<_>>()
            .into_iter()
    }
}

impl Deref for Session {
    type Target = KernelSession;

    fn deref(&self) -> &Self::Target {
        &self.kernel
    }
}

impl DerefMut for Session {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.kernel
    }
}

pub fn session() -> Session {
    let store = Arc::new(TrackedCas::default());
    Session {
        kernel: KernelSession::new(store.clone()),
        store,
    }
}
