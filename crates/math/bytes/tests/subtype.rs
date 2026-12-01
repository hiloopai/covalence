use std::sync::Arc;

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelSession, Tm, TmKind, Ty, Value};
use covalence_math_bytes::{
    abs_declaration, byte_type, descriptor, predicate, prove_representation, prove_subtype,
    rep_declaration, special,
};
use covalence_math_nat::{Nat, StandardDefinitions, application, bool_type, literal};
use serde_json::json;

fn installed() -> (Arc<MemoryCas>, KernelSession) {
    let cas = Arc::new(MemoryCas::default());
    let mut session = KernelSession::new(cas.clone());
    StandardDefinitions::install(|body| session.define_json(body).map(|cid| cid.to_string()))
        .unwrap();
    (cas, session)
}

fn canonical(json: serde_json::Value) -> Value {
    covalence_math_nat::special::value(json)
}

#[test]
fn byte_is_checked_closed_nat_subtype_and_has_exact_freshly_replayed_laws() {
    let (cas, mut session) = installed();
    let proofs = prove_subtype(|step| {
        session
            .submit_json(step)
            .map(|receipt| receipt.proof.to_string())
    })
    .unwrap();
    let predicate = Tm::decode(cas.as_ref(), &canonical(predicate())).unwrap();
    let witness = Tm::nat(Nat::ZERO);
    let nonempty = session.theorem(&proofs.nonempty.parse().unwrap()).unwrap();
    assert_eq!(nonempty.seq().lhs, Tm::truth());
    assert_eq!(
        nonempty.seq().rhs,
        Tm::app(predicate.clone(), witness.clone()).unwrap()
    );
    let subtype =
        covalence_tcb_kernel::define_subtype(cas.as_ref(), &predicate, &witness, &nonempty)
            .unwrap();
    assert_eq!(subtype.cid, special::BYTE_SUBTYPE_CID.into());
    assert_eq!(subtype.ty.value(), canonical(byte_type()));
    assert_eq!(
        subtype.ty,
        Ty::constant(special::BYTE_SUBTYPE_CID.into()).unwrap()
    );
    assert_eq!(
        subtype.abs.value(),
        canonical(covalence_math_nat::typed_symbol(
            special::BYTE_ABS_DEF_CID.to_string(),
            covalence_math_nat::arrow(covalence_math_nat::nat_type(), byte_type())
        ))
    );
    assert_eq!(
        Value::decode(&session.block(&subtype.cid).unwrap()).unwrap(),
        canonical(descriptor())
    );
    assert_eq!(
        Value::decode(&session.block(&special::BYTE_ABS_DEF_CID.into()).unwrap()).unwrap(),
        canonical(abs_declaration())
    );
    assert_eq!(
        Value::decode(&session.block(&special::BYTE_REP_DEF_CID.into()).unwrap()).unwrap(),
        canonical(rep_declaration())
    );
    let expected = [subtype.abs_rep.seq().value(), subtype.rep_abs.seq().value()];
    let names = [proofs.abs_rep, proofs.rep_abs];
    for (name, judgment) in names.iter().zip(&expected) {
        let theorem = session.theorem(&name.parse().unwrap()).unwrap();
        assert_eq!(&theorem.seq().value(), judgment);
        assert_eq!(theorem.seq().lhs, Tm::truth());
        assert!(theorem.seq().rhs.free_vars().is_empty());
    }
    let mut fresh = KernelSession::new(Arc::new(MemoryCas::default()));
    for fact in cas.facts() {
        let value = Value::decode(fact.bytes()).unwrap();
        fresh
            .insert_block(value.cid().unwrap().into(), fact.bytes().clone())
            .unwrap();
    }
    assert_eq!(fresh.checked_len(), 0);
    for (name, judgment) in names.iter().zip(&expected) {
        assert_eq!(
            &fresh.replay(&name.parse().unwrap()).unwrap().judgment,
            judgment
        );
    }
}

#[test]
fn membership_has_exact_0_255_256_boundaries_and_forged_witnesses_never_grant_truth() {
    let (cas, mut session) = installed();
    for (n, expected) in [(0_u16, true), (255, true), (256, false), (257, false)] {
        let instance = application(&predicate(), &literal(&Nat::from(n)), bool_type());
        let term = Tm::decode(cas.as_ref(), &canonical(instance)).unwrap();
        let reduced = covalence_tcb_kernel::Thm::reduce(&term, None).unwrap();
        let TmKind::Eq(args) = reduced.seq().rhs.kind() else {
            panic!("expected equality");
        };
        assert_eq!(args.last(), Some(&Tm::bool(expected)));
    }
    let proofs = prove_subtype(|step| {
        session
            .submit_json(step)
            .map(|receipt| receipt.proof.to_string())
    })
    .unwrap();
    let law = |witness, premise: String| {
        json!({"$type":"vc.cov.proof#subtypeRepAbs",
        "predicate":predicate(), "witness":witness, "premise":{"$link":premise}})
    };
    assert!(
        session
            .submit_json(&law(literal(&Nat::from(256_u16)), proofs.nonempty.clone()).to_string())
            .is_err()
    );
    let assumed = session
        .submit_json(
            &json!({"$type":"vc.cov.proof#id",
        "term":application(&predicate(), &literal(&Nat::ZERO), bool_type())})
            .to_string(),
        )
        .unwrap();
    assert!(
        session
            .submit_json(&law(literal(&Nat::ZERO), assumed.proof.to_string()).to_string())
            .is_err()
    );
    let nonempty = session.theorem(&proofs.nonempty.parse().unwrap()).unwrap();
    let sequent = session.intern(nonempty.seq().value()).unwrap();
    assert!(
        session
            .submit_json(&law(literal(&Nat::ZERO), sequent.to_string()).to_string())
            .is_err()
    );
    assert!(session.replay(&special::BYTE_SUBTYPE_CID.into()).is_err());
}

#[test]
fn subtype_callback_failure_stops_at_every_inference() {
    for stop in 1..=6 {
        let (_, mut session) = installed();
        let mut calls = 0;
        let result = prove_subtype(|step| {
            calls += 1;
            if calls == stop {
                Err("unavailable")
            } else {
                Ok(session.submit_json(step).unwrap().proof.to_string())
            }
        });
        assert_eq!(calls, stop);
        assert_eq!(result.unwrap_err(), "unavailable");
    }
}

#[test]
fn byte_representation_is_derived_from_membership_and_replays_the_exact_equation() {
    let (cas, mut session) = installed();
    let subtype =
        prove_subtype(|step| session.submit_json(step).map(|r| r.proof.to_string())).unwrap();
    let mut checked = vec![];
    for n in [0_u8, 1, 254, 255] {
        let proof = prove_representation(n, &subtype, |step| {
            session.submit_json(step).map(|r| r.proof.to_string())
        })
        .unwrap();
        let theorem = session.theorem(&proof.parse().unwrap()).unwrap();
        let expected = Tm::decode(cas.as_ref(), &canonical(json!({"$type":"vc.cov.tm#eq", "args":[
            covalence_math_bytes::representation(&covalence_math_bytes::byte_literal(n)), literal(&Nat::from(n)),
        ]}))).unwrap();
        assert_eq!(theorem.seq().lhs, Tm::truth());
        assert_eq!(theorem.seq().rhs, expected);
        checked.push((proof, theorem.seq().value()));
    }
    let mut fresh = KernelSession::new(Arc::new(MemoryCas::default()));
    for fact in cas.facts() {
        fresh
            .insert_block(
                Value::decode(fact.bytes()).unwrap().cid().unwrap().into(),
                fact.bytes().clone(),
            )
            .unwrap();
    }
    for (proof, judgment) in checked {
        assert_eq!(
            fresh.replay(&proof.parse().unwrap()).unwrap().judgment,
            judgment
        );
    }
}
