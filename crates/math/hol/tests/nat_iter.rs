//! Iterator laws retain their generic result types and explicit fusion premise.

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelSession, Sequent, Tm, Value};
use covalence_math_hol::nat_foundation::iter;
use serde_json::json;
use std::sync::Arc;

#[test]
fn every_generic_iterator_law_replays_under_foundation_admission() {
    let started = std::time::Instant::now();
    let mut certificates = 0;
    let store = Arc::new(MemoryCas::default());
    let mut session = KernelSession::foundation(store.clone());
    session.install_foundation().unwrap();
    let proofs = iter::run_iterator_library(|certificate| {
        certificates += 1;
        session
            .submit_json(certificate)
            .map(|receipt| receipt.proof.to_string())
            .map_err(|error| format!("{error}\n{certificate}"))
    })
    .unwrap();
    eprintln!(
        "iterator native: {certificates} certificates in {:?}",
        started.elapsed()
    );
    let facts = store.facts();
    assert_eq!(proofs.len(), iter::expected_theorems().len());
    for (proof, (name, statement)) in proofs.iter().zip(iter::expected_theorems()) {
        assert_eq!(proof.name, name);
        let replay_started = std::time::Instant::now();
        let mut fresh = KernelSession::foundation(Arc::new(MemoryCas::default()));
        for fact in &facts {
            let value = Value::decode(fact.bytes()).unwrap();
            fresh
                .insert_block(value.cid().unwrap().into(), fact.bytes().clone())
                .unwrap();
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
        eprintln!("iterator fresh {name}: {:?}", replay_started.elapsed());
    }
    for result in [
        covalence_math_hol::bool_type(),
        covalence_math_hol::nat_foundation::nat_type(),
    ] {
        let syntax = iter::iterator_for(&result);
        let checked = session
            .term(&Value::from_json(&syntax.to_string()).unwrap())
            .unwrap();
        assert_eq!(
            checked.ty().value(),
            Value::from_json(&iter::iterator_type_for(&result).to_string()).unwrap()
        );
    }
    let mut malformed = iter::iterator();
    malformed["tys"] = json!([]);
    assert!(
        session
            .term(&Value::from_json(&malformed.to_string()).unwrap())
            .is_err()
    );
    malformed = iter::iterator();
    malformed["tys"] = json!([
        covalence_math_hol::bool_type(),
        covalence_math_hol::bool_type()
    ]);
    assert!(
        session
            .term(&Value::from_json(&malformed.to_string()).unwrap())
            .is_err()
    );
    malformed = iter::iterator();
    malformed["ty"] = covalence_math_hol::bool_type();
    assert!(
        session
            .term(&Value::from_json(&malformed.to_string()).unwrap())
            .is_err()
    );

    // Fusion is genuinely polymorphic in two independent types. Merging them
    // remains checked, and neither the commuting premise nor its context is
    // replaced by an address or automatically discharged by successful replay.
    let fusion = proofs
        .iter()
        .find(|proof| proof.name == "iter_fusion")
        .unwrap();
    let certificate = json!({"$type":"vc.cov.proof#typeInst","premise":{"$link":fusion.proof},"types":{"A":covalence_math_hol::bool_type(),"B":covalence_math_hol::bool_type()}});
    let instantiated = session.submit_json(&certificate.to_string()).unwrap();
    let bool_ty = covalence_math_hol::bool_type();
    let a = covalence_math_hol::variable("$false_fusion_input", &bool_ty);
    let id = covalence_math_hol::typedef::lambda(&a, &a);
    let neg = covalence_math_hol::typedef::lambda(&a, &covalence_math_hol::not(&a));
    let mut conditional = instantiated.proof;
    for arg in [id.clone(), neg, id] {
        conditional=session.submit_json(&json!({"$type":"vc.cov.proof#forallElim","premise":{"$link":conditional.to_string()},"arg":arg}).to_string()).unwrap().proof;
    }
    let truth = session
        .submit_json(&json!({"$type":"vc.cov.proof#truth"}).to_string())
        .unwrap();
    assert!(session.submit_json(&json!({"$type":"vc.cov.proof#eqMp","equation":{"$link":conditional.to_string()},"premise":{"$link":truth.proof.to_string()}}).to_string()).is_err());
}
