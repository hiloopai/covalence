use std::sync::Arc;

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelSession, Tm, Ty, Value};
use covalence_math_bytes::{byte_type, prove_subtype};
use covalence_math_nat::StandardDefinitions;
use serde_json::json;

#[test]
fn bytes_inherits_exact_quantified_cat_and_length_laws_by_checked_type_instantiation() {
    let cas = Arc::new(MemoryCas::default());
    let mut session = KernelSession::new(cas.clone());
    StandardDefinitions::install(|body| session.define_json(body).map(|cid| cid.to_string()))
        .unwrap();
    prove_subtype(|step| session.submit_json(step).map(|r| r.proof.to_string())).unwrap();
    let library = covalence_math_list::run_library(|step| {
        session.submit_json(step).map(|r| r.proof.to_string())
    })
    .unwrap();
    let library = library
        .into_iter()
        .map(|entry| (entry.name, entry.proof))
        .collect::<std::collections::BTreeMap<_, _>>();
    let byte = Ty::decode(
        cas.as_ref(),
        &Value::from_json(&byte_type().to_string()).unwrap(),
    )
    .unwrap();
    let types = std::collections::BTreeMap::from([("A".to_string(), byte)]);
    let mut results = vec![];
    for name in [
        "cat_left_identity",
        "cat_right_identity",
        "cat_assoc",
        "len_nil",
        "len_cat",
        "flatten_singleton",
        "flatten_map_singleton",
        "flatten_cat",
        "flatten_assoc",
        "flatten_foldr",
    ] {
        let proof = &library[name];
        let expected = session
            .theorem(&proof.parse().unwrap())
            .unwrap()
            .instantiate_types(&types)
            .unwrap();
        let result = session.submit_json(&json!({"$type":"vc.cov.proof#typeInst", "premise":{"$link":proof}, "types":{"A":byte_type()}}).to_string()).unwrap();
        let checked = session.theorem(&result.proof).unwrap();
        assert_eq!(checked.seq().lhs, Tm::truth());
        assert_eq!(checked.seq().value(), expected.seq().value());
        assert!(checked.seq().rhs.free_vars().is_empty());
        results.push(result);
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
    assert_eq!(fresh.checked_len(), 0);
    for result in results {
        assert_eq!(
            fresh.replay(&result.proof).unwrap().judgment,
            result.judgment
        );
    }
}
