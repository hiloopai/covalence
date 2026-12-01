use std::sync::Arc;

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{AdmissionPolicy, Cid, KernelSession, Tm, Ty, Value, Var};
use covalence_tcb_kernel::foundation::{
    IND_TYPE_CID, INFINITY_AXIOM_CID, ind_descriptor, infinity_axiom_value, infinity_statement,
};
use serde_json::json;

fn foundation() -> KernelSession {
    KernelSession::foundation(Arc::new(MemoryCas::default()))
}

fn infinity() -> String {
    json!({"$type":"vc.cov.proof#infinity","axiom":{"$link":INFINITY_AXIOM_CID.to_string()}})
        .to_string()
}

fn syntax(term: &Tm) -> serde_json::Value {
    serde_json::from_str(&term.value().to_json().unwrap()).unwrap()
}

#[test]
fn fixed_infinity_requires_the_exact_authenticated_basis_and_fresh_replay() {
    let mut session = foundation();
    assert_eq!(session.admission_policy(), AdmissionPolicy::Foundation);
    assert!(
        session.submit_json(&infinity()).is_err(),
        "missing facts must fail"
    );
    session.install_foundation().unwrap();
    assert_eq!(
        session.checked_len(),
        0,
        "basis data alone grants no theorem"
    );
    let receipt = session.submit_json(&infinity()).unwrap();
    let theorem = session.theorem(&receipt.proof).unwrap();
    assert_eq!(theorem.seq().lhs, Tm::truth());
    assert_eq!(theorem.seq().rhs, infinity_statement().unwrap());
    assert_eq!(ind_descriptor().cid().unwrap(), IND_TYPE_CID);
    assert_eq!(
        infinity_axiom_value().unwrap().cid().unwrap(),
        INFINITY_AXIOM_CID
    );

    let mut fresh = foundation();
    fresh
        .insert_block(receipt.proof, session.block(&receipt.proof).unwrap())
        .unwrap();
    fresh
        .insert_block(
            INFINITY_AXIOM_CID.into(),
            session.block(&INFINITY_AXIOM_CID.into()).unwrap(),
        )
        .unwrap();
    assert!(
        fresh.replay(&receipt.proof).is_err(),
        "missing transitive Ind dependency"
    );
    assert!(
        fresh
            .insert_block(IND_TYPE_CID.into(), Value::Bool(false).encode().unwrap())
            .is_err()
    );
    fresh
        .insert_block(
            IND_TYPE_CID.into(),
            session.block(&IND_TYPE_CID.into()).unwrap(),
        )
        .unwrap();
    assert_eq!(fresh.replay(&receipt.proof).unwrap(), receipt);
    assert!(
        fresh.replay(&INFINITY_AXIOM_CID.into()).is_err(),
        "axiom data is not a certificate"
    );
    let statement = fresh.intern(infinity_statement().unwrap().value()).unwrap();
    assert!(
        fresh.replay(&statement).is_err(),
        "statement address is not authority"
    );
}

#[test]
fn infinity_admission_has_no_caller_formula_or_arbitrary_axiom_escape() {
    let mut session = foundation();
    session.install_foundation().unwrap();
    for value in [
        json!({"$type":"vc.cov.proof#infinity","axiom":{"$link":IND_TYPE_CID.to_string()}}),
        json!({"$type":"vc.cov.proof#infinity","axiom":{"$link":INFINITY_AXIOM_CID.to_string()},"statement":{"$type":"vc.cov.tm#boolLit","value":false}}),
        json!({"$type":"vc.cov.proof#axiom","statement":{"$type":"vc.cov.tm#boolLit","value":false}}),
        json!({"$type":"vc.cov.proof#truth","lhs":{"$type":"vc.cov.ty#nat"}}),
    ] {
        assert!(session.submit_json(&value.to_string()).is_err());
    }
    assert_eq!(session.checked_len(), 0);
}

#[test]
fn foundation_denies_primitive_semantics_in_transitive_closed_definitions() {
    let cas = Arc::new(MemoryCas::default());
    let mut full = KernelSession::new(cas.clone());
    let n = Var::new("n", Ty::nat()).unwrap();
    let first = full
        .define(Tm::lambda(n.clone(), n.term()).value())
        .unwrap();
    let first_constant = Tm::constant(full.cas().as_ref(), first).unwrap();
    let second = full
        .define(Tm::lambda(n.clone(), Tm::app(first_constant, n.term()).unwrap()).value())
        .unwrap();
    let second_constant = Tm::constant(full.cas().as_ref(), second).unwrap();
    let restricted = KernelSession::foundation(cas);
    assert!(
        restricted.term(&second_constant.value()).is_err(),
        "legacy semantics behind two authenticated definitions"
    );
    assert!(restricted.term(&Ty::list(Ty::bool()).value()).is_err());

    let mut restricted = foundation();
    for tag in [
        "natInd",
        "natReduce",
        "natrecReduce",
        "listInd",
        "listReduce",
        "packedExpand",
    ] {
        let value = json!({"$type":format!("vc.cov.proof#{tag}")});
        assert!(restricted.submit_json(&value.to_string()).is_err());
    }
    for term in [Tm::nat(0u8), Tm::succ(n.term()).unwrap()] {
        let value = json!({"$type":"vc.cov.proof#eqRefl","term":syntax(&term)});
        assert!(restricted.submit_json(&value.to_string()).is_err());
    }
}

#[test]
fn conservative_definition_intro_replays_closed_polymorphic_bodies_only() {
    let mut session = foundation();
    let a = Ty::variable("A").unwrap();
    let x = Var::new("x", a.clone()).unwrap();
    let body = Tm::lambda(x.clone(), x.term());
    let certificate = json!({"$type":"vc.cov.proof#defIntro","params":["A"],"body":syntax(&body)});
    let result = session.submit_json(&certificate.to_string()).unwrap();
    let theorem = session.theorem(&result.proof).unwrap();
    assert_eq!(theorem.seq().lhs, Tm::truth());
    let mut fresh = foundation();
    fresh
        .insert_block(result.proof, session.block(&result.proof).unwrap())
        .unwrap();
    assert_eq!(fresh.replay(&result.proof).unwrap(), result);
    for (params, body) in [
        (json!([]), x.term()),
        (json!([]), Tm::lambda(x.clone(), x.term())),
        (json!(["A", "A"]), Tm::lambda(x.clone(), x.term())),
        (json!(["B"]), Tm::lambda(x.clone(), x.term())),
    ] {
        assert!(
            session
                .submit_json(
                    &json!({"$type":"vc.cov.proof#defIntro","params":params,"body":syntax(&body)})
                        .to_string()
                )
                .is_err()
        );
    }
    let data: Cid = result.judgment.cid().unwrap().into();
    session.intern(result.judgment).unwrap();
    assert!(session.replay(&data).is_err());
}
