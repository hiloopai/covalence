use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelLimits, KernelSession, ListOp, Tm, TmKind, Ty, Value, Var};
use serde_json::json;
use std::{collections::BTreeMap, sync::Arc};
fn value(v: serde_json::Value) -> Value {
    Value::from_json(&v.to_string()).unwrap()
}
fn j(v: Value) -> serde_json::Value {
    serde_json::from_str(&v.to_json().unwrap()).unwrap()
}
fn submit(s: &mut KernelSession, v: serde_json::Value) -> covalence_kernel::Receipt {
    s.submit(value(v)).unwrap()
}
fn link(cid: covalence_kernel::Cid) -> serde_json::Value {
    json!({"$link":cid.to_string()})
}
#[test]
fn explicit_scheme_definition_and_merged_instantiation_replay_identical_full_sequents() {
    let store = Arc::new(MemoryCas::default());
    let mut session = KernelSession::new(store.clone());
    let a = Ty::variable("A").unwrap();
    let b = Ty::variable("B").unwrap();
    let x = Var::new("x", a.clone()).unwrap();
    let y = Var::new("x", b.clone()).unwrap();
    let body = Tm::lambda(x.clone(), Tm::lambda(y, x.term()));
    let definition = session
        .define(value(
            json!({"$type":"vc.cov.def#schemeTerm","params":["A","B"],"body":j(body.value())}),
        ))
        .unwrap();
    let instance = Tm::scheme(
        store.as_ref(),
        definition,
        vec![Ty::variable("X").unwrap(), Ty::variable("Y").unwrap()],
    )
    .unwrap();
    let delta = submit(
        &mut session,
        json!({"$type":"vc.cov.proof#defElim","term":j(instance.value())}),
    );
    let instantiated = submit(
        &mut session,
        json!({"$type":"vc.cov.proof#typeInst","premise":link(delta.proof),"types":{"X":j(Ty::nat().value()),"Y":j(Ty::nat().value())}}),
    );
    let types = BTreeMap::from([("X".into(), Ty::nat()), ("Y".into(), Ty::nat())]);
    let native = session
        .theorem(&delta.proof)
        .unwrap()
        .instantiate_types(&types)
        .unwrap();
    assert_eq!(native.seq().value(), instantiated.judgment);
    let final_term = Tm::scheme(store.as_ref(), definition, vec![Ty::nat(), Ty::nat()]).unwrap();
    let direct = submit(
        &mut session,
        json!({"$type":"vc.cov.proof#defElim","term":j(final_term.value())}),
    );
    assert_eq!(direct.judgment, instantiated.judgment);
    let mut fresh = KernelSession::new(Arc::new(MemoryCas::default()));
    for fact in store.facts() {
        let cid = Value::decode(fact.bytes()).unwrap().cid().unwrap().into();
        fresh.insert_block(cid, fact.bytes().clone()).unwrap();
    }
    assert_eq!(fresh.checked_len(), 0);
    assert_eq!(
        fresh.replay(&instantiated.proof).unwrap().judgment,
        instantiated.judgment
    );
    assert!(Tm::scheme(store.as_ref(), definition, vec![a]).is_err());
    let before = store.facts().len();
    assert!(
        session
            .define(value(
                json!({"$type":"vc.cov.def#schemeTerm","params":["A"],"body":j(body.value())})
            ))
            .is_err()
    );
    assert_eq!(store.facts().len(), before);
    assert!(
        session
            .submit(value(
                json!({"$type":"vc.cov.proof#defElim","term":j(final_term.value()),"rhs":false})
            ))
            .is_err()
    );
}
#[test]
fn induction_certificates_replay_cases_and_reject_fake_steps_and_judgment_addresses() {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let xs = Var::new("xs", Ty::list(Ty::nat())).unwrap();
    let h = Var::new("h", Ty::nat()).unwrap();
    let t = Var::new("t", xs.ty().clone()).unwrap();
    let proposition = Tm::eq(vec![xs.term(), xs.term()]).unwrap();
    let nil = Tm::list(Ty::nat(), vec![]).unwrap();
    let base = submit(
        &mut session,
        json!({"$type":"vc.cov.proof#eqRefl","term":j(nil.value())}),
    );
    let hypothesis = proposition.substitute(&xs, &t.term()).unwrap();
    let context = Tm::all(vec![Tm::truth(), hypothesis.clone()]).unwrap();
    let cons = Tm::cons(h.term(), t.term()).unwrap();
    let step = submit(
        &mut session,
        json!({"$type":"vc.cov.proof#eqRefl","term":j(cons.value()),"lhs":j(context.value())}),
    );
    let certificate = json!({"$type":"vc.cov.proof#listInd","var":j(xs.term().value()),"head":j(h.term().value()),"tail":j(t.term().value()),"predicate":j(proposition.value()),"base":link(base.proof),"step":link(step.proof)});
    let theorem = submit(&mut session, certificate.clone());
    assert_eq!(
        theorem.judgment,
        session.theorem(&theorem.proof).unwrap().seq().value()
    );
    let wrong_step = submit(
        &mut session,
        json!({"$type":"vc.cov.proof#eqRefl","term":j(cons.value()),"lhs":j(hypothesis.value())}),
    );
    let mut forged = certificate.clone();
    forged["step"] = link(wrong_step.proof);
    assert!(session.submit(value(forged)).is_err());
    let judgment = session.intern(theorem.judgment).unwrap();
    let mut forged = certificate;
    forged["base"] = link(judgment);
    assert!(session.submit(value(forged)).is_err());
    assert!(session.replay(&judgment).is_err());
}
#[test]
fn list_and_packed_certificate_routes_obey_session_profiles_without_exposing_results() {
    let mut limits = KernelLimits::default();
    limits.reduction.max_work = 0;
    let mut session = KernelSession::with_limits(Arc::new(MemoryCas::default()), limits);
    let list = Tm::list(Ty::nat(), vec![Tm::nat(1u8)]).unwrap();
    let len = Tm::app(Tm::list_op(ListOp::Len, Ty::nat(), None).unwrap(), list).unwrap();
    for rule in ["vc.cov.proof#termReduce", "vc.cov.proof#listReduce"] {
        assert!(
            session
                .submit(value(json!({"$type":rule,"term":j(len.value())})))
                .is_err()
        );
    }
    let n = Var::new("n", Ty::nat()).unwrap();
    let bytes = Tm::packed_bytes(Tm::lambda(n.clone(), n.term()), Vec::<u8>::new().into()).unwrap();
    assert!(
        session
            .submit(value(
                json!({"$type":"vc.cov.proof#packedExpand","term":j(bytes.value())})
            ))
            .is_err()
    );
    assert_eq!(session.checked_len(), 0);
    assert!(matches!(len.kind(), TmKind::App(..)));
}
