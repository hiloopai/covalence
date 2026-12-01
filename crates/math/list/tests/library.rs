use std::sync::Arc;

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelSession, Sequent, Tm, Value};
use covalence_math_list::{expected_theorems, run_library};

fn term(session: &KernelSession, syntax: &serde_json::Value) -> Tm {
    session
        .term(&Value::from_json(&syntax.to_string()).unwrap())
        .unwrap()
}

#[test]
fn every_export_is_a_universal_assumption_free_sequent_and_replays_fresh() {
    let store = Arc::new(MemoryCas::default());
    let mut session = KernelSession::new(store.clone());
    let mut certificates = 0;
    let mut blocks = vec![];
    let results = run_library(|certificate| {
        certificates += 1;
        session
            .submit_json(certificate)
            .and_then(|r| {
                blocks.push((r.proof, session.block(&r.proof)?));
                Ok(r.proof.to_string())
            })
            .map_err(|error| {
                let fields: serde_json::Value = serde_json::from_str(certificate).unwrap();
                let mut detail = String::new();
                for key in ["left", "right"] {
                    if let Some(cid) = fields[key]["$link"].as_str() {
                        detail.push_str(&format!(
                            "\n{key}: {:?}",
                            session.replay(&cid.parse().unwrap()).unwrap().judgment
                        ));
                    }
                }
                format!("certificate {certificates} failed: {error}\n{certificate}{detail}")
            })
    })
    .unwrap();
    let expected = expected_theorems();
    let pinned: serde_json::Value = serde_json::from_str(include_str!("../theorems.json")).unwrap();
    assert_eq!(pinned["$type"], "vc.cov.proofs#index");
    assert_eq!(pinned["entries"].as_object().unwrap().len(), 18);
    assert_eq!(results.len(), 18);
    assert_eq!(results.len(), expected.len());
    let mut fresh = KernelSession::new(Arc::new(MemoryCas::default()));
    for (cid, bytes) in blocks {
        fresh.insert_block(cid, bytes).unwrap();
    }
    for (result, (name, statement)) in results.iter().zip(expected) {
        assert_eq!(result.name, name);
        assert_eq!(pinned["entries"][&name]["proof"]["$link"], result.proof);
        let expected = Sequent {
            lhs: Tm::all(vec![]).unwrap(),
            rhs: term(&fresh, &statement),
        };
        let cid = result.proof.parse().unwrap();
        assert_eq!(
            session.replay(&cid).unwrap().judgment,
            expected.value(),
            "native {}",
            result.name
        );
        assert_eq!(
            fresh.replay(&cid).unwrap().judgment,
            expected.value(),
            "fresh {}",
            result.name
        );
        assert_eq!(
            pinned["entries"][&name]["judgment"]["$link"],
            expected.value().cid().unwrap().to_string()
        );
    }
}

#[test]
fn rejecting_inference_stops_the_shared_procedure_without_fabricating_results() {
    let mut calls = 0;
    let result = run_library(|_| {
        calls += 1;
        Err::<String, _>("checked host refused")
    });
    assert_eq!(result.unwrap_err(), "checked host refused");
    assert_eq!(calls, 1);
}
