use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{Error, KernelSession, Sequent, Tm, Value};
use covalence_math_hol::typedef::{
    application, examples, expected_theorems, lambda, run_typedef_library,
};
use covalence_math_hol::{Hol, all, bool_type, type_variable, variable};
use serde_json::json;

fn term(session: &KernelSession, syntax: &serde_json::Value) -> Tm {
    session
        .term(&Value::from_json(&syntax.to_string()).unwrap())
        .unwrap()
}

fn syntax_type_variables(term: &Tm) -> BTreeSet<String> {
    fn collect(value: &serde_json::Value, variables: &mut BTreeSet<String>) {
        if value["$type"] == "vc.cov.ty#var" {
            variables.insert(value["name"].as_str().unwrap().to_owned());
        }
        match value {
            serde_json::Value::Array(values) => {
                for value in values {
                    collect(value, variables);
                }
            }
            serde_json::Value::Object(fields) => {
                for value in fields.values() {
                    collect(value, variables);
                }
            }
            _ => {}
        }
    }
    let mut result = BTreeSet::new();
    collect(
        &serde_json::from_str(&term.value().to_json().unwrap()).unwrap(),
        &mut result,
    );
    result
}

fn true_predicate_witness(
    session: &mut KernelSession,
    predicate: &serde_json::Value,
    witness: &serde_json::Value,
) -> String {
    let mut callback = |certificate: &str| {
        session
            .submit_json(certificate)
            .map(|r| r.proof.to_string())
    };
    let truth = Hol::new(&mut callback)
        .propositional(&all(&[]), &[])
        .unwrap();
    let beta = session.submit_json(&json!({"$type":"vc.cov.proof#beta","term":application(predicate,witness,&bool_type())}).to_string()).unwrap();
    let reversed = session
        .submit_json(
            &json!({"$type":"vc.cov.proof#eqSymm","premise":{"$link":beta.proof.to_string()}})
                .to_string(),
        )
        .unwrap();
    session.submit_json(&json!({"$type":"vc.cov.proof#eqMp","equation":{"$link":reversed.proof.to_string()},"premise":{"$link":truth}}).to_string()).unwrap().proof.to_string()
}

#[test]
fn every_exact_quantified_law_is_reconstructed_from_proofs_in_a_fresh_store() {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let mut blocks = Vec::new();
    let results = run_typedef_library(|certificate| {
        session
            .submit_json(certificate)
            .and_then(|receipt| {
                blocks.push((receipt.proof, session.block(&receipt.proof)?));
                Ok::<_, Error>(receipt.proof.to_string())
            })
            .map_err(|error| format!("{error}\n{certificate}"))
    })
    .unwrap();
    let mut fresh = KernelSession::new(Arc::new(MemoryCas::default()));
    // Import only certificates. No descriptor, declaration, statement or map
    // entry is allowed to replace the checked nonemptiness dependency.
    for (cid, bytes) in blocks {
        fresh.insert_block(cid, bytes).unwrap();
    }
    let expected = expected_theorems();
    let pinned: serde_json::Value =
        serde_json::from_str(include_str!("../typedef-theorems.json")).unwrap();
    assert_eq!(pinned["$type"], "vc.cov.proofs#index");
    assert_eq!(results.len(), 16);
    assert_eq!(results.len(), expected.len());
    assert_eq!(pinned["entries"].as_object().unwrap().len(), results.len());
    let mut judgments = BTreeMap::new();
    for (result, (name, statement)) in results.iter().zip(expected) {
        assert_eq!(result.name, name);
        let cid = result.proof.parse().unwrap();
        let checked = fresh.replay(&cid).unwrap();
        let exact = Sequent {
            lhs: Tm::truth(),
            rhs: term(&fresh, &statement),
        };
        assert_eq!(checked.judgment, exact.value(), "{}", result.name);
        assert_eq!(checked.judgment, session.replay(&cid).unwrap().judgment);
        assert_eq!(pinned["entries"][&name]["proof"]["$link"], result.proof);
        assert_eq!(
            pinned["entries"][&name]["judgment"]["$link"],
            exact.value().cid().unwrap().to_string()
        );
        assert!(!syntax_type_variables(&exact.rhs).contains("D"));
        assert!(judgments.insert(name, checked.judgment).is_none());
    }
    for role in ["abs_rep", "rep_abs"] {
        assert_eq!(
            judgments[&format!("hidden_copy_merged_{role}")],
            judgments[&format!("hidden_copy_staged_{role}")]
        );
    }
    for example in examples() {
        let cid = example.descriptor_cid().parse().unwrap();
        let descriptor = Value::from_json(&example.descriptor().to_string()).unwrap();
        assert_eq!(
            fresh.block(&cid).unwrap().as_ref(),
            descriptor.encode().unwrap().as_slice()
        );
        assert!(
            !example
                .descriptor()
                .as_object()
                .unwrap()
                .contains_key("witness")
        );
        assert!(
            !example
                .descriptor()
                .as_object()
                .unwrap()
                .contains_key("proof")
        );
    }
}

#[test]
fn witness_names_and_extra_type_variables_do_not_change_the_nominal_type_or_laws() {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let example = examples().remove(0);
    let a = type_variable("A");
    let d = type_variable("D");
    let free = variable("different_free_witness", &a);
    let e = variable("e", &d);
    let first = true_predicate_witness(&mut session, &example.predicate, &example.witness);
    let second = true_predicate_witness(
        &mut session,
        &example.predicate,
        &application(&lambda(&e, &free), &e, &a),
    );
    assert_ne!(first, second);
    let mut callback = |certificate: &str| {
        session
            .submit_json(certificate)
            .map(|r| r.proof.to_string())
    };
    let mut hol = Hol::new(&mut callback);
    let first_laws = hol.new_basic_type_definition(example.name, &first).unwrap();
    let second_laws = hol
        .new_basic_type_definition(example.name, &second)
        .unwrap();
    assert_ne!(first_laws.abs_rep, second_laws.abs_rep);
    assert_ne!(first_laws.rep_abs, second_laws.rep_abs);
    for (first, second) in [
        (first_laws.abs_rep, second_laws.abs_rep),
        (first_laws.rep_abs, second_laws.rep_abs),
    ] {
        assert_eq!(
            session.replay(&first.parse().unwrap()).unwrap().judgment,
            session.replay(&second.parse().unwrap()).unwrap().judgment
        );
    }
    let descriptor = Value::from_json(&example.descriptor().to_string()).unwrap();
    assert_eq!(
        descriptor.cid().unwrap().to_string(),
        example.descriptor_cid()
    );
    let (_, laws) = expected_theorems().remove(0);
    let law = term(&session, &laws);
    assert_eq!(
        syntax_type_variables(&law)
            .into_iter()
            .map(|p| p.to_string())
            .collect::<Vec<_>>(),
        vec!["A"]
    );
}

#[test]
fn false_callbacks_stop_without_fabricating_a_typedef_result() {
    let mut calls = 0;
    let result = run_typedef_library(|_| {
        calls += 1;
        Err::<String, _>("checked host refused")
    });
    assert_eq!(result.unwrap_err(), "checked host refused");
    assert_eq!(calls, 1);
    let mut calls = 0;
    let mut callback = |_: &str| {
        calls += 1;
        Err::<String, _>("nonemptiness was not checked")
    };
    let mut hol = Hol::new(&mut callback);
    assert_eq!(
        hol.new_basic_type_definition("Copy", "untrusted claimed address")
            .unwrap_err(),
        "nonemptiness was not checked"
    );
    assert_eq!(calls, 1);
}

#[test]
fn a_descriptor_or_claimed_result_without_nonemptiness_cannot_establish_a_law() {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let example = examples().remove(0);
    let descriptor = session
        .intern_json(&example.descriptor().to_string())
        .unwrap();
    assert_eq!(descriptor.to_string(), example.descriptor_cid());
    assert!(session.theorem(&descriptor).is_err());
    for tag in ["vc.cov.proof#typedefAbsRep", "vc.cov.proof#typedefRepAbs"] {
        let forged =
            json!({"$type":tag,"name":example.name,"premise":{"$link":descriptor.to_string()}});
        assert!(session.submit_json(&forged.to_string()).is_err());
    }
    let assumed = session
        .submit_json(
            &json!({"$type":"vc.cov.proof#id",
        "term":application(&example.predicate,&example.witness,&bool_type())})
            .to_string(),
        )
        .unwrap();
    let mut callback = |certificate: &str| {
        session
            .submit_json(certificate)
            .map(|r| r.proof.to_string())
    };
    assert!(
        Hol::new(&mut callback)
            .new_basic_type_definition(example.name, &assumed.proof.to_string())
            .is_err()
    );
}

#[test]
fn the_ergo_api_preserves_the_guarded_rep_abs_statement() {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let example = examples().remove(0);
    let nonempty = true_predicate_witness(&mut session, &example.predicate, &example.witness);
    let mut callback = |certificate: &str| {
        session
            .submit_json(certificate)
            .map(|r| r.proof.to_string())
    };
    let laws = Hol::new(&mut callback)
        .new_basic_type_definition(example.name, &nonempty)
        .unwrap();
    let theorem = session.theorem(&laws.rep_abs.parse().unwrap()).unwrap();
    assert_eq!(
        theorem.seq(),
        &Sequent {
            lhs: term(&session, &all(&[])),
            rhs: term(&session, &example.laws()[1])
        }
    );
    assert_eq!(
        syntax_type_variables(&theorem.seq().rhs)
            .into_iter()
            .map(|p| p.to_string())
            .collect::<Vec<_>>(),
        vec!["A"]
    );
}
