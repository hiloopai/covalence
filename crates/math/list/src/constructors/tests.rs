use std::sync::Arc;

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{Cid, KernelSession, Sequent, Tm, Value};
use covalence_math_hol::{bool_type, function_type, nat_type, type_variable, variable};
use covalence_math_nat::{Nat, bool_literal, literal};
use covalence_tcb_kernel::{ReductionLimits, Thm, Ty};
use serde_json::json;

use crate::{ListDefinitions, at, cons_symbol, empty_symbol, list, list_type, special};

fn term(session: &KernelSession, syntax: &serde_json::Value) -> Tm {
    session.term(&special::value(syntax.clone())).unwrap()
}

fn reduction(
    session: &mut KernelSession,
    input: &serde_json::Value,
    output: &serde_json::Value,
) -> (Cid, Value) {
    let receipt = session
        .submit_json(&json!({"$type":"vc.cov.proof#termReduce","term":input}).to_string())
        .unwrap();
    let expected = Sequent {
        lhs: Tm::truth(),
        rhs: Tm::eq(vec![term(session, input), term(session, output)]).unwrap(),
    };
    assert_eq!(receipt.judgment, expected.value());
    (receipt.proof, receipt.judgment)
}

#[test]
fn constructor_scheme_instances_are_checked_at_arbitrary_and_nested_types() {
    let cas = Arc::new(MemoryCas::default());
    let mut session = KernelSession::new(cas.clone());
    let definitions =
        ListDefinitions::install(|body| session.define_json(body).map(|cid| cid.to_string()))
            .unwrap();
    let mut proofs = vec![];
    for element in [
        bool_type(),
        nat_type(),
        type_variable("ExternalType"),
        function_type(&bool_type(), &nat_type()),
        list_type(&nat_type()),
        list_type(&list_type(&bool_type())),
    ] {
        let empty = definitions.empty(&element);
        let head = variable("arbitrary_head", &element);
        let constructed = definitions.cons(&element, &head, &empty);
        let output = list(&element, std::slice::from_ref(&head));
        assert_eq!(
            term(&session, &empty).ty(),
            &Ty::decode(cas.as_ref(), &special::value(list_type(&element))).unwrap()
        );
        proofs.push(reduction(&mut session, &empty, &list(&element, &[])));
        proofs.push(reduction(&mut session, &constructed, &output));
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
    for (proof, judgment) in proofs {
        assert_eq!(fresh.replay(&proof).unwrap().judgment, judgment);
    }
}

#[test]
fn shared_scheme_identity_is_distinct_from_typed_instances_and_literals() {
    let generic = type_variable("A");
    let generic_instance = special::value(empty_symbol(&generic));
    let generic_literal = special::value(list(&generic, &[]));
    assert_eq!(generic_instance.cid().unwrap(), special::EMPTY_TM_CID);
    assert_eq!(generic_literal.cid().unwrap(), special::EMPTY_A_LITERAL_CID);
    assert_ne!(special::EMPTY_DEF_CID, special::EMPTY_TM_CID);
    assert_ne!(special::EMPTY_TM_CID, special::EMPTY_A_LITERAL_CID);
    let instantiated = [bool_type(), nat_type(), list_type(&bool_type())];
    let mut term_cids = vec![];
    let mut literal_cids = vec![];
    for element in instantiated {
        let empty = empty_symbol(&element);
        let cons = cons_symbol(&element);
        assert_eq!(empty["def"]["$link"], special::EMPTY_DEF_CID.to_string());
        assert_eq!(cons["def"]["$link"], special::CONS_DEF_CID.to_string());
        term_cids.push(special::value(empty).cid().unwrap());
        literal_cids.push(special::value(list(&element, &[])).cid().unwrap());
    }
    for first in 0..term_cids.len() {
        for second in first + 1..term_cids.len() {
            assert_ne!(term_cids[first], term_cids[second]);
            assert_ne!(literal_cids[first], literal_cids[second]);
        }
    }
}

#[test]
fn bad_instances_types_and_bounds_grant_no_constructor_result() {
    let cas = Arc::new(MemoryCas::default());
    let mut session = KernelSession::new(cas.clone());
    let definitions =
        ListDefinitions::install(|body| session.define_json(body).map(|cid| cid.to_string()))
            .unwrap();
    let boolean = bool_type();
    let mut bad_empty = empty_symbol(&boolean);
    bad_empty["tys"] = json!([]);
    assert!(session.term(&special::value(bad_empty)).is_err());
    let mut bad_empty = empty_symbol(&boolean);
    bad_empty["tys"] = json!([nat_type()]);
    assert!(session.term(&special::value(bad_empty)).is_err());
    let mut bad_cons = cons_symbol(&boolean);
    bad_cons["tys"] = json!([boolean, nat_type()]);
    assert!(session.term(&special::value(bad_cons)).is_err());
    let wrong_tail = definitions.cons(&boolean, &bool_literal(true), &list(&nat_type(), &[]));
    assert!(session.term(&special::value(wrong_tail)).is_err());
    let empty = definitions.empty(&boolean);
    let outside = at(&boolean, &empty, &literal(&Nat::ZERO));
    let before = session.checked_len();
    assert!(
        session
            .submit_json(&json!({"$type":"vc.cov.proof#termReduce","term":outside}).to_string())
            .is_err()
    );
    assert_eq!(session.checked_len(), before);
    let one = definitions.cons(&boolean, &bool_literal(true), &empty);
    let limits = ReductionLimits {
        max_work: 1,
        ..ReductionLimits::default()
    };
    assert!(matches!(
        Thm::reduce_with_limits(&term(&session, &one), None, limits),
        Err(covalence_tcb_kernel::Error::Limit)
    ));
}

#[test]
fn constructor_installation_stops_at_rejection_and_addresses_supply_no_content() {
    for failing in 1..=4 {
        let mut calls = 0;
        let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
        let installed = ListDefinitions::install(|body| {
            calls += 1;
            if calls == failing {
                Err("unavailable")
            } else {
                Ok(session.define_json(body).unwrap().to_string())
            }
        });
        assert!(installed.is_err());
        assert_eq!(calls, failing);
    }
    let mut calls = 0;
    let mismatched = ListDefinitions::install(|_| {
        calls += 1;
        Ok::<_, std::convert::Infallible>(special::CONS_DEF_CID.to_string())
    });
    assert!(matches!(
        mismatched,
        Err(covalence_math_nat::InstallError::Identity { .. })
    ));
    assert_eq!(calls, 1);
    let addresses = [
        special::EMPTY_DEF_CID,
        special::CONS_DEF_CID,
        special::SINGLETON_DEF_CID,
        special::MAP_DEF_CID,
    ];
    let mut index = 0;
    let definitions = ListDefinitions::install(|_| {
        let cid = addresses[index];
        index += 1;
        Ok::<_, std::convert::Infallible>(cid.to_string())
    })
    .unwrap();
    let empty_store = KernelSession::new(Arc::new(MemoryCas::default()));
    assert!(
        empty_store
            .term(&special::value(definitions.empty(&nat_type())))
            .is_err()
    );
    assert!(
        empty_store
            .term(&special::value(cons_symbol(&nat_type())))
            .is_err()
    );
}
