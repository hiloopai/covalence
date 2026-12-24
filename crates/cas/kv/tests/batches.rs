//! Batches overlap calls to a store that asks for it, and keep their order
//! and limits.
#![cfg(feature = "batch")]

use std::sync::{
    Arc, Barrier,
    atomic::{AtomicUsize, Ordering},
};

use covalence_cas_kv::KvCas;
use covalence_cas_trait::{Cas, CasExt, Error, Put};
use covalence_kv_memory::MemoryKv;
use covalence_kv_trait::{self as kv, Kv, KvFuture, Op, ready};
use covalence_lib_cid::{Blake3, Cid};
use covalence_lib_data::Bytes;

const CALLS: usize = 4;

/// A store whose calls each wait until `CALLS` of them run.
struct Remote {
    kv: MemoryKv,
    together: Barrier,
    calls: AtomicUsize,
}

impl Remote {
    fn wait(&self) {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.together.wait();
    }
}

impl Kv for Remote {
    fn get(&self, key: &[u8]) -> Result<Option<Bytes>, kv::Error> {
        self.wait();
        self.kv.get(key)
    }
    fn exists(&self, key: &[u8]) -> Result<bool, kv::Error> {
        self.wait();
        self.kv.exists(key)
    }
    fn put(&self, key: &[u8], value: Bytes) -> Result<(), kv::Error> {
        self.kv.put(key, value)
    }
    fn put_new(&self, key: &[u8], value: Bytes) -> Result<bool, kv::Error> {
        self.wait();
        self.kv.put_new(key, value)
    }
    fn aget<'a>(&'a self, _: &'a [u8]) -> KvFuture<'a, Option<Bytes>> {
        ready(Err(Op::Get.unsupported()))
    }
    fn aput<'a>(&'a self, _: &'a [u8], _: Bytes) -> KvFuture<'a, ()> {
        ready(Err(Op::Put.unsupported()))
    }
    fn parallelism(&self, _: Op) -> usize {
        CALLS
    }
}

#[test]
fn batches_overlap_calls_in_order_within_the_byte_limit() {
    let remote = Arc::new(Remote {
        kv: MemoryKv::default(),
        together: Barrier::new(CALLS),
        calls: AtomicUsize::new(0),
    });
    let store = KvCas::new(remote.clone());
    let blocks: Vec<Bytes> = (0..8).map(|n| vec![n; 100].into()).collect();
    let keys = store.put_many(blocks.clone()).unwrap();
    let expected: Vec<Cid> = blocks.iter().map(|b| Blake3::of(b).into()).collect();
    assert_eq!(keys, expected);

    let absent = |n: u8| Cid::from(Blake3::of(&[n]));
    let mixed = [absent(1), keys[7], keys[0], absent(2)];
    assert_eq!(store.missing(&mixed).unwrap(), [absent(1), absent(2)]);
    let mixed = [keys[3], absent(1), keys[3], keys[0]];
    let read = |limit| {
        let facts = store.get_facts(&mixed, limit)?;
        let bytes = facts.into_iter().map(|fact| Some(fact?.bytes().clone()));
        Ok::<_, Error>(bytes.collect::<Vec<_>>())
    };
    let [zero, three] = [0, 3].map(|n: usize| Some(blocks[n].clone()));
    assert_eq!(read(300).unwrap(), [three.clone(), None, three, zero]);
    assert!(matches!(read(299), Err(Error::ByteLimit)));
    assert_eq!(remote.calls.load(Ordering::Relaxed), 8 + 4 + 4 + 4);
}
