use std::{collections::BTreeMap, sync::Arc};

use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly::Map;
use covalence_cas_set::{Error, TypedSet};
use covalence_cas_trait::{
    AsyncGet, AsyncPut, Cas, CasFuture, Error as StoreError, Get, GetExt, Put, map, ready,
};
use covalence_lib_cid::{Bdasl, Cid, Codec};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

#[test]
fn typed_empty_vector_and_order_independence() {
    let cas = MemoryCas::default().into_dyn();
    let empty = TypedSet::build(cas.clone(), "git.tree.v1", []).unwrap();
    assert_eq!(
        empty.cid().to_string(),
        "bafyr4iahcr3zh34zf3yx2j2dclzz5jz3vifochxppdbzmgpx3nail7z2yy"
    );
    assert_ne!(
        empty.cid(),
        TypedSet::build(cas.clone(), "git.commit.v1", [])
            .unwrap()
            .cid()
    );
    let rows = [
        Bytes::from_static(b"\xff\0"),
        Bytes::new(),
        Bytes::from_static(b"\0"),
    ];
    let set = TypedSet::build(cas.clone(), "opaque.v1", rows.clone()).unwrap();
    let reversed = rows.iter().rev().chain(&rows).cloned();
    assert_eq!(
        set.cid(),
        TypedSet::build(cas.clone(), "opaque.v1", reversed)
            .unwrap()
            .cid()
    );
    let opened = TypedSet::open(cas, set.cid()).unwrap();
    assert_eq!(opened.rows(), &rows.into_iter().collect());
    assert_eq!(opened.kind(), "opaque.v1");
}

#[derive(Clone, Default)]
struct Proof(BTreeMap<Cid, Bytes>);

impl Get for Proof {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, StoreError> {
        Ok(self.0.get(key).cloned())
    }
}
impl AsyncGet for Proof {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}
impl Put for Proof {
    fn put(&self, _: Bytes) -> Result<Cid, StoreError> {
        panic!("read-only evidence")
    }
}
impl AsyncPut for Proof {
    fn aput(&self, _: Bytes) -> CasFuture<'_, Cid> {
        panic!("read-only evidence")
    }
}
impl Cas for Proof {}

#[test]
fn cold_open_requires_every_linked_block_and_checks_its_digest() {
    let cas = MemoryCas::default().into_dyn();
    let keys = (0..3000u32).map(|index| Bytes::copy_from_slice(&index.to_be_bytes()));
    let set = TypedSet::build(cas.clone(), "number.v1", keys).unwrap();
    let mut pending = vec![set.cid()];
    let mut proof = Proof::default();
    while let Some(cid) = pending.pop() {
        let fact = cas.get_fact(&cid.into()).unwrap().unwrap();
        pending.extend(Value::from_fact(&fact).unwrap().links());
        proof.0.insert(cid.into(), fact.bytes().clone());
    }
    assert!(proof.0.len() > 2);
    let opened = TypedSet::open(Arc::new(proof.clone()), set.cid()).unwrap();
    assert_eq!(opened.rows(), set.rows());
    let boundary = *proof
        .0
        .keys()
        .find(|cid| **cid != set.cid().into())
        .unwrap();
    proof.0.remove(&boundary);
    assert!(matches!(
        TypedSet::open(Arc::new(proof.clone()), set.cid()),
        Err(Error::Map { .. })
    ));
    proof.0.insert(boundary, Bytes::from_static(b"wrong node"));
    assert!(matches!(
        TypedSet::open(Arc::new(proof.clone()), set.cid()),
        Err(Error::Map { .. })
    ));
    proof
        .0
        .insert(set.cid().into(), Bytes::from_static(b"wrong descriptor"));
    assert!(matches!(
        TypedSet::open(Arc::new(proof), set.cid()),
        Err(Error::Store { .. })
    ));
}

fn store(cas: &dyn Cas, value: Value) -> Cid<Bdasl> {
    cas.put(value.encode().unwrap().into()).unwrap();
    value.cid().unwrap()
}

#[test]
fn valid_hash_is_not_a_valid_typed_set() {
    let cas = MemoryCas::default().into_dyn();
    let map_root = Map::build(cas.clone(), [("key".into(), Value::Bool(true))])
        .unwrap()
        .root();
    let descriptor = store(
        &*cas,
        map([
            ("$type", Value::String("vc.cov.set.v1".into())),
            ("kind", Value::String("bytes".into())),
            ("members", Value::Link(map_root)),
        ]),
    );
    for invalid in [map_root, descriptor, descriptor.with_codec(Codec::Raw)] {
        assert!(matches!(
            TypedSet::open(cas.clone(), invalid),
            Err(Error::InvalidSet)
        ));
    }
}
