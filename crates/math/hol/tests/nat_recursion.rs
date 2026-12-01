//! Generic recursion is checked from the foundation and independently replayed.

use std::sync::Arc;

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelSession, Sequent, Tm, Value};
use covalence_math_hol::nat_foundation::recursion;
use serde_json::json;

#[test]
fn generic_recursion_exists_is_unique_and_replays_without_legacy_semantics() {
    let started = std::time::Instant::now();
    let mut certificates = 0;
    let store = Arc::new(MemoryCas::default());
    let mut session = KernelSession::foundation(store.clone());
    session.install_foundation().unwrap();
    let proofs = recursion::run_recursion_library(|certificate| {
        certificates += 1;
        session
            .submit_json(certificate)
            .map(|receipt| receipt.proof.to_string())
            .map_err(|error| format!("{error}\n{certificate}"))
    })
    .unwrap();
    eprintln!(
        "recursion native: {certificates} certificates in {:?}",
        started.elapsed()
    );
    assert_eq!(proofs.len(), 4);
    let facts = store.facts();
    for (proof, (name, statement)) in proofs.iter().zip(recursion::expected_theorems()) {
        assert_eq!(proof.name, name);
        let replay_started = std::time::Instant::now();
        // Each theorem starts with an independently reconstructed host and no
        // cached theorem authority. Imported authenticated data grants no laws.
        let mut fresh = KernelSession::foundation(Arc::new(MemoryCas::default()));
        for fact in &facts {
            let value = Value::decode(fact.bytes()).unwrap();
            let cid = value.cid().unwrap().into();
            fresh.insert_block(cid, fact.bytes().clone()).unwrap();
        }
        assert_eq!(fresh.checked_len(), 0);
        let receipt = fresh.replay(&proof.proof.parse().unwrap()).unwrap();
        let term = fresh
            .term(&Value::from_json(&statement.to_string()).unwrap())
            .unwrap();
        let expected = Sequent {
            lhs: Tm::truth(),
            rhs: term,
        }
        .value();
        assert_eq!(receipt.judgment, expected, "{name}");
        assert_eq!(receipt.judgment.cid().unwrap(), expected.cid().unwrap());
        assert_eq!(
            receipt.judgment,
            session.replay(&receipt.proof).unwrap().judgment
        );
        eprintln!("recursion fresh {name}: {:?}", replay_started.elapsed());
    }

    // A result-type scheme cannot be loaded with omitted/excess parameters or
    // a forged function type, even when its definition block is authenticated.
    let mut forged = recursion::recursor();
    forged["tys"] = json!([]);
    assert!(
        session
            .term(&Value::from_json(&forged.to_string()).unwrap())
            .is_err()
    );
    forged = recursion::recursor();
    forged["tys"] = json!([
        covalence_math_hol::bool_type(),
        covalence_math_hol::bool_type()
    ]);
    assert!(
        session
            .term(&Value::from_json(&forged.to_string()).unwrap())
            .is_err()
    );
    forged = recursion::recursor();
    forged["ty"] = covalence_math_hol::bool_type();
    assert!(
        session
            .term(&Value::from_json(&forged.to_string()).unwrap())
            .is_err()
    );

    // Generic equations remain checked at two genuinely different result
    // types: Boolean and the newly defined Nat. Neither uses builtin Nat.
    for result_type in [
        covalence_math_hol::bool_type(),
        covalence_math_hol::nat_foundation::nat_type(),
    ] {
        let instance = recursion::recursor_for(&result_type);
        let checked = session
            .term(&Value::from_json(&instance.to_string()).unwrap())
            .unwrap();
        assert_eq!(
            checked.ty().value(),
            Value::from_json(&recursion::recursor_type_for(&result_type).to_string()).unwrap()
        );
        let certificate = json!({"$type":"vc.cov.proof#typeInst","premise":{"$link":proofs[2].proof},"types":{"A":result_type}});
        let generic_zero = session.submit_json(&certificate.to_string()).unwrap();
        assert_eq!(
            generic_zero.judgment,
            session.replay(&generic_zero.proof).unwrap().judgment
        );
        let certificate = json!({"$type":"vc.cov.proof#typeInst","premise":{"$link":proofs[3].proof},"types":{"A":result_type}});
        let generic_succ = session.submit_json(&certificate.to_string()).unwrap();
        assert_eq!(
            generic_succ.judgment,
            session.replay(&generic_succ.proof).unwrap().judgment
        );
    }

    // Missing infinity data cannot be repaired by importing theorem statements
    // or valid certificate hashes. Fresh restricted replay still needs it.
    let mut missing = KernelSession::foundation(Arc::new(MemoryCas::default()));
    for fact in &facts {
        let value = Value::decode(fact.bytes()).unwrap();
        let cid = value.cid().unwrap();
        if cid == covalence_tcb_kernel::foundation::INFINITY_AXIOM_CID {
            continue;
        }
        missing
            .insert_block(cid.into(), fact.bytes().clone())
            .unwrap();
    }
    assert!(missing.replay(&proofs[0].proof.parse().unwrap()).is_err());
}

#[test]
fn refusing_callbacks_do_not_supply_recursion_authority() {
    let mut calls = 0;
    let result = recursion::run_recursion_library(|_| {
        calls += 1;
        Err::<String, _>("refused")
    });
    assert_eq!(result.unwrap_err(), "refused");
    assert_eq!(calls, 1);
}
