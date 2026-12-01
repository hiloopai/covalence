use std::sync::Arc;

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{Cid, Error, KernelSession, Result, Tm, Value};
use covalence_math_nat::{Nat, NatDefinitions, literal, special, variable};
use serde_json::{Value as Json, json};

fn installed() -> (KernelSession, NatDefinitions, Vec<Cid>) {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let mut blocks = vec![];
    let standard = NatDefinitions::install(|body| {
        let cid = session.define_json(body)?;
        blocks.push(cid);
        Ok::<_, Error>(cid.to_string())
    })
    .unwrap();
    (session, standard, blocks)
}

fn infer(session: &mut KernelSession, blocks: &mut Vec<Cid>, step: &str) -> Result<String> {
    let cid = session.submit_json(step)?.proof;
    blocks.push(cid);
    Ok(cid.to_string())
}

fn expected(expression: Json, result: Json) -> Value {
    let rhs = special::value(json!({
        "$type": "vc.cov.tm#forall",
        "var": variable("n"),
        "body": {"$type": "vc.cov.tm#eq", "args": [expression, result]},
    }));
    Value::Map(
        [
            ("$type".into(), Value::String("vc.cov.judgment".into())),
            ("lhs".into(), Tm::truth().value()),
            ("rhs".into(), rhs),
        ]
        .into_iter()
        .collect(),
    )
}

#[test]
fn universal_zero_laws_are_assumption_free_deterministic_and_replay_from_copied_blocks() {
    let (mut session, standard, mut blocks) = installed();
    let n = variable("n");
    let zero = literal(&Nat::ZERO);
    let one = literal(&Nat::from(1_u8));
    let proofs = [
        standard
            .prove_add_zero(|step| infer(&mut session, &mut blocks, step))
            .unwrap(),
        standard
            .prove_mul_zero(|step| infer(&mut session, &mut blocks, step))
            .unwrap(),
        standard
            .prove_pow_zero(|step| infer(&mut session, &mut blocks, step))
            .unwrap(),
    ];
    let judgments = [
        expected(standard.add(&n, &zero), n),
        expected(standard.mul(&variable("n"), &zero), zero.clone()),
        expected(standard.pow(&variable("n"), &zero), one),
    ];

    // These helpers submit two certificates each, rather than introducing
    // asserted algebra laws or silently retaining a quantified assumption.
    assert_eq!(blocks.len(), 9);
    assert_eq!(session.checked_len(), 6);
    for (proof, judgment) in proofs.iter().zip(&judgments) {
        let cid: Cid = proof.parse().unwrap();
        assert_eq!(&session.replay(&cid).unwrap().judgment, judgment);
        let theorem = session.theorem(&cid).unwrap();
        assert_eq!(theorem.seq().lhs, Tm::truth());
        assert!(theorem.seq().rhs.free_vars().is_empty());
    }

    let repeated = [
        standard
            .prove_add_zero(|step| infer(&mut session, &mut blocks, step))
            .unwrap(),
        standard
            .prove_mul_zero(|step| infer(&mut session, &mut blocks, step))
            .unwrap(),
        standard
            .prove_pow_zero(|step| infer(&mut session, &mut blocks, step))
            .unwrap(),
    ];
    assert_eq!(repeated, proofs);
    assert_eq!(session.checked_len(), 6);

    let mut fresh = KernelSession::new(Arc::new(MemoryCas::default()));
    for cid in blocks {
        fresh
            .insert_block(cid, session.block(&cid).unwrap())
            .unwrap();
    }
    assert_eq!(fresh.checked_len(), 0);
    for (proof, judgment) in proofs.iter().zip(&judgments) {
        assert_eq!(
            &fresh.replay(&proof.parse().unwrap()).unwrap().judgment,
            judgment
        );
    }
    assert_eq!(fresh.checked_len(), 6);
}

#[test]
fn malformed_public_symbols_cannot_issue_zero_law_theorems() {
    let (mut session, mut standard, _) = installed();
    standard.add_symbol["ty"] = json!({"$type": "vc.cov.ty#bool"});
    standard.mul_symbol["ty"] = json!({"$type": "vc.cov.ty#bool"});
    standard.pow_symbol["ty"] = json!({"$type": "vc.cov.ty#bool"});
    assert!(
        standard
            .prove_add_zero(|step| session
                .submit_json(step)
                .map(|receipt| receipt.proof.to_string()))
            .is_err()
    );
    assert!(
        standard
            .prove_mul_zero(|step| session
                .submit_json(step)
                .map(|receipt| receipt.proof.to_string()))
            .is_err()
    );
    assert!(
        standard
            .prove_pow_zero(|step| session
                .submit_json(step)
                .map(|receipt| receipt.proof.to_string()))
            .is_err()
    );
    assert_eq!(session.checked_len(), 0);
}

#[test]
fn helper_names_cannot_override_the_authenticated_definition_or_reduction_result() {
    let (mut session, mut standard, mut blocks) = installed();
    standard.pow_symbol = standard.add_symbol.clone();
    let proof = standard
        .prove_pow_zero(|step| infer(&mut session, &mut blocks, step))
        .unwrap();
    let expression = standard.pow(&variable("n"), &literal(&Nat::ZERO));
    let actual = session.replay(&proof.parse().unwrap()).unwrap().judgment;
    assert_eq!(actual, expected(expression.clone(), variable("n")));
    assert_ne!(actual, expected(expression, literal(&Nat::from(1_u8))));
}

#[test]
fn inference_errors_propagate_at_either_stage_without_later_calls() {
    for failing_stage in 1..=2 {
        let (mut session, standard, _) = installed();
        let mut calls = 0;
        let result = standard.prove_add_zero(|step| {
            calls += 1;
            if calls == failing_stage {
                Err("inference unavailable")
            } else {
                Ok(session.submit_json(step).unwrap().proof.to_string())
            }
        });
        assert_eq!(result.unwrap_err(), "inference unavailable");
        assert_eq!(calls, failing_stage);
        assert_eq!(session.checked_len(), failing_stage - 1);
    }
}
