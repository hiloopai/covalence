//! Exact new-Nat arithmetic statements freshly replayed with legacy semantics
//! denied, including generic iteration arithmetic and ordinary conversions.
use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelSession, Sequent, Tm, Value};
use covalence_math_hol::nat_foundation::{self, arithmetic, cases, iter, recursion};
use serde_json::json;
use std::sync::Arc;

fn instantiate_result_type(value: &serde_json::Value) -> serde_json::Value {
    if value["$type"] == "vc.cov.ty#var" && value["name"] == "A" {
        return covalence_math_hol::bool_type();
    }
    match value {
        serde_json::Value::Array(values) => {
            serde_json::Value::Array(values.iter().map(instantiate_result_type).collect())
        }
        serde_json::Value::Object(fields) => serde_json::Value::Object(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), instantiate_result_type(value)))
                .collect(),
        ),
        _ => value.clone(),
    }
}

#[test]
fn universal_arithmetic_and_examples_freshly_replay_in_the_foundation_only_host() {
    let started = std::time::Instant::now();
    let store = Arc::new(MemoryCas::default());
    let mut session = KernelSession::foundation(store.clone());
    session.install_foundation().unwrap();
    let mut blocks = Vec::new();
    let proofs = arithmetic::run_arithmetic_library(|certificate| {
        session
            .submit_json(certificate)
            .and_then(|receipt| {
                blocks.push((receipt.proof, session.block(&receipt.proof)?));
                if blocks.len().is_multiple_of(100) {
                    eprintln!(
                        "arithmetic native: {} certificates in {:?}",
                        blocks.len(),
                        started.elapsed()
                    );
                }
                Ok(receipt.proof.to_string())
            })
            .map_err(|error| {
                let certificate: serde_json::Value = serde_json::from_str(certificate).unwrap();
                for key in ["equation", "premise", "left", "right"] {
                    if let Some(cid) = certificate[key]["$link"].as_str() {
                        let cid = cid.parse().unwrap();
                        if let Ok(receipt) = session.replay(&cid) {
                            eprintln!(
                                "failed certificate {key}: {}",
                                receipt.judgment.to_json().unwrap()
                            );
                        }
                    }
                }
                format!("{error}\n{certificate}")
            })
    })
    .unwrap();
    eprintln!("native arithmetic completed: {} certificates", blocks.len());
    assert_eq!(proofs.len(), arithmetic::expected_theorems().len());
    let mut fresh = KernelSession::foundation(Arc::new(MemoryCas::default()));
    fresh.install_foundation().unwrap();
    for (cid, bytes) in blocks {
        fresh.insert_block(cid, bytes).unwrap();
    }
    for (cid, value) in nat_foundation::syntax_values()
        .into_iter()
        .chain(recursion::definition_values())
        .chain(iter::definition_values())
        .chain(arithmetic::definition_values())
    {
        let value =
            Value::from_json(&covalence_math_hol::canonical_syntax(&value).to_string()).unwrap();
        assert_eq!(value.cid().unwrap(), cid);
        let cid = cid.into();
        fresh
            .insert_block(cid, session.block(&cid).unwrap())
            .unwrap();
    }
    for (proof, (name, statement)) in proofs.iter().zip(arithmetic::expected_theorems()) {
        assert_eq!(proof.name, name);
        let cid = proof.proof.parse().unwrap();
        eprintln!("fresh arithmetic replay: {name}");
        let receipt = fresh.replay(&cid).unwrap();
        let rhs = fresh
            .term(&Value::from_json(&statement.to_string()).unwrap())
            .unwrap();
        assert_eq!(
            receipt.judgment,
            Sequent {
                lhs: Tm::truth(),
                rhs
            }
            .value(),
            "{name}"
        );
        eprintln!(
            "{name}: proof={} judgment={}",
            cid,
            receipt.judgment.cid().unwrap()
        );
        assert_eq!(
            receipt.judgment,
            session.replay(&cid).unwrap().judgment,
            "{name}"
        );
    }
    // The count arithmetic is over the new Nat, while the iterated values
    // remain truly polymorphic. A Boolean instance must preserve the whole
    // checked judgment, including every universal quantifier.
    for name in ["iter_add", "iter_mul", "iter_add_fun", "iter_mul_fun"] {
        let proof = proofs.iter().find(|proof| proof.name == name).unwrap();
        let statement = arithmetic::expected_theorems()
            .into_iter()
            .find(|(candidate, _)| candidate == name)
            .unwrap()
            .1;
        let certificate = json!({
            "$type": "vc.cov.proof#typeInst",
            "premise": {"$link": proof.proof},
            "types": {"A": covalence_math_hol::bool_type()}
        });
        let receipt = fresh.submit_json(&certificate.to_string()).unwrap();
        let statement = instantiate_result_type(&statement);
        let rhs = fresh
            .term(&Value::from_json(&statement.to_string()).unwrap())
            .unwrap();
        assert_eq!(
            receipt.judgment,
            Sequent {
                lhs: Tm::truth(),
                rhs
            }
            .value(),
            "Boolean instance of {name}"
        );
        let malformed = json!({
            "$type": "vc.cov.proof#typeInst",
            "premise": {"$link": proof.proof},
            "types": {"A": nat_foundation::zero()}
        });
        assert!(fresh.submit_json(&malformed.to_string()).is_err());
    }
    // Optional recovery artifact: authenticated immutable blocks plus claims.
    // Reimporting these bytes grants no authority; consumers must fresh-replay.
    if let Ok(path) = std::env::var("COVALENCE_ARITHMETIC_FIXTURE_PATH") {
        let blocks = store
            .facts()
            .into_iter()
            .map(|fact| {
                let value = Value::decode(fact.bytes()).unwrap();
                json!({"cid": value.cid().unwrap().to_string(), "bytes": fact.bytes().as_ref()})
            })
            .collect::<Vec<_>>();
        let theorems = proofs
            .iter()
            .map(|proof| json!({"name": proof.name, "proof": proof.proof}))
            .collect::<Vec<_>>();
        let fixture = json!({"format": "covalence.foundation-arithmetic.v1", "blocks": blocks, "theorems": theorems});
        std::fs::write(path, serde_json::to_vec(&fixture).unwrap()).unwrap();
    }
}

#[test]
fn arithmetic_requires_checked_foundation_recursion_and_iterator_dependencies() {
    let mut calls = 0;
    let result = arithmetic::run_arithmetic_library(|_| {
        calls += 1;
        Err::<String, _>("replay denied")
    });
    assert_eq!(result.unwrap_err(), "replay denied");
    assert_eq!(calls, 1);
}

#[test]
fn old_nat_literals_and_wrong_result_types_cannot_enter_new_arithmetic() {
    let mut session = KernelSession::foundation(Arc::new(MemoryCas::default()));
    session.install_foundation().unwrap();
    for (_, value) in nat_foundation::syntax_values()
        .into_iter()
        .chain(recursion::definition_values())
        .chain(iter::definition_values())
        .chain(arithmetic::definition_values())
    {
        session
            .intern_json(&covalence_math_hol::canonical_syntax(&value).to_string())
            .unwrap();
    }
    let legacy = serde_json::json!({"$type":"vc.cov.tm#natLit","value":{"$bytes":""}});
    for bad in [legacy, covalence_math_hol::boolean(false)] {
        let expression = arithmetic::add(&nat_foundation::zero(), &bad);
        let value = Value::from_json(&expression.to_string()).unwrap();
        assert!(session.term(&value).is_err());
    }
    let mut expression = arithmetic::mul(&arithmetic::numeral(2), &arithmetic::numeral(3));
    expression["ty"] = covalence_math_hol::bool_type();
    assert!(
        session
            .term(&Value::from_json(&expression.to_string()).unwrap())
            .is_err()
    );
}

#[test]
fn peano_cases_replays_from_authenticated_blocks_without_cached_authority() {
    let store = Arc::new(MemoryCas::default());
    let mut session = KernelSession::foundation(store.clone());
    session.install_foundation().unwrap();
    let proofs = cases::run_cases_library(|certificate| {
        session
            .submit_json(certificate)
            .map(|receipt| receipt.proof.to_string())
            .map_err(|error| format!("{error}\n{certificate}"))
    })
    .unwrap();
    assert_eq!(proofs.len(), 1);
    let proof = &proofs[0];
    let (name, statement) = cases::expected_theorems().pop().unwrap();
    assert_eq!(proof.name, name);
    let mut fresh = KernelSession::foundation(Arc::new(MemoryCas::default()));
    for fact in store.facts() {
        let value = Value::decode(fact.bytes()).unwrap();
        fresh
            .insert_block(value.cid().unwrap().into(), fact.bytes().clone())
            .unwrap();
    }
    assert_eq!(fresh.checked_len(), 0);
    let receipt = fresh.replay(&proof.proof.parse().unwrap()).unwrap();
    let rhs = fresh
        .term(&Value::from_json(&statement.to_string()).unwrap())
        .unwrap();
    assert_eq!(
        receipt.judgment,
        Sequent {
            lhs: Tm::truth(),
            rhs
        }
        .value()
    );
    eprintln!(
        "nat_cases: proof={} judgment={}",
        proof.proof,
        receipt.judgment.cid().unwrap()
    );
}
