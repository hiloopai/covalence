//! Exact operator addresses guide an untrusted planner; ordinary replay remains
//! the authority for the representation and every emitted equation.
use std::{collections::BTreeMap, sync::Arc};

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{Cid, INFINITY_AXIOM_CID, KernelSession, Sequent, Tm, Value};
use covalence_math_hol::nat_foundation::{
    self as nat, arithmetic as arith,
    evaluation::{ConversionCertificates, ConversionPlan, constructor_number},
};
use serde_json::json;

fn value(syntax: &serde_json::Value) -> Value {
    Value::from_json(&syntax.to_string()).unwrap()
}

fn install_syntax(session: &mut KernelSession) {
    session.install_foundation().unwrap();
    for (_, syntax) in nat::library::syntax_values() {
        session
            .intern(value(&covalence_math_hol::canonical_syntax(&syntax)))
            .unwrap();
    }
}

/// The normal CI path derives its own laws. A targeted recovery check can reuse
/// freshly saved authenticated bytes; every claim is still replayed below.
fn arithmetic_source() -> (KernelSession, BTreeMap<String, String>) {
    let mut source = KernelSession::foundation(Arc::new(MemoryCas::default()));
    if let Some(path) = std::env::var_os("COVALENCE_NAT_EVALUATION_FIXTURE_PATH") {
        let fixture: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(fixture["format"], "covalence.foundation-arithmetic.v1");
        for block in fixture["blocks"].as_array().unwrap() {
            let cid = block["cid"].as_str().unwrap().parse().unwrap();
            let bytes: Vec<u8> = serde_json::from_value(block["bytes"].clone()).unwrap();
            source.insert_block(cid, bytes).unwrap();
        }
        assert_eq!(source.checked_len(), 0, "imported bytes grant no theorem");
        let laws = fixture["theorems"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| {
                (
                    entry["name"].as_str().unwrap().to_owned(),
                    entry["proof"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        (source, laws)
    } else {
        source.install_foundation().unwrap();
        let laws = arith::run_arithmetic_library(|certificate| {
            source
                .submit_json(certificate)
                .map(|receipt| receipt.proof.to_string())
        })
        .unwrap()
        .into_iter()
        .map(|law| (law.name, law.proof))
        .collect();
        (source, laws)
    }
}

/// Follow every actual link, including type/definition and fixed basis links.
/// Read through the authenticated CAS boundary, with no operation registry.
fn dependency_blocks(source: &KernelSession, roots: &[Cid]) -> BTreeMap<Cid, Value> {
    fn links(value: &Value, pending: &mut Vec<Cid>) {
        match value {
            Value::Link(cid) => pending.push((*cid).into()),
            Value::List(items) => items.iter().for_each(|item| links(item, pending)),
            Value::Map(fields) => fields.values().for_each(|item| links(item, pending)),
            _ => {}
        }
    }
    let mut blocks = BTreeMap::new();
    let mut pending = roots.to_vec();
    while let Some(cid) = pending.pop() {
        if blocks.contains_key(&cid) {
            continue;
        }
        let block = Value::decode(&source.block(&cid).unwrap()).unwrap();
        assert_eq!(Cid::from(block.cid().unwrap()), cid);
        links(&block, &mut pending);
        blocks.insert(cid, block);
    }
    blocks
}

#[test]
fn exact_typed_constructor_and_operator_syntax_is_required_before_planning() {
    assert!(ConversionPlan::new(&arith::add(&nat::zero(), &nat::zero()), 0).is_some());
    for malformed in [json!(null), json!(false), json!(42), nat::zero()] {
        assert!(ConversionPlan::new(&malformed, 64).is_none());
    }
    for (left, right) in [(0, 0), (2, 3), (128, 128), (255, 1)] {
        let expression = arith::add(&arith::numeral(left), &arith::numeral(right));
        assert!(ConversionPlan::new(&expression, 256).is_some());
        if left + right > 0 {
            assert!(ConversionPlan::new(&expression, left + right - 1).is_none());
        }
    }
    assert!(
        ConversionPlan::new(&arith::mul(&arith::numeral(0), &arith::numeral(256)), 256).is_some()
    );
    assert!(
        ConversionPlan::new(
            &arith::add(&arith::numeral(256), &arith::numeral(1)),
            usize::MAX
        )
        .is_none()
    );
    assert!(
        ConversionPlan::new(
            &arith::mul(&arith::numeral(17), &arith::numeral(16)),
            usize::MAX
        )
        .is_none()
    );
    assert!(
        ConversionPlan::new(&arith::exp(&arith::numeral(2), &arith::numeral(3)), 256).is_none()
    );
    assert_eq!(constructor_number(&arith::numeral(256), 256), Some(256));
    assert_eq!(constructor_number(&arith::numeral(257), 256), None);

    let expression = arith::add(&arith::numeral(2), &arith::numeral(3));
    let mut wrong = expression.clone();
    wrong["ty"] = covalence_math_hol::bool_type();
    assert!(ConversionPlan::new(&wrong, 64).is_none());
    wrong = expression.clone();
    wrong["fn"]["fn"]["tys"] = json!([covalence_math_hol::bool_type()]);
    assert!(ConversionPlan::new(&wrong, 64).is_none());
    wrong = expression.clone();
    wrong["fn"]["fn"]["def"] = json!({"$link": arith::special::EXP_DEF_CID.to_string()});
    assert!(ConversionPlan::new(&wrong, 64).is_none());
    wrong = expression.clone();
    wrong["fn"]["arg"] = json!({"$type":"vc.cov.tm#natLit","value":{"$bytes":"Ag"}});
    assert!(
        ConversionPlan::new(&wrong, 64).is_none(),
        "packed primitive Nat has no new-Nat meaning"
    );
    wrong = expression.clone();
    wrong["arg"]["fn"]["tys"] = json!([nat::nat_type()]);
    assert!(
        ConversionPlan::new(&wrong, 64).is_none(),
        "successor has no type parameters"
    );
    wrong = expression.clone();
    wrong["arg"]["ty"]["arity"] = json!(1);
    assert!(ConversionPlan::new(&wrong, 64).is_none());
    wrong = expression.clone();
    wrong["arg"]["extra"] = json!(false);
    assert!(ConversionPlan::new(&wrong, 64).is_none());
    wrong = expression;
    wrong["fn"]["arg"] = covalence_math_hol::variable("unproved", &nat::nat_type());
    assert!(ConversionPlan::new(&wrong, 64).is_none());
}

#[test]
fn hashes_statements_and_missing_proofs_cannot_supply_conversion_contracts() {
    let mut source = KernelSession::foundation(Arc::new(MemoryCas::default()));
    install_syntax(&mut source);
    let expression = arith::add(&arith::numeral(2), &arith::numeral(3));
    let statement = arith::expected_theorems()[0].1.clone();
    let statement_cid = source.intern(value(&statement)).unwrap();
    let missing_cid = value(&json!("missing proof")).cid().unwrap().to_string();
    let invalid_claims = |proof: String| ConversionCertificates {
        add_zero_right: proof.clone(),
        add_succ_right: proof.clone(),
        mul_zero_right: proof.clone(),
        mul_succ_right: proof,
    };
    for claim in [
        missing_cid,
        statement_cid.to_string(),
        "not a CID".to_owned(),
    ] {
        assert!(
            source
                .nat_conversion(&value(&expression), &invalid_claims(claim), 64)
                .is_err()
        );
    }
    let reflexive = source
        .submit(value(&json!({
            "$type":"vc.cov.proof#eqRefl", "term":nat::zero()
        })))
        .unwrap();
    assert!(
        source
            .nat_conversion(
                &value(&expression),
                &invalid_claims(reflexive.proof.to_string()),
                64
            )
            .is_err()
    );
    // An arbitrary callback can return an arbitrary address to the planner.
    // Its output is data until replay checks the complete claimed equation.
    let untrusted = ConversionPlan::new(&expression, 64)
        .unwrap()
        .write(&invalid_claims(reflexive.proof.to_string()), |_| {
            Ok::<_, covalence_kernel::Error>(reflexive.proof.to_string())
        })
        .unwrap();
    let claimed = Sequent {
        lhs: Tm::truth(),
        rhs: Tm::eq(vec![
            source.term(&value(&untrusted.source)).unwrap(),
            source.term(&value(&untrusted.result)).unwrap(),
        ])
        .unwrap(),
    }
    .value();
    assert_ne!(
        source
            .replay(&untrusted.proof.parse().unwrap())
            .unwrap()
            .judgment,
        claimed
    );
    let packed = arith::add(
        &nat::zero(),
        &json!({"$type":"vc.cov.tm#natLit","value":{"$bytes":""}}),
    );
    assert!(
        source
            .nat_conversion(
                &value(&packed),
                &invalid_claims(statement_cid.to_string()),
                64
            )
            .is_err()
    );
}

#[test]
fn typed_exact_definition_conversion_replays_without_any_planner_or_registry() {
    let (mut source, laws) = arithmetic_source();
    let claims = ConversionCertificates {
        add_zero_right: laws["add_zero_right"].clone(),
        add_succ_right: laws["add_succ_right"].clone(),
        mul_zero_right: laws["mul_zero_right"].clone(),
        mul_succ_right: laws["mul_succ_right"].clone(),
    };
    let mut receipts = vec![];
    for (expression, result) in [
        (arith::add(&arith::numeral(2), &arith::numeral(3)), 5),
        (arith::mul(&arith::numeral(2), &arith::numeral(3)), 6),
        (arith::mul(&arith::numeral(0), &arith::numeral(5)), 0),
        (arith::add(&arith::numeral(1), &arith::numeral(0)), 1),
    ] {
        let receipt = source
            .nat_conversion(&value(&expression), &claims, 64)
            .unwrap();
        let expected = Sequent {
            lhs: Tm::truth(),
            rhs: Tm::eq(vec![
                source.term(&value(&expression)).unwrap(),
                source.term(&value(&arith::numeral(result))).unwrap(),
            ])
            .unwrap(),
        }
        .value();
        assert_eq!(receipt.judgment, expected);
        receipts.push(receipt);
    }
    let roots = receipts
        .iter()
        .map(|receipt| receipt.proof)
        .collect::<Vec<_>>();
    let blocks = dependency_blocks(&source, &roots);
    assert!(blocks.contains_key(&INFINITY_AXIOM_CID.into()));
    let mut fresh = KernelSession::foundation(Arc::new(MemoryCas::default()));
    for (cid, block) in &blocks {
        fresh.insert_block(*cid, block.encode().unwrap()).unwrap();
    }
    assert_eq!(fresh.checked_len(), 0);
    for receipt in &receipts {
        assert_eq!(fresh.replay(&receipt.proof).unwrap(), *receipt);
    }
    for omitted in [
        INFINITY_AXIOM_CID.into(),
        claims.add_zero_right.parse().unwrap(),
    ] {
        let mut missing = KernelSession::foundation(Arc::new(MemoryCas::default()));
        for (cid, block) in &blocks {
            if *cid != omitted {
                missing.insert_block(*cid, block.encode().unwrap()).unwrap();
            }
        }
        assert!(
            missing.replay(&receipts[0].proof).is_err(),
            "missing checked contract or infinity cannot replay"
        );
    }
    let add_zero_cid: Cid = claims.add_zero_right.parse().unwrap();
    let mut corrupt = blocks[&add_zero_cid].encode().unwrap();
    corrupt[0] ^= 1;
    let mut empty = KernelSession::foundation(Arc::new(MemoryCas::default()));
    assert!(empty.insert_block(add_zero_cid, corrupt).is_err());

    let expression = arith::add(&arith::numeral(2), &arith::numeral(3));
    let mut forged = claims.clone();
    forged.add_zero_right = laws["add_zero_left"].clone();
    assert!(
        source
            .nat_conversion(&value(&expression), &forged, 64)
            .is_err(),
        "exact universal law required"
    );
    let weakened = source
        .submit(value(&json!({
            "$type":"vc.cov.proof#weaken", "premise":{"$link":claims.add_zero_right},
            "assumption":covalence_math_hol::boolean(true)
        })))
        .unwrap();
    forged.add_zero_right = weakened.proof.to_string();
    assert!(
        source
            .nat_conversion(&value(&expression), &forged, 64)
            .is_err(),
        "full premise context required"
    );
    assert!(
        source
            .nat_conversion(&value(&expression), &claims, 4)
            .is_err()
    );
    let mut called = false;
    let refused = ConversionPlan::new(&expression, 64)
        .unwrap()
        .write(&claims, |_| {
            called = true;
            Err::<String, _>("refused")
        });
    assert_eq!(refused.unwrap_err(), "refused");
    assert!(called);
}
