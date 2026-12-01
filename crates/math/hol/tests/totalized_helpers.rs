use std::sync::Arc;

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelSession, Sequent, Tm, Value};
use covalence_math_hol::totalized_nonempty::syntax;
use covalence_math_hol::typedef::{application, lambda};
use covalence_math_hol::{
    Hol, bool_type, boolean, equal, forall, function_type, imp, nat_type, not, or, type_variable,
    variable,
};
use serde_json::json;

fn term(session: &KernelSession, syntax: &serde_json::Value) -> Tm {
    session
        .term(&Value::from_json(&syntax.to_string()).unwrap())
        .unwrap()
}

#[test]
fn fully_quantified_choice_principles_replay_from_only_certificates() {
    let source = type_variable("A");
    let predicate = variable("Q", &function_type(&source, &bool_type()));
    let n = syntax(&predicate, &source);
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let mut blocks = Vec::new();
    let principles = {
        let mut callback = |certificate: &str| {
            session
                .submit_json(certificate)
                .and_then(|receipt| {
                    blocks.push((receipt.proof, session.block(&receipt.proof)?));
                    Ok(receipt.proof.to_string())
                })
                .map_err(|error| format!("{error}\n{certificate}"))
        };
        Hol::new(&mut callback)
            .totalized_choice_principle(&source)
            .unwrap()
    };
    assert_eq!(principles.predicate, predicate);
    let expected = [
        forall(
            &predicate,
            &application(&n.totalized_predicate, &n.witness, &bool_type()),
        ),
        forall(
            &predicate,
            &imp(
                &n.existence,
                &application(&predicate, &n.witness, &bool_type()),
            ),
        ),
    ];
    let mut fresh = KernelSession::new(Arc::new(MemoryCas::default()));
    for (cid, bytes) in blocks {
        fresh.insert_block(cid, bytes).unwrap();
    }
    for (proof, rhs) in [principles.nonempty, principles.inhabited]
        .iter()
        .zip(expected)
    {
        let expected = Sequent {
            lhs: Tm::truth(),
            rhs: term(&fresh, &rhs),
        }
        .value();
        assert_eq!(
            fresh.replay(&proof.parse().unwrap()).unwrap().judgment,
            expected
        );
    }
}

#[test]
fn totalized_choice_proves_exact_empty_context_for_empty_true_and_proper_predicates() {
    for body in [boolean(false), boolean(true), variable("b", &bool_type())] {
        let source = bool_type();
        let b = variable("b", &source);
        let predicate = lambda(&b, &body);
        let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
        let mut blocks = Vec::new();
        let nonempty = {
            let mut callback = |certificate: &str| {
                session
                    .submit_json(certificate)
                    .and_then(|receipt| {
                        blocks.push((receipt.proof, session.block(&receipt.proof)?));
                        Ok(receipt.proof.to_string())
                    })
                    .map_err(|error| format!("{error}\n{certificate}"))
            };
            Hol::new(&mut callback)
                .totalized_nonemptiness(&predicate, &source)
                .unwrap()
        };
        let proof = nonempty.proof.parse().unwrap();
        let expected = Sequent {
            lhs: Tm::truth(),
            rhs: term(
                &session,
                &application(
                    &nonempty.totalized_predicate,
                    &nonempty.witness,
                    &bool_type(),
                ),
            ),
        }
        .value();
        assert_eq!(session.replay(&proof).unwrap().judgment, expected);
        let omitted = blocks[0].0;
        let mut missing = KernelSession::new(Arc::new(MemoryCas::default()));
        let mut fresh = KernelSession::new(Arc::new(MemoryCas::default()));
        for (cid, bytes) in blocks {
            if cid != omitted {
                missing.insert_block(cid, bytes.clone()).unwrap();
            }
            fresh.insert_block(cid, bytes).unwrap();
        }
        assert!(missing.replay(&proof).is_err());
        assert_eq!(fresh.replay(&proof).unwrap().judgment, expected);
        let laws = fresh
            .new_basic_type_definition("TotalizedHelperExample", &proof)
            .unwrap();
        assert_eq!(laws.parameters.len(), 0);
    }
}

#[test]
fn generic_hidden_predicate_parameters_survive_choice_without_a_caller_witness() {
    let a = type_variable("A");
    let b = type_variable("B");
    let r = variable("r", &a);
    let z = variable("z", &b);
    let predicate = lambda(&r, &forall(&z, &equal(&[z.clone(), z.clone()])));
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let nonempty = {
        let mut callback = |certificate: &str| {
            session
                .submit_json(certificate)
                .map(|receipt| receipt.proof.to_string())
        };
        Hol::new(&mut callback)
            .totalized_nonemptiness(&predicate, &a)
            .unwrap()
    };
    let proof = nonempty.proof.parse().unwrap();
    let laws = session
        .new_basic_type_definition("TotalizedHiddenExample", &proof)
        .unwrap();
    assert_eq!(
        laws.parameters
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["A", "B"]
    );
}

#[test]
fn atom_specialization_handles_quantifiers_and_capture_by_checked_forall_steps() {
    let atom = variable("$atom", &bool_type());
    let bound = variable("bound", &type_variable("A"));
    let proposition = forall(&bound, &equal(&[bound.clone(), bound.clone()]));
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let proof = {
        let mut callback = |certificate: &str| {
            session
                .submit_json(certificate)
                .map(|receipt| receipt.proof.to_string())
        };
        Hol::new(&mut callback)
            .boolean_tautology(&or(&atom, &not(&atom)), &[(atom, proposition.clone())])
            .unwrap()
    };
    let expected = Sequent {
        lhs: Tm::truth(),
        rhs: term(&session, &or(&proposition, &not(&proposition))),
    }
    .value();
    assert_eq!(
        session.replay(&proof.parse().unwrap()).unwrap().judgment,
        expected
    );

    // The original propositional procedure deliberately cannot split a
    // quantified term as though it were a primitive Boolean variable.
    let mut callback = |certificate: &str| {
        session
            .submit_json(certificate)
            .map(|receipt| receipt.proof.to_string())
    };
    assert!(
        Hol::new(&mut callback)
            .propositional(&or(&proposition, &not(&proposition)), &[proposition])
            .is_err()
    );
}

#[test]
fn staged_boolean_specialization_avoids_capturing_a_later_atom() {
    let a = variable("$atom_a", &bool_type());
    let b = variable("$atom_b", &bool_type());
    let template = imp(&a, &or(&a, &b));
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let proof = {
        let mut callback = |certificate: &str| {
            session
                .submit_json(certificate)
                .map(|receipt| receipt.proof.to_string())
        };
        Hol::new(&mut callback)
            .boolean_tautology(&template, &[(a, b.clone()), (b.clone(), boolean(false))])
            .unwrap()
    };
    let expected = Sequent {
        lhs: Tm::truth(),
        rhs: term(&session, &imp(&b, &or(&b, &boolean(false)))),
    }
    .value();
    assert_eq!(
        session.replay(&proof.parse().unwrap()).unwrap().judgment,
        expected
    );
}

#[test]
fn incorrect_source_and_false_boolean_templates_fail_checked_callbacks() {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let b = variable("b", &bool_type());
    let predicate = lambda(&b, &boolean(true));
    let mut callback = |certificate: &str| {
        session
            .submit_json(certificate)
            .map(|receipt| receipt.proof.to_string())
    };
    let mut hol = Hol::new(&mut callback);
    assert!(hol.totalized_nonemptiness(&predicate, &nat_type()).is_err());
    assert!(
        hol.boolean_tautology(&b, &[(b.clone(), boolean(true))])
            .is_err()
    );
    assert!(
        hol.boolean_tautology(&imp(&b, &not(&b)), &[(b, boolean(false))])
            .is_err()
    );
}

#[test]
fn choice_does_not_establish_a_false_predicate_without_evidence() {
    let source = bool_type();
    let x = variable("x", &source);
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let truth = session
        .submit_json(&json!({"$type":"vc.cov.proof#truth"}).to_string())
        .unwrap();
    let mut callback = |certificate: &str| {
        session
            .submit_json(certificate)
            .map(|receipt| receipt.proof.to_string())
    };
    assert!(
        Hol::new(&mut callback)
            .choose(&truth.proof.to_string(), &x, &boolean(false), &x)
            .is_err()
    );
    // Totalized nonemptiness is a different conclusion; no original-P theorem
    // or failed choice is silently reused as evidence.
    let false_predicate = lambda(&x, &boolean(false));
    let nonempty = Hol::new(&mut callback)
        .totalized_nonemptiness(&false_predicate, &source)
        .unwrap();
    let judgment = session
        .replay(&nonempty.proof.parse().unwrap())
        .unwrap()
        .judgment;
    let false_claim = Sequent {
        lhs: Tm::truth(),
        rhs: term(
            &session,
            &application(&false_predicate, &nonempty.witness, &bool_type()),
        ),
    }
    .value();
    assert_ne!(judgment, false_claim);
}
