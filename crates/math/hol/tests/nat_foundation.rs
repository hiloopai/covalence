//! The new foundation must survive reconstruction in a fresh restricted host;
//! a successful legacy-kernel derivation alone is insufficient evidence.

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelSession, Sequent, Tm, Value};
use covalence_math_hol::nat_foundation::{self, expected_theorems, run_nat_foundation_library};
use std::sync::Arc;

fn term(session: &KernelSession, syntax: &serde_json::Value) -> Tm {
    session
        .term(&Value::from_json(&syntax.to_string()).unwrap())
        .unwrap()
}

#[test]
fn all_constructor_and_induction_laws_replay_from_explicit_foundation_bundles() {
    let mut session = KernelSession::foundation(Arc::new(MemoryCas::default()));
    // Only the sealed kernel basis is preinstalled. The library proves its own
    // nonemptiness and introduces zero/successor through conservative definitions.
    session
        .intern_json(
            &covalence_tcb_kernel::foundation::ind_descriptor()
                .to_json()
                .unwrap(),
        )
        .unwrap();
    session
        .intern_json(
            &covalence_tcb_kernel::foundation::infinity_axiom_value()
                .unwrap()
                .to_json()
                .unwrap(),
        )
        .unwrap();
    let mut certificates = Vec::new();
    let proofs = run_nat_foundation_library(|certificate| {
        session
            .submit_json(certificate)
            .and_then(|receipt| {
                certificates.push((receipt.proof, session.block(&receipt.proof)?));
                Ok(receipt.proof.to_string())
            })
            .map_err(|error| format!("{error}\n{certificate}"))
    })
    .unwrap();
    eprintln!(
        "native writer finished: {} certificates; fresh replay begins",
        certificates.len()
    );
    assert_eq!(proofs.len(), expected_theorems().len());
    let manifest: serde_json::Value =
        serde_json::from_str(include_str!("../nat-foundation-theorems.json")).unwrap();
    let manifest_value = Value::from_json(&manifest.to_string()).unwrap();
    assert_eq!(
        manifest_value.cid().unwrap(),
        nat_foundation::special::THEOREM_INDEX_CID
    );
    let mut fresh = KernelSession::foundation(Arc::new(MemoryCas::default()));
    // Transitive syntax blocks are intentional dependencies. Hashing or importing
    // one never establishes a theorem; each certificate is freshly checked.
    for (cid, bytes) in certificates {
        fresh.insert_block(cid, bytes).unwrap();
    }
    fresh
        .intern_json(
            &covalence_tcb_kernel::foundation::ind_descriptor()
                .to_json()
                .unwrap(),
        )
        .unwrap();
    fresh
        .intern_json(
            &covalence_tcb_kernel::foundation::infinity_axiom_value()
                .unwrap()
                .to_json()
                .unwrap(),
        )
        .unwrap();
    for (cid, value) in nat_foundation::syntax_values() {
        let value = Value::from_json(&value.to_string()).unwrap();
        assert_eq!(value.cid().unwrap(), cid);
        let cid = cid.into();
        fresh
            .insert_block(cid, session.block(&cid).unwrap())
            .unwrap();
        assert!(
            fresh.theorem(&cid).is_err(),
            "syntax identity confers no theorem"
        );
    }
    for (proof, (name, statement)) in proofs.iter().zip(expected_theorems()) {
        assert_eq!(proof.name, name);
        let receipt = fresh.replay(&proof.proof.parse().unwrap()).unwrap();
        eprintln!(
            "{name}: proof={} judgment={}",
            proof.proof,
            receipt.judgment.cid().unwrap()
        );
        let expected = Sequent {
            lhs: Tm::truth(),
            rhs: term(&fresh, &statement),
        }
        .value();
        assert_eq!(receipt.judgment, expected, "{name}");
        assert_eq!(manifest["entries"][&name]["proof"]["$link"], proof.proof);
        assert_eq!(
            manifest["entries"][&name]["judgment"]["$link"],
            receipt.judgment.cid().unwrap().to_string()
        );
        assert_eq!(
            receipt.judgment,
            session
                .replay(&proof.proof.parse().unwrap())
                .unwrap()
                .judgment
        );
    }
    assert_ne!(nat_foundation::nat_type(), covalence_math_hol::nat_type());
}

#[test]
fn refusing_callback_cannot_fabricate_even_the_infinity_dependency() {
    let mut calls = 0;
    let result = run_nat_foundation_library(|_| {
        calls += 1;
        Err::<String, _>("host refused")
    });
    assert_eq!(result.unwrap_err(), "host refused");
    assert_eq!(calls, 1);
}
