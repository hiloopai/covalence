use std::sync::Arc;

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{Cid, KernelSession, Tm, TmKind, Ty, Value, Var};
use covalence_math_nat::{Nat, StandardDefinitions, application, bool_type, literal};
use serde_json::json;

fn installed() -> (Arc<MemoryCas>, KernelSession, StandardDefinitions) {
    let cas = Arc::new(MemoryCas::default());
    let mut session = KernelSession::new(cas.clone());
    let standard =
        StandardDefinitions::install(|body| session.define_json(body).map(|cid| cid.to_string()))
            .unwrap();
    (cas, session, standard)
}

fn checked(session: &mut KernelSession, step: &str) -> covalence_kernel::Result<String> {
    session
        .submit_json(step)
        .map(|receipt| receipt.proof.to_string())
}

fn decode(cas: &MemoryCas, json: &serde_json::Value) -> Tm {
    Tm::decode(cas, &Value::from_json(&json.to_string()).unwrap()).unwrap()
}

#[test]
fn checked_nonzero_natural_subtype_has_exact_conditional_representation_laws_and_fresh_replay() {
    let (cas, mut session, standard) = installed();
    let proofs = standard
        .prove_nonzero_subtype(|step| checked(&mut session, step))
        .unwrap();
    let nonempty = session.theorem(&proofs.nonempty.parse().unwrap()).unwrap();
    let predicate = decode(&cas, &standard.nonzero_predicate());
    let witness = Tm::nat(Nat::from(1_u8));
    assert_eq!(nonempty.seq().lhs, Tm::truth());
    assert_eq!(
        nonempty.seq().rhs,
        Tm::app(predicate.clone(), witness.clone()).unwrap()
    );
    assert!(nonempty.seq().rhs.free_vars().is_empty());
    let subtype =
        covalence_tcb_kernel::define_subtype(cas.as_ref(), &predicate, &witness, &nonempty)
            .unwrap();
    assert_ne!(subtype.ty, Ty::nat());
    assert_eq!(
        subtype.abs.ty(),
        &Ty::function(Ty::nat(), subtype.ty.clone())
    );
    assert_eq!(
        subtype.rep.ty(),
        &Ty::function(subtype.ty.clone(), Ty::nat())
    );
    let x = Var::new("x", subtype.ty.clone()).unwrap();
    let y = Var::new("y", Ty::nat()).unwrap();
    let expected_abs_rep = Tm::forall(
        x.clone(),
        Tm::eq(vec![
            Tm::app(
                subtype.abs.clone(),
                Tm::app(subtype.rep.clone(), x.term()).unwrap(),
            )
            .unwrap(),
            x.term(),
        ])
        .unwrap(),
    )
    .unwrap();
    let expected_rep_abs = Tm::forall(
        y.clone(),
        Tm::eq(vec![
            Tm::app(predicate.clone(), y.term()).unwrap(),
            Tm::eq(vec![
                Tm::app(
                    subtype.rep.clone(),
                    Tm::app(subtype.abs.clone(), y.term()).unwrap(),
                )
                .unwrap(),
                y.term(),
            ])
            .unwrap(),
        ])
        .unwrap(),
    )
    .unwrap();
    let law_proofs = [proofs.abs_rep, proofs.rep_abs];
    let expected = [expected_abs_rep, expected_rep_abs];
    let mut judgments = vec![];
    for (proof, rhs) in law_proofs.iter().zip(&expected) {
        let proof: Cid = proof.parse().unwrap();
        let theorem = session.theorem(&proof).unwrap();
        assert_eq!(theorem.seq().lhs, Tm::truth());
        assert_eq!(&theorem.seq().rhs, rhs);
        assert!(theorem.seq().rhs.free_vars().is_empty());
        judgments.push(session.replay(&proof).unwrap().judgment);
    }
    // The descriptor is acyclic and neither law grants an unconditional
    // rep(abs n)=n for arbitrary n. Its defining predicate and witness are data.
    let descriptor = Value::decode(&session.block(&subtype.cid).unwrap()).unwrap();
    let Value::Map(fields) = descriptor else {
        panic!("expected descriptor record");
    };
    assert_eq!(fields.get("source"), Some(&Ty::nat().value()));
    assert_eq!(fields.get("predicate"), Some(&predicate.value()));
    assert_eq!(fields.get("witness"), Some(&witness.value()));
    assert_eq!(fields.len(), 4);
    let mut fresh = KernelSession::new(Arc::new(MemoryCas::default()));
    for fact in cas.facts() {
        let canonical = Value::decode(fact.bytes()).unwrap();
        fresh
            .insert_block(canonical.cid().unwrap().into(), fact.bytes().clone())
            .unwrap();
    }
    assert_eq!(fresh.checked_len(), 0);
    for (proof, judgment) in law_proofs.iter().zip(judgments) {
        assert_eq!(
            fresh.replay(&proof.parse().unwrap()).unwrap().judgment,
            judgment
        );
    }
}

#[test]
fn subtype_laws_reject_wrong_witness_assumptions_and_authenticated_judgment_ids() {
    let (cas, mut session, standard) = installed();
    let proofs = standard
        .prove_nonzero_subtype(|step| checked(&mut session, step))
        .unwrap();
    let predicate = standard.nonzero_predicate();
    let witness = literal(&Nat::from(1_u8));
    let law = |witness: serde_json::Value, premise: String| {
        json!({
            "$type":"vc.cov.proof#subtypeAbsRep", "predicate":predicate,
            "witness":witness,"premise":{"$link":premise},
        })
    };
    assert!(
        session
            .submit_json(&law(literal(&Nat::ZERO), proofs.nonempty.clone()).to_string())
            .is_err()
    );
    let instance = application(&predicate, &witness, bool_type());
    let assumed = session
        .submit_json(&json!({"$type":"vc.cov.proof#id","term":instance}).to_string())
        .unwrap()
        .proof;
    assert!(
        session
            .submit_json(&law(witness.clone(), assumed.to_string()).to_string())
            .is_err()
    );
    let nonempty = session.theorem(&proofs.nonempty.parse().unwrap()).unwrap();
    let judgment = session.intern(nonempty.seq().value()).unwrap();
    assert!(
        session
            .submit_json(&law(witness, judgment.to_string()).to_string())
            .is_err()
    );
    let term = decode(
        &cas,
        &application(&predicate, &literal(&Nat::ZERO), bool_type()),
    );
    let reduction = covalence_tcb_kernel::Thm::reduce(&term, None).unwrap();
    let TmKind::Eq(args) = reduction.seq().rhs.kind() else {
        panic!("expected equality");
    };
    assert_eq!(args.last(), Some(&Tm::bool(false)));
}

#[test]
fn subtype_procedure_propagates_failures_at_every_stage() {
    for failure in 1..=6 {
        let (_, mut session, standard) = installed();
        let mut calls = 0;
        let result = standard.prove_nonzero_subtype(|step| {
            calls += 1;
            if calls == failure {
                Err("checking unavailable")
            } else {
                Ok(checked(&mut session, step).unwrap())
            }
        });
        assert_eq!(calls, failure);
        assert_eq!(result.unwrap_err(), "checking unavailable");
    }
}
