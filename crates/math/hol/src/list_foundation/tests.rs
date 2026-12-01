use std::sync::Arc;

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelSession, Sequent, Tm, Value as Dasl};
use serde_json::json;

use super::*;

fn install_dependencies(session: &mut KernelSession) {
    for value in [
        covalence_tcb_kernel::foundation::ind_descriptor(),
        covalence_tcb_kernel::foundation::infinity_axiom_value().unwrap(),
    ] {
        session.intern(value).unwrap();
    }
    for (cid, value) in crate::nat_foundation::syntax_values()
        .into_iter()
        .chain(crate::nat_foundation::recursion::definition_values())
        .chain(syntax_values())
    {
        let value = crate::canonical_syntax(&value);
        let actual = session.intern_json(&value.to_string()).unwrap();
        assert_eq!(actual, cid.into());
    }
}
fn term(session: &KernelSession, syntax: &Value) -> Tm {
    session
        .term(&Dasl::from_json(&syntax.to_string()).unwrap())
        .unwrap()
}

#[test]
fn least_membership_actual_typedef_and_full_induction_replay_without_primitive_datatypes() {
    let cas = Arc::new(MemoryCas::default());
    let mut session = KernelSession::foundation(cas.clone());
    install_dependencies(&mut session);
    let proofs = run_list_foundation_library(|certificate| {
        session
            .submit_json(certificate)
            .map(|receipt| receipt.proof.to_string())
            .map_err(|error| format!("{error}\n{certificate}"))
    })
    .unwrap();
    assert_eq!(proofs.len(), expected_theorems().len());
    let mut fresh = KernelSession::foundation(Arc::new(MemoryCas::default()));
    for fact in cas.facts() {
        fresh
            .insert_block(
                Dasl::decode(fact.bytes()).unwrap().cid().unwrap().into(),
                fact.bytes().clone(),
            )
            .unwrap();
    }
    assert_eq!(fresh.checked_len(), 0);
    for (proof, (name, statement)) in proofs.iter().zip(expected_theorems()) {
        assert_eq!(proof.name, name);
        let expected = Sequent {
            lhs: Tm::truth(),
            rhs: term(&session, &statement),
        }
        .value();
        let receipt = fresh.replay(&proof.proof.parse().unwrap()).unwrap();
        assert_eq!(receipt.judgment, expected, "{name}");
        assert!(
            fresh
                .theorem(&receipt.judgment.cid().unwrap().into())
                .is_err(),
            "judgment addresses are not proofs"
        );
    }
}

#[test]
fn constructor_equations_injectivity_and_distinctness_have_full_foundation_replay() {
    let cas = Arc::new(MemoryCas::default());
    let mut session = KernelSession::foundation(cas.clone());
    install_dependencies(&mut session);
    let mut certificates = 0;
    let proofs = run_list_constructor_library(|certificate| {
        certificates += 1;
        session
            .submit_json(certificate)
            .map(|receipt| receipt.proof.to_string())
            .map_err(|error| format!("certificate {certificates}: {error}\n{certificate}"))
    })
    .unwrap();
    assert_eq!(proofs.len(), constructor_theorems().len());
    let mut fresh = KernelSession::foundation(Arc::new(MemoryCas::default()));
    for fact in cas.facts() {
        fresh
            .insert_block(
                Dasl::decode(fact.bytes()).unwrap().cid().unwrap().into(),
                fact.bytes().clone(),
            )
            .unwrap();
    }
    assert_eq!(fresh.checked_len(), 0);
    for (proof, (name, statement)) in proofs.iter().zip(constructor_theorems()) {
        assert_eq!(proof.name, name);
        let expected = Sequent {
            lhs: Tm::truth(),
            rhs: term(&session, &statement),
        }
        .value();
        let receipt = fresh.replay(&proof.proof.parse().unwrap()).unwrap();
        assert_eq!(receipt.judgment, expected, "{name}");
        assert_eq!(receipt.proof.to_string(), proof.proof);
        assert!(
            fresh
                .theorem(&receipt.judgment.cid().unwrap().into())
                .is_err()
        );
        eprintln!(
            "{name}: judgment {}, proof {}",
            receipt.judgment.cid().unwrap(),
            proof.proof
        );
    }
    eprintln!("Derived List constructor stream emitted {certificates} ordinary certificates.");
}

#[test]
fn scheme_instances_preserve_arity_element_types_and_descriptor_authentication() {
    let mut session = KernelSession::foundation(Arc::new(MemoryCas::default()));
    install_dependencies(&mut session);
    for element in [
        bool_type(),
        crate::nat_foundation::nat_type(),
        type_variable("External"),
        list_type(&bool_type()),
    ] {
        assert_eq!(
            term(&session, &empty(&element)).ty(),
            term(&session, &variable("xs", &list_type(&element))).ty()
        );
        assert_eq!(
            empty(&element)["def"]["$link"],
            special::EMPTY_DEF_CID.to_string()
        );
        assert_eq!(
            constructor(&element)["def"]["$link"],
            special::CONS_DEF_CID.to_string()
        );
        let head = variable("head", &element);
        assert_eq!(
            term(&session, &cons(&element, &head, &empty(&element))).ty(),
            term(&session, &empty(&element)).ty()
        );
    }
    let mut bad = empty(&bool_type());
    bad["tys"] = json!([]);
    assert!(
        session
            .term(&Dasl::from_json(&bad.to_string()).unwrap())
            .is_err()
    );
    let element = bool_type();
    let mut opaque_type = list_type(&element);
    opaque_type["arity"] = json!(0);
    let opaque_tail = variable("xs", &opaque_type);
    assert_ne!(
        term(&session, &opaque_tail).ty(),
        term(&session, &empty(&element)).ty()
    );
    let invalid_cons = cons(&element, &variable("head", &element), &opaque_tail);
    assert!(
        session
            .term(&Dasl::from_json(&invalid_cons.to_string()).unwrap())
            .is_err()
    );
    let mixed = cons(
        &bool_type(),
        &json!({"$type":"vc.cov.tm#boolLit","value":true}),
        &empty(&crate::nat_foundation::nat_type()),
    );
    assert!(
        session
            .term(&Dasl::from_json(&mixed.to_string()).unwrap())
            .is_err()
    );
    for (cid, _) in syntax_values() {
        assert!(
            session.theorem(&cid.into()).is_err(),
            "definition bytes supply no theorem authority"
        );
    }
    let missing = KernelSession::foundation(Arc::new(MemoryCas::default()));
    assert!(
        missing
            .term(&Dasl::from_json(&raw_cons(&bool_type()).to_string()).unwrap())
            .is_err()
    );
}

#[test]
fn open_definitions_false_nonemptiness_and_transitive_primitive_dependencies_are_denied() {
    let mut session = KernelSession::foundation(Arc::new(MemoryCas::default()));
    install_dependencies(&mut session);
    let open = variable("open", &source_type(&generic_element()));
    assert!(
        session
            .define_json(
                &json!({"$type":"vc.cov.def#schemeTerm","params":["A"],"body":open}).to_string()
            )
            .is_err()
    );
    let false_term = json!({"$type":"vc.cov.tm#boolLit","value":false});
    let identity = session
        .submit_json(&json!({"$type":"vc.cov.proof#id","term":false_term}).to_string())
        .unwrap();
    let before = session.checked_len();
    assert!(session.submit_json(&json!({"$type":"vc.cov.proof#typedefAbsRep","name":"ForgedList","premise":{"$link":identity.proof.to_string()}}).to_string()).is_err());
    assert_eq!(session.checked_len(), before);
    let legacy = json!({"$type":"vc.cov.tm#list","element":{"$type":"vc.cov.ty#bool"},"items":[]});
    let declaration = json!({"$type":"vc.cov.def#schemeTerm","params":[],"body":legacy});
    let cid = session.intern_json(&declaration.to_string()).unwrap();
    let symbol = json!({"$type":"vc.cov.tm#const","def":{"$link":cid.to_string()},"tys":[],"ty":{"$type":"vc.cov.ty#app","op":{"$link":covalence_tcb_kernel::TypeOp::list().cid().to_string()},"arity":1,"args":[{"$type":"vc.cov.ty#bool"}]}});
    assert!(
        session
            .term(&Dasl::from_json(&symbol.to_string()).unwrap())
            .is_err()
    );
}
