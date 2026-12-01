use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Get, Op, Put, ready};
use covalence_kernel::{Cid, KernelSession, Receipt, Tm, Ty, TypeOp, Value, Var};
use covalence_lib_data::Bytes;
use serde_json::json;

#[derive(Default)]
struct Store {
    inner: MemoryCas,
    forbidden: Mutex<BTreeSet<Cid>>,
    forbidden_reads: Mutex<Vec<Cid>>,
}

impl Get for Store {
    fn get_unchecked(&self, cid: &Cid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
        if self.forbidden.lock().unwrap().contains(cid) {
            self.forbidden_reads.lock().unwrap().push(*cid);
            return Err(Op::Get.unsupported());
        }
        self.inner.get_unchecked(cid)
    }
}
impl AsyncGet for Store {
    fn aget_unchecked<'a>(&'a self, cid: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(cid))
    }
}
impl Put for Store {
    fn put(&self, bytes: Bytes) -> Result<Cid, covalence_cas_trait::Error> {
        self.inner.put(bytes)
    }
}
impl AsyncPut for Store {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}
impl Cas for Store {}

fn syntax(term: &Tm) -> serde_json::Value {
    serde_json::from_str(&term.value().to_json().unwrap()).unwrap()
}
fn submit(session: &mut KernelSession, value: serde_json::Value) -> Receipt {
    session.submit_json(&value.to_string()).unwrap()
}

#[test]
fn conditional_proofs_replay_without_missing_or_malformed_type_descriptors() {
    let store = Arc::new(Store::default());
    let mut session = KernelSession::new(store.clone());
    let malformed = session
        .intern_json(
            &json!({"$type":"vc.cov.def#typedef","name":"Broken","params":[],"predicate":7})
                .to_string(),
        )
        .unwrap();
    let missing = Value::String("unavailable operator".into())
        .cid()
        .unwrap()
        .into();
    store.forbidden.lock().unwrap().extend([malformed, missing]);
    for cid in [malformed, missing] {
        let ty = Ty::application(TypeOp::new(cid, 3).unwrap(), vec![Ty::bool()]).unwrap();
        let x = Var::new("x", ty.clone()).unwrap();
        let t = Var::new("t", ty).unwrap();
        let p = Var::new("P", Ty::function(t.ty().clone(), Ty::bool())).unwrap();
        let assumption = Tm::forall(x.clone(), Tm::app(p.term(), x.term()).unwrap()).unwrap();
        let identity = submit(
            &mut session,
            json!({"$type":"vc.cov.proof#id","term":syntax(&assumption)}),
        );
        let result = submit(
            &mut session,
            json!({"$type":"vc.cov.proof#forallElim","premise":{"$link":identity.proof.to_string()},"arg":syntax(&t.term())}),
        );
        let theorem = session.theorem(&result.proof).unwrap();
        assert_eq!(theorem.seq().lhs, assumption);
        assert_eq!(theorem.seq().rhs, Tm::app(p.term(), t.term()).unwrap());
        let mut fresh = KernelSession::new(store.clone());
        assert_eq!(fresh.checked_len(), 0);
        assert_eq!(fresh.replay(&result.proof).unwrap(), result);
    }
    assert!(store.forbidden_reads.lock().unwrap().is_empty());
}

#[test]
fn abs_rep_signatures_and_checked_laws_need_no_typedef_descriptor_lookup() {
    let store = Arc::new(Store::default());
    let mut session = KernelSession::new(store.clone());
    let r = Var::new("r", Ty::bool()).unwrap();
    let predicate = Tm::lambda(r, Tm::bool(true));
    let application = Tm::app(predicate, Tm::bool(false)).unwrap();
    let truth = submit(&mut session, json!({"$type":"vc.cov.proof#truth"}));
    let beta = submit(
        &mut session,
        json!({"$type":"vc.cov.proof#beta","term":syntax(&application)}),
    );
    let reverse = submit(
        &mut session,
        json!({"$type":"vc.cov.proof#eqSymm","premise":{"$link":beta.proof.to_string()}}),
    );
    let witness = submit(
        &mut session,
        json!({"$type":"vc.cov.proof#eqMp","equation":{"$link":reverse.proof.to_string()},"premise":{"$link":truth.proof.to_string()}}),
    );
    let definition = session
        .new_basic_type_definition("OpaqueCopy", &witness.proof)
        .unwrap();
    let law = submit(
        &mut session,
        json!({"$type":"vc.cov.proof#typedefAbsRep","name":"OpaqueCopy","premise":{"$link":witness.proof.to_string()}}),
    );
    store.forbidden.lock().unwrap().insert(definition.cid);
    assert_eq!(
        session.term(&definition.abs.value()).unwrap(),
        definition.abs
    );
    assert_eq!(
        session.term(&definition.rep.value()).unwrap(),
        definition.rep
    );
    let x = Var::new("x", definition.ty).unwrap();
    let specialized = submit(
        &mut session,
        json!({"$type":"vc.cov.proof#forallElim","premise":{"$link":law.proof.to_string()},"arg":syntax(&x.term())}),
    );
    let reversed = submit(
        &mut session,
        json!({"$type":"vc.cov.proof#eqSymm","premise":{"$link":specialized.proof.to_string()}}),
    );
    assert_eq!(
        session.theorem(&reversed.proof).unwrap().seq().lhs,
        Tm::truth()
    );
    assert!(store.forbidden_reads.lock().unwrap().is_empty());
    let fake = session.intern(law.judgment).unwrap();
    assert!(
        session.replay(&fake).is_err(),
        "a judgment CID cannot substitute for a checked law"
    );
}

#[test]
fn foundation_admission_does_not_inspect_opaque_operator_or_nominal_links() {
    let store = Arc::new(Store::default());
    let mut session = KernelSession::foundation(store.clone());
    let bad = session.intern_json(&json!({"$type":"vc.cov.def#typedef","name":"Broken","params":[],"predicate":{"$type":"vc.cov.tm#natLit","value":{"$bytes":""}}}).to_string()).unwrap();
    let missing = Value::String("absent foundation operator".into())
        .cid()
        .unwrap()
        .into();
    let ind = covalence_tcb_kernel::foundation::IND_TYPE_CID.into();
    let list = TypeOp::list().cid();
    store
        .forbidden
        .lock()
        .unwrap()
        .extend([bad, missing, ind, list]);
    let types = [
        Ty::constant(bad).unwrap(),
        Ty::application(TypeOp::new(bad, 0).unwrap(), vec![]).unwrap(),
        Ty::application(TypeOp::new(missing, 3).unwrap(), vec![Ty::bool()]).unwrap(),
        Ty::application(TypeOp::new(ind, 1).unwrap(), vec![Ty::bool()]).unwrap(),
        Ty::application(TypeOp::list(), vec![]).unwrap(),
        Ty::application(TypeOp::new(list, 2).unwrap(), vec![Ty::bool(), Ty::bool()]).unwrap(),
    ];
    for ty in types {
        let x = Var::new("x", ty.clone()).unwrap();
        let t = Var::new("t", ty).unwrap();
        let p = Var::new("P", Ty::function(t.ty().clone(), Ty::bool())).unwrap();
        let assumption = Tm::forall(x.clone(), Tm::app(p.term(), x.term()).unwrap()).unwrap();
        let identity = submit(
            &mut session,
            json!({"$type":"vc.cov.proof#id","term":syntax(&assumption)}),
        );
        let result = submit(
            &mut session,
            json!({"$type":"vc.cov.proof#forallElim","premise":{"$link":identity.proof.to_string()},"arg":syntax(&t.term())}),
        );
        assert_eq!(
            session.theorem(&result.proof).unwrap().seq().lhs,
            assumption
        );
        let mut fresh = KernelSession::foundation(store.clone());
        assert_eq!(fresh.replay(&result.proof).unwrap(), result);
    }
    let primitive = Var::new("xs", Ty::list(Ty::bool())).unwrap();
    assert!(session.term(&primitive.term().value()).is_err());
    assert!(store.forbidden_reads.lock().unwrap().is_empty());
}
