//! The library fixture shared by the integration tests and the `domain` example.
#![allow(dead_code)]

use std::collections::HashSet;
use std::sync::Arc;

use covalence_app_prover::{Checker, Proof, Text, Theory, check, pin, put_text};
use covalence_cas_object_index::{Commit, ObjectId, ObjectIndex};
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Get, Put, map};
use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn, O256};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

pub const SYNTAX: &[u8] = include_bytes!("../../fixtures/prop-syntax.mm");
pub const AXIOMS: &[u8] = include_bytes!("../../fixtures/hilbert-v1.mm");
pub const SYL_AXIOMS: &[u8] = include_bytes!("../../fixtures/hilbert-syl.mm");
pub const ANY_AXIOMS: &[u8] = include_bytes!("../../fixtures/hilbert-any.mm");
pub const LEMMAS: &[u8] = include_bytes!("../../fixtures/lemmas.mm");
pub const IDI: &[u8] = include_bytes!("../../fixtures/idi.mm");
pub const IDI_BAD: &[u8] = include_bytes!("../../fixtures/idi-bad.mm");
pub const SYL_CERT: &[u8] = include_bytes!("../../fixtures/syl-cert.mm");
pub const SYL_CERT_BAD: &[u8] = include_bytes!("../../fixtures/syl-cert-bad.mm");
pub const ANY_CERT: &[u8] = include_bytes!("../../fixtures/any-cert.mm");
/// Library text that is registered by hash only and never stored.
pub const REMOTE: &[u8] = b"$( a library that was announced but never uploaded $)\n";

pub fn id(n: u8) -> ObjectId {
    ObjectId(O256::from_array([n; 32]))
}

pub fn grammar_id() -> ObjectId {
    id(1)
}
pub fn lemmas_id() -> ObjectId {
    id(2)
}
/// The proof object: valid at A, invalid at B.
pub fn proof_id() -> ObjectId {
    id(3)
}
/// A second proof object at A whose text is wrong.
pub fn bad_id() -> ObjectId {
    id(4)
}
pub fn remote_id() -> ObjectId {
    id(5)
}
/// A proof object of the detached commit that imports the remote library.
pub fn wide_id() -> ObjectId {
    id(6)
}

pub struct Fixture {
    pub theory: Cid<Bdasl>,
    pub checker: Cid<Bdasl>,
    pub syntax: Cid<Bdasl>,
    pub axioms: Cid<Bdasl>,
    pub lemmas: Cid<Bdasl>,
    pub idi: Cid<Bdasl>,
    pub idi_bad: Cid<Bdasl>,
    pub remote: Cid<Bdasl>,
    /// Root commit: valid proof object, invalid second object.
    pub a: Cid<Bdasl>,
    /// A new root commit replacing A: the proof object now names the bad text.
    pub b: Cid<Bdasl>,
    /// A child of A, never published, importing a library known only by hash.
    pub detached: Cid<Bdasl>,
}

fn commit(
    cas: &Arc<dyn Cas>,
    state: &ObjectIndex,
    parents: Vec<Cid<Bdasl>>,
    message: &str,
) -> Cid<Bdasl> {
    Commit {
        state: state.root(),
        parents,
        metadata: map([("message", Value::String(message.into()))]),
    }
    .store(&**cas)
    .unwrap()
}

pub fn theory(cas: &Arc<dyn Cas>, name: &str, axioms: &[u8]) -> Cid<Bdasl> {
    Theory {
        name: name.into(),
        syntax: put_text(&**cas, SYNTAX).unwrap(),
        axioms: put_text(&**cas, axioms).unwrap(),
    }
    .store(&**cas)
    .unwrap()
}

pub fn fixture(cas: &Arc<dyn Cas>) -> Fixture {
    let text = |bytes: &[u8]| put_text(&**cas, bytes).unwrap();
    let theory_cid = theory(cas, "hilbert-implication", AXIOMS);
    let checker = Checker::current(theory_cid).store(&**cas).unwrap();
    let (syntax, lemmas, idi, idi_bad) = (text(SYNTAX), text(LEMMAS), text(IDI), text(IDI_BAD));
    let proof = |text| {
        Proof {
            text,
            target: "idi".into(),
            syntax: grammar_id(),
            imports: vec![lemmas_id()],
        }
        .value()
    };
    let base = ObjectIndex::empty(cas.clone())
        .unwrap()
        .put(
            grammar_id(),
            &Text {
                syntax: true,
                text: syntax,
            }
            .value(),
        )
        .unwrap()
        .put(
            lemmas_id(),
            &Text {
                syntax: false,
                text: lemmas,
            }
            .value(),
        )
        .unwrap();
    let state_a = base
        .put(proof_id(), &proof(idi))
        .unwrap()
        .put(bad_id(), &proof(idi_bad))
        .unwrap();
    let a = commit(cas, &state_a, vec![], "A: idi and a broken copy");
    let state_b = base.put(proof_id(), &proof(idi_bad)).unwrap();
    let b = commit(
        cas,
        &state_b,
        vec![],
        "B: rewritten history; idi now broken",
    );
    let remote = Cid::<Bdasl>::of(Codec::Raw, HashFn::Blake3, REMOTE);
    let state_d = state_a
        .put(
            remote_id(),
            &Text {
                syntax: false,
                text: remote,
            }
            .value(),
        )
        .unwrap()
        .put(
            wide_id(),
            &Proof {
                text: idi,
                target: "idi".into(),
                syntax: grammar_id(),
                imports: vec![lemmas_id(), remote_id()],
            }
            .value(),
        )
        .unwrap();
    let detached = commit(
        cas,
        &state_d,
        vec![a],
        "A': imports a library known only by hash",
    );
    Fixture {
        theory: theory_cid,
        checker,
        syntax,
        axioms: text(AXIOMS),
        lemmas,
        idi,
        idi_bad,
        remote,
        a,
        b,
        detached,
    }
}

/// Store a request pinning what `commit` binds for `object`.
pub fn request(
    cas: &Arc<dyn Cas>,
    commit: Cid<Bdasl>,
    object: ObjectId,
    checker: Cid<Bdasl>,
) -> Cid<Bdasl> {
    pin(cas.clone(), commit, object, checker)
        .unwrap()
        .store(&**cas)
        .unwrap()
}

/// A view of a store that lacks some blocks, or returns wrong bytes for some.
pub struct Faulty {
    pub inner: Arc<dyn Cas>,
    pub hidden: HashSet<Cid<Bdasl>>,
    pub corrupt: HashSet<Cid<Bdasl>>,
}

impl Faulty {
    pub fn hiding(
        inner: Arc<dyn Cas>,
        hidden: impl IntoIterator<Item = Cid<Bdasl>>,
    ) -> Arc<dyn Cas> {
        Arc::new(Self {
            inner,
            hidden: hidden.into_iter().collect(),
            corrupt: HashSet::new(),
        })
    }

    fn fault(&self, key: &Cid, bytes: Option<Bytes>) -> Option<Bytes> {
        let Ok(cid) = Cid::<Bdasl>::try_from(*key) else {
            return bytes;
        };
        if self.hidden.contains(&cid) {
            return None;
        }
        if self.corrupt.contains(&cid) {
            return bytes.map(|b| {
                let mut v = b.to_vec();
                v.push(b' ');
                Bytes::from(v)
            });
        }
        bytes
    }
}

impl Get for Faulty {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
        Ok(self.fault(key, self.inner.get_unchecked(key)?))
    }
}

impl AsyncGet for Faulty {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        Box::pin(async move { Ok(self.fault(key, self.inner.aget_unchecked(key).await?)) })
    }
}

impl Put for Faulty {
    fn put(&self, bytes: Bytes) -> Result<Cid, covalence_cas_trait::Error> {
        self.inner.put(bytes)
    }
}

impl AsyncPut for Faulty {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        self.inner.aput(bytes)
    }
}

impl Cas for Faulty {}

/// Check a request and expect a stored verdict.
pub fn decided(
    cas: &Arc<dyn Cas>,
    request: Cid<Bdasl>,
) -> (
    Cid<Bdasl>,
    covalence_app_prover::Verdict,
    covalence_app_prover::Dependencies,
) {
    match check(cas.clone(), request).unwrap() {
        covalence_app_prover::Outcome::Decided {
            cid,
            verdict,
            dependencies,
        } => (cid, *verdict, *dependencies),
        other => panic!("expected a verdict, got {other:?}"),
    }
}
