use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{Error, KernelSession, Value};
use covalence_math_hol::totalized::{examples, expected_sequents, run_totalized_library};
use covalence_math_hol::{Hol, all, bool_type, function_type, type_variable, variable};
use serde_json::json;

#[test]
fn all_full_sequents_and_pinned_identities_replay_from_only_certificates() {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let mut blocks = BTreeMap::new();
    let results = run_totalized_library(|certificate| {
        session
            .submit_json(certificate)
            .and_then(|receipt| {
                blocks.insert(receipt.proof, session.block(&receipt.proof)?);
                Ok::<_, Error>(receipt.proof.to_string())
            })
            .map_err(|error| format!("{error}\n{certificate}"))
    })
    .unwrap();
    let pinned: serde_json::Value =
        serde_json::from_str(include_str!("../totalized-theorems.json")).unwrap();
    assert_eq!(results.len(), 125);
    assert_eq!(expected_sequents().len(), results.len());
    assert_eq!(pinned["entries"].as_object().unwrap().len(), results.len());
    let mut fresh = KernelSession::new(Arc::new(MemoryCas::default()));
    for (cid, bytes) in &blocks {
        fresh.insert_block(*cid, bytes.clone()).unwrap();
    }
    let mut judgments = BTreeMap::new();
    for (result, (name, syntax)) in results.iter().zip(expected_sequents()) {
        assert_eq!(result.name, name);
        let cid = result.proof.parse().unwrap();
        let checked = fresh.replay(&cid).unwrap();
        let expected = Value::from_json(&syntax.to_string()).unwrap();
        assert_eq!(checked.judgment, expected, "{name}");
        assert_eq!(session.replay(&cid).unwrap().judgment, expected, "{name}");
        assert_eq!(pinned["entries"][&name]["proof"]["$link"], result.proof);
        assert_eq!(
            pinned["entries"][&name]["judgment"]["$link"],
            expected.cid().unwrap().to_string()
        );
        assert!(judgments.insert(name, expected).is_none());
    }
    for suffix in results
        .iter()
        .filter_map(|result| result.name.strip_prefix("hidden_merged_"))
    {
        assert_eq!(
            judgments[&format!("hidden_merged_{suffix}")],
            judgments[&format!("hidden_staged_{suffix}")]
        );
    }
    for example in examples() {
        let descriptor = Value::from_json(&example.descriptor().to_string()).unwrap();
        let cid: covalence_kernel::Cid = example.descriptor_cid().parse().unwrap();
        assert_eq!(descriptor.cid().unwrap().to_string(), cid.to_string());
        assert_eq!(
            fresh.block(&cid).unwrap().as_ref(),
            descriptor.encode().unwrap().as_slice()
        );
        let fields = example.descriptor();
        assert!(!fields.as_object().unwrap().contains_key("proof"));
        assert!(!fields.as_object().unwrap().contains_key("witness"));
    }
    // A descriptor/statement/index supplies no theorem authority.
    assert!(
        fresh
            .theorem(&examples()[0].descriptor_cid().parse().unwrap())
            .is_err()
    );
    let fake_index = session.intern_json(&pinned.to_string()).unwrap();
    assert!(session.theorem(&fake_index).is_err());
    // Even with the entire rest of the route present, each ordinary law needs
    // its exact checked totalized nonemptiness dependency.
    let missing: BTreeSet<covalence_kernel::Cid> = results
        .iter()
        .filter(|r| r.name == "empty_nonempty")
        .map(|r| r.proof.parse().unwrap())
        .collect();
    let mut incomplete = KernelSession::new(Arc::new(MemoryCas::default()));
    for (cid, bytes) in blocks {
        if !missing.contains(&cid) {
            incomplete.insert_block(cid, bytes).unwrap();
        }
    }
    for name in [
        "empty_abs_rep",
        "empty_characteristic",
        "empty_global_source_identity",
    ] {
        let result = results.iter().find(|r| r.name == name).unwrap();
        assert!(
            incomplete.replay(&result.proof.parse().unwrap()).is_err(),
            "{name}"
        );
    }
}

#[test]
fn bad_predicates_and_forged_nonemptiness_fail_checked_authority() {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let a = type_variable("A");
    let open = variable("P", &function_type(&a, &bool_type()));
    for (predicate, source) in [
        (open, a.clone()),
        (all(&[]), a.clone()),
        (examples()[2].predicate.clone(), a),
    ] {
        let mut callback = |certificate: &str| {
            session
                .submit_json(certificate)
                .map(|r| r.proof.to_string())
        };
        assert!(
            Hol::new(&mut callback)
                .total_subtype("Rejected", &predicate, &source)
                .is_err()
        );
    }
    let fake = session
        .intern_json(&json!({"$type":"vc.cov.judgment","lhs":all(&[]),"rhs":all(&[])}).to_string())
        .unwrap();
    for rule in ["typedefAbsRep", "typedefRepAbs"] {
        assert!(session.submit_json(&json!({"$type":format!("vc.cov.proof#{rule}"),"name":"Forged","premise":{"$link":fake.to_string()}}).to_string()).is_err());
    }
}

#[test]
fn callbacks_do_not_create_proofs_and_distinct_predicates_keep_nominal_identity() {
    let mut calls = 0;
    let result = run_totalized_library(|_| {
        calls += 1;
        Err::<String, _>("receiver rejected")
    });
    assert_eq!(result.unwrap_err(), "receiver rejected");
    assert_eq!(calls, 1);
    let examples = examples();
    assert_ne!(examples[0].descriptor_cid(), examples[1].descriptor_cid());
    // Both are extensionally universal totalizations, while exact predicate
    // syntax and explicit names preserve distinct nominal declarations.
    assert_ne!(
        examples[0].totalized_predicate(),
        examples[1].totalized_predicate()
    );
    assert_ne!(
        examples[0].descriptor_cid(),
        covalence_math_hol::typedef::examples()[0].descriptor_cid()
    );
}

#[test]
fn wrong_handle_substitutions_and_false_proper_membership_cannot_establish_a_law() {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let empty = examples().remove(0);
    let mut callback = |certificate: &str| {
        session
            .submit_json(certificate)
            .map(|r| r.proof.to_string())
    };
    let mut hol = Hol::new(&mut callback);
    let p = hol
        .total_subtype(empty.name, &empty.predicate, &empty.source)
        .unwrap();
    assert!(
        hol.total_subtype_laws(
            &p,
            &bool_type(),
            &empty.generic_type(),
            &empty.abs(),
            &empty.rep()
        )
        .is_err()
    );
    let proper = examples().remove(2);
    let false_member = covalence_math_hol::typedef::application(
        &proper.predicate,
        &covalence_math_hol::boolean(false),
        &bool_type(),
    );
    let beta = session
        .submit_json(&json!({"$type":"vc.cov.proof#beta","term":false_member}).to_string())
        .unwrap();
    let reversed = session
        .submit_json(
            &json!({"$type":"vc.cov.proof#eqSymm","premise":{"$link":beta.proof.to_string()}})
                .to_string(),
        )
        .unwrap();
    let truth = session
        .submit_json(&json!({"$type":"vc.cov.proof#truth"}).to_string())
        .unwrap();
    assert!(session.submit_json(&json!({"$type":"vc.cov.proof#eqMp","equation":{"$link":reversed.proof.to_string()},"premise":{"$link":truth.proof.to_string()}}).to_string()).is_err());
}

#[test]
fn totalized_identity_ignores_proof_history_and_witness_only_parameters() {
    use covalence_math_hol::typedef::{application, lambda};
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let example = examples().remove(0);
    let mut callback = |certificate: &str| {
        session
            .submit_json(certificate)
            .map(|receipt| receipt.proof.to_string())
    };
    let mut hol = Hol::new(&mut callback);
    let original = hol
        .total_subtype(example.name, &example.predicate, &example.source)
        .unwrap();
    let d = variable("d", &type_variable("D"));
    let other_witness = application(&lambda(&d, &original.nonempty.witness), &d, &example.source);
    let witness_equation = hol.beta(&other_witness, None).unwrap();
    let predicate_reflexivity = hol
        .reflexivity(&original.nonempty.totalized_predicate, None)
        .unwrap();
    let applied = hol
        .application_congruence(&predicate_reflexivity, &witness_equation)
        .unwrap();
    let reversed = hol.symmetry(&applied).unwrap();
    let other_nonempty = hol
        .equality_mp(&reversed, &original.nonempty.proof)
        .unwrap();
    let other = hol
        .new_basic_type_definition(example.name, &other_nonempty)
        .unwrap();
    for (old, new) in [
        (original.ordinary.abs_rep, other.abs_rep),
        (original.ordinary.rep_abs, other.rep_abs),
    ] {
        assert_ne!(old, new);
        assert_eq!(
            session.replay(&old.parse().unwrap()).unwrap().judgment,
            session.replay(&new.parse().unwrap()).unwrap().judgment
        );
    }
    let descriptor = Value::decode(
        &session
            .block(&example.descriptor_cid().parse().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        descriptor,
        Value::from_json(&example.descriptor().to_string()).unwrap()
    );
    assert_eq!(example.descriptor()["params"], json!(["A"]));
}
