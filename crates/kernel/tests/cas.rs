// Other integration tests use the shared session's block enumeration helper.
#[allow(dead_code)]
mod support;

use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
};

use covalence_cas_trait::{
    AsyncGet, AsyncPut, Cas, CasFuture, Error as CasError, Get, Op, Put, ready,
};
use covalence_kernel::{Cid, Error, KernelSession, Value};
use covalence_lib_cid::{Bdasl, Blake3, Codec, Fact};
use covalence_lib_data::Bytes;

fn value(json: &str) -> Value {
    Value::from_json(json).unwrap()
}

fn identity() -> Value {
    value(r#"{"$type":"vc.cov.proof#id","term":{"$type":"vc.cov.tm#all","args":[]}}"#)
}

fn drisl(raw: Cid) -> Cid {
    raw.cast::<Bdasl>().unwrap().with_codec(Codec::Drisl).into()
}

/// Ordinary untrusted bytes: the trait's default fact constructor checks them.
#[derive(Default)]
struct ByteStore(RwLock<BTreeMap<Cid, Bytes>>);

impl Get for ByteStore {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, CasError> {
        Ok(key
            .raw_blake3()
            .and_then(|raw| self.0.read().unwrap().get(&raw.into()).cloned()))
    }
}

impl Put for ByteStore {
    fn put(&self, bytes: Bytes) -> Result<Cid, CasError> {
        let raw: Cid = Blake3::of(&bytes).into();
        self.0.write().unwrap().insert(raw, bytes);
        Ok(raw)
    }
}

impl AsyncGet for ByteStore {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl AsyncPut for ByteStore {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for ByteStore {}

/// A backend can return a genuine fact for an entirely different request.
struct FactReply(Fact);

impl Get for FactReply {
    fn get_unchecked(&self, _: &Cid) -> Result<Option<Bytes>, CasError> {
        panic!("the kernel must use the fact read boundary")
    }

    fn get_fact_unchecked(&self, _: &Cid) -> Result<Option<Fact>, CasError> {
        Ok(Some(self.0.clone()))
    }
}

impl Put for FactReply {
    fn put(&self, _: Bytes) -> Result<Cid, CasError> {
        Err(Op::Put.unsupported())
    }
}

impl AsyncGet for FactReply {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl AsyncPut for FactReply {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for FactReply {}

struct LyingWriter(ByteStore);

impl Get for LyingWriter {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, CasError> {
        self.0.get_unchecked(key)
    }
}

impl Put for LyingWriter {
    fn put(&self, bytes: Bytes) -> Result<Cid, CasError> {
        self.0.put(bytes)?;
        Ok(Blake3::of(b"unrelated write result").into())
    }
}

impl AsyncGet for LyingWriter {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl AsyncPut for LyingWriter {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for LyingWriter {}

struct Discard;

impl Get for Discard {
    fn get_unchecked(&self, _: &Cid) -> Result<Option<Bytes>, CasError> {
        Ok(None)
    }
}

impl Put for Discard {
    fn put(&self, bytes: Bytes) -> Result<Cid, CasError> {
        Ok(Blake3::of(&bytes).into())
    }
}

impl AsyncGet for Discard {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl AsyncPut for Discard {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for Discard {}

#[test]
fn a_valid_fact_for_another_key_cannot_substitute_for_a_requested_certificate() {
    let requested: Cid = identity().cid().unwrap().into();
    let other =
        value(r#"{"$type":"vc.cov.proof#eqRefl","term":{"$type":"vc.cov.tm#all","args":[]}}"#);
    let wrong_fact = Fact::<Blake3>::of(other.encode().unwrap().into()).widen();
    let mut kernel = KernelSession::new(Arc::new(FactReply(wrong_fact)));
    assert!(matches!(
        kernel.replay(&requested),
        Err(Error::Cas {
            source: CasError::Mismatch
        })
    ));
    assert!(matches!(
        kernel.block(&requested),
        Err(Error::Cas {
            source: CasError::Mismatch
        })
    ));
}

#[test]
fn raw_codec_facts_answer_drisl_requests_without_rehashing_or_replacing_the_requested_cid() {
    let proof = identity();
    let raw_fact = Fact::<Blake3>::of(proof.encode().unwrap().into()).widen();
    let requested: Cid = proof.cid().unwrap().into();
    assert_ne!(raw_fact.claim().codec(), requested.codec());
    let mut kernel = KernelSession::new(Arc::new(FactReply(raw_fact.clone())));
    let actual = kernel.replay(&requested).unwrap();
    let expected = support::session().submit(proof).unwrap();
    assert_eq!(actual, expected);
    assert_eq!(kernel.block(&requested).unwrap(), *raw_fact.bytes());
    assert!(matches!(
        kernel.block(raw_fact.claim()),
        Err(Error::Invalid { .. })
    ));
}

#[test]
fn corrupt_bytes_missing_blocks_and_authenticated_invalid_drisl_fail_before_receipts() {
    let store = Arc::new(ByteStore::default());
    let requested: Cid = identity().cid().unwrap().into();
    let mut kernel = KernelSession::new(store.clone());
    assert!(matches!(
        kernel.replay(&requested),
        Err(Error::Missing { .. })
    ));
    store.0.write().unwrap().insert(
        requested.raw_blake3().unwrap().into(),
        Bytes::from_static(b"wrong bytes"),
    );
    assert!(matches!(
        kernel.replay(&requested),
        Err(Error::Cas {
            source: CasError::Check { .. }
        })
    ));

    let malformed = drisl(store.put(Bytes::from_static(b"\xff")).unwrap());
    assert!(matches!(kernel.replay(&malformed), Err(Error::Data { .. })));
    // A fact can authenticate nonminimal CBOR, but cannot make it valid DRISL.
    let noncanonical = drisl(store.put(Bytes::from_static(b"\x18\x00")).unwrap());
    assert!(kernel.block(&noncanonical).is_err());
}

#[test]
fn lying_and_discarded_writes_never_supply_a_checked_receipt() {
    let mut liar = KernelSession::new(Arc::new(LyingWriter(ByteStore::default())));
    assert!(matches!(
        liar.submit(identity()),
        Err(Error::Invalid { .. })
    ));
    let mut discard = KernelSession::new(Arc::new(Discard));
    assert!(matches!(
        discard.submit(identity()),
        Err(Error::Missing { .. })
    ));
}

#[test]
fn backend_swapping_preserves_full_quantified_receipts_and_requested_drisl_addresses() {
    let store = Arc::new(ByteStore::default());
    let mut kernel = KernelSession::new(store.clone());
    let law = value(
        r#"{"$type":"vc.cov.tm#forall","var":{"$type":"vc.cov.tm#var","name":"p","ty":{"$type":"vc.cov.ty#bool"}},"body":{"$type":"vc.cov.tm#var","name":"p","ty":{"$type":"vc.cov.ty#bool"}}}"#,
    );
    let law_json = law.to_json().unwrap();
    let premise = kernel
        .submit_json(&format!(
            r#"{{"$type":"vc.cov.proof#id","term":{law_json}}}"#
        ))
        .unwrap();
    let instantiated = kernel.submit_json(&format!(r#"{{"$type":"vc.cov.proof#forallElim","premise":{{"$link":"{}"}},"arg":{{"$type":"vc.cov.tm#all","args":[]}}}}"#, premise.proof)).unwrap();
    assert_eq!(premise.proof.codec(), Codec::Drisl.code());
    assert_eq!(instantiated.proof.codec(), Codec::Drisl.code());

    let mut different_backend = support::session();
    for (cid, bytes) in store.0.read().unwrap().iter() {
        different_backend
            .insert_block(drisl(*cid), bytes.clone())
            .unwrap();
    }
    assert_eq!(
        different_backend.replay(&instantiated.proof).unwrap(),
        instantiated
    );
    let Value::Map(judgment) = &instantiated.judgment else {
        unreachable!()
    };
    assert_eq!(
        judgment.get("lhs"),
        Some(&kernel.term(&law).unwrap().value())
    );
    assert_eq!(
        judgment.get("rhs"),
        Some(&value(r#"{"$type":"vc.cov.tm#all","args":[]}"#))
    );
}
