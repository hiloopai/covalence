use std::sync::Arc;

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelSession, Nat, Sequent, Tm, Value};
use covalence_math_hol::{bool_type, nat_type, variable};
use covalence_math_list::{
    ListDefinitions, at, cat, cons, flatten, foldl, foldr, lambda, len, list, list_type,
    map_symbol, scheme, singleton_body, succ,
};
use covalence_math_nat::{bool_literal, if_then_else, literal};
use serde_json::json;

fn term(session: &KernelSession, syntax: &serde_json::Value) -> Tm {
    session
        .term(&Value::from_json(&syntax.to_string()).unwrap())
        .unwrap()
}

fn reduction(session: &mut KernelSession, input: &serde_json::Value, output: &serde_json::Value) {
    let receipt = session
        .submit_json(&json!({"$type":"vc.cov.proof#termReduce","term":input}).to_string())
        .unwrap();
    let expected = Sequent {
        lhs: Tm::all(vec![]).unwrap(),
        rhs: Tm::eq(vec![term(session, input), term(session, output)]).unwrap(),
    };
    assert_eq!(receipt.judgment, expected.value());
}

#[test]
fn compact_literals_index_concatenate_flatten_and_have_explicit_empty_types() {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let n = nat_type();
    let values = (0..10_000_u16)
        .map(|n| literal(&Nat::from(n)))
        .collect::<Vec<_>>();
    let large = list(&n, &values);
    // Checking and len retain one DASL list, rather than a cons spine.
    assert_eq!(
        term(&session, &large).value(),
        Value::from_json(&large.to_string()).unwrap()
    );
    reduction(
        &mut session,
        &len(&n, &large),
        &literal(&Nat::from(10_000_u16)),
    );
    reduction(
        &mut session,
        &at(&n, &large, &literal(&Nat::from(9_999_u16))),
        &values[9_999],
    );
    assert!(session.submit_json(&json!({"$type":"vc.cov.proof#termReduce","term":at(&n,&large,&literal(&Nat::from(10_000_u16)))}).to_string()).is_err());
    let left = list(&n, &values[..3]);
    let right = list(&n, &values[3..7]);
    reduction(
        &mut session,
        &cat(&n, &left, &right),
        &list(&n, &values[..7]),
    );
    let nested = list(&list_type(&n), &[left, list(&n, &[]), right]);
    reduction(&mut session, &flatten(&n, &nested), &list(&n, &values[..7]));
    reduction(&mut session, &len(&n, &list(&n, &[])), &literal(&Nat::ZERO));
    assert!(session.submit_json(&json!({"$type":"vc.cov.proof#termReduce","term":at(&n,&list(&n,&[]),&literal(&Nat::ZERO))}).to_string()).is_err());
}

#[test]
fn both_folds_have_independent_accumulator_types_and_order() {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let b = bool_type();
    let n = nat_type();
    let item = variable("item", &b);
    let accumulator = variable("accumulator", &n);
    let next = if_then_else(&item, &succ(&accumulator), &accumulator);
    let left_step = lambda(&accumulator, &lambda(&item, &next));
    let right_step = lambda(&item, &lambda(&accumulator, &next));
    let xs = list(
        &b,
        &[bool_literal(true), bool_literal(false), bool_literal(true)],
    );
    let start = literal(&Nat::from(7_u8));
    let expected = literal(&Nat::from(9_u8));
    reduction(
        &mut session,
        &foldl(&b, &n, &left_step, &start, &xs),
        &expected,
    );
    reduction(
        &mut session,
        &foldr(&b, &n, &right_step, &start, &xs),
        &expected,
    );
    // Noncommutative list accumulation demonstrates actual fold direction.
    let item = variable("item", &n);
    let accumulated = variable("accumulated", &list_type(&n));
    let left_step = lambda(&accumulated, &lambda(&item, &cons(&item, &accumulated)));
    let right_step = lambda(&item, &lambda(&accumulated, &cons(&item, &accumulated)));
    let one = literal(&Nat::from(1_u8));
    let two = literal(&Nat::from(2_u8));
    let xs = list(&n, &[one.clone(), two.clone()]);
    let start = list(&n, &[]);
    reduction(
        &mut session,
        &foldl(&n, &list_type(&n), &left_step, &start, &xs),
        &list(&n, &[two.clone(), one.clone()]),
    );
    reduction(
        &mut session,
        &foldr(&n, &list_type(&n), &right_step, &start, &xs),
        &list(&n, &[one, two]),
    );
    assert!(
        session
            .term(
                &Value::from_json(
                    &foldl(&b, &b, &left_step, &bool_literal(true), &list(&b, &[])).to_string()
                )
                .unwrap()
            )
            .is_err()
    );
}

#[test]
fn checked_schemes_install_by_identity_and_instantiate_map_at_distinct_types() {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let mut blocks = vec![];
    let definitions = ListDefinitions::install(|declaration| {
        let cid = session.define_json(declaration)?;
        blocks.push((cid, session.block(&cid)?));
        Ok::<_, covalence_kernel::Error>(cid.to_string())
    })
    .unwrap();
    let n = nat_type();
    let b = bool_type();
    let one = literal(&Nat::from(1_u8));
    reduction(
        &mut session,
        &definitions.singleton(&n, &one),
        &list(&n, std::slice::from_ref(&one)),
    );
    let x = variable("x", &n);
    let is_zero = lambda(
        &x,
        &json!({"$type":"vc.cov.tm#eq","args":[x,literal(&Nat::ZERO)]}),
    );
    let xs = list(&n, &[literal(&Nat::ZERO), one, literal(&Nat::ZERO)]);
    let mapped = definitions.map(&n, &b, &is_zero, &xs);
    let output = list(
        &b,
        &[bool_literal(true), bool_literal(false), bool_literal(true)],
    );
    reduction(&mut session, &mapped, &output);
    let mut fresh = KernelSession::new(Arc::new(MemoryCas::default()));
    for (cid, bytes) in blocks {
        fresh.insert_block(cid, bytes).unwrap();
    }
    reduction(&mut fresh, &mapped, &output);
    let mut bad = map_symbol(&n, &b);
    bad["tys"] = json!([n]);
    assert!(
        session
            .term(&Value::from_json(&bad.to_string()).unwrap())
            .is_err()
    );
    bad["tys"] = json!([nat_type(), nat_type()]);
    assert!(
        session
            .term(&Value::from_json(&bad.to_string()).unwrap())
            .is_err()
    );
    assert!(
        session
            .define_json(
                &scheme(
                    &["A", "A"],
                    singleton_body(&covalence_math_hol::type_variable("A"))
                )
                .to_string()
            )
            .is_err()
    );
    assert!(
        ListDefinitions::install(|_| Ok::<_, ()>(
            covalence_math_list::special::LIST_OP_CID.to_string()
        ))
        .is_err()
    );
}

#[test]
fn malformed_literals_and_annotations_never_become_proofs() {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let wrong = list(&nat_type(), &[literal(&Nat::ZERO), bool_literal(true)]);
    assert!(
        session
            .term(&Value::from_json(&wrong.to_string()).unwrap())
            .is_err()
    );
    assert!(
        session
            .submit_json(&json!({"$type":"vc.cov.proof#eqRefl","term":wrong}).to_string())
            .is_err()
    );
    let mut empty = list(&nat_type(), &[]);
    empty.as_object_mut().unwrap().remove("element");
    assert!(
        session
            .term(&Value::from_json(&empty.to_string()).unwrap())
            .is_err()
    );
    let element = list_type(&nat_type());
    let mut opaque_type = element.clone();
    opaque_type["arity"] = json!(2);
    let opaque_item = variable("xs", &opaque_type);
    let opaque = Value::from_json(&opaque_item.to_string()).unwrap();
    let valid = Value::from_json(&variable("xs", &element).to_string()).unwrap();
    assert_ne!(
        session.term(&opaque).unwrap().ty(),
        session.term(&valid).unwrap().ty()
    );
    let wrong = list(&element, &[opaque_item]);
    assert!(
        session
            .submit_json(&json!({"$type":"vc.cov.proof#eqRefl","term":wrong}).to_string())
            .is_err()
    );
}
