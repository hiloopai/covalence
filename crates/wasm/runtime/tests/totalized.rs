//! Exact proof-producing totalization through native and actual WASM callbacks.
use std::{fs, path::PathBuf, sync::Arc};

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{Cid, KernelSession, Value};
use covalence_wasm_runtime::{
    ComponentLimits, Error, NamedProof, check_named_proofs, named_certificate_bundle,
    replay_named_index, run_component_many, run_component_many_with_limits,
};

fn session() -> KernelSession {
    KernelSession::new(Arc::new(MemoryCas::default()))
}

fn guest() -> Vec<u8> {
    fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../target/glu/hol/hol.wasm"))
        .expect("glu build creates the Rust-authored hol.wasm")
}

fn native_proofs(session: &mut KernelSession) -> Vec<NamedProof> {
    covalence_math_hol::totalized::run_totalized_library(|certificate| {
        session
            .submit_json(certificate)
            .map(|receipt| receipt.proof.to_string())
    })
    .unwrap()
    .into_iter()
    .map(|proof| NamedProof {
        name: proof.name,
        proof: proof.proof,
    })
    .collect()
}

fn pinned() -> Value {
    Value::from_json(include_str!("../../../math/hol/totalized-theorems.json")).unwrap()
}

fn import_bundle(fresh: &mut KernelSession, bundle: &serde_json::Value, skip: Option<Cid>) {
    for block in bundle["blocks"].as_array().unwrap() {
        let cid = block["cid"].as_str().unwrap().parse().unwrap();
        if skip == Some(cid) {
            continue;
        }
        let value = Value::from_json(block["json"].as_str().unwrap()).unwrap();
        fresh.insert_block(cid, value.encode().unwrap()).unwrap();
    }
}

#[test]
fn totalized_guest_matches_every_full_native_sequent_and_replays_fresh() {
    let mut native = session();
    let proofs = native_proofs(&mut native);
    let expected = check_named_proofs(&mut native, proofs, 256).unwrap();
    let statements = covalence_math_hol::totalized::expected_sequents();
    assert_eq!(expected.entries.len(), 125);
    assert_eq!(expected.entries.len(), statements.len());
    assert_eq!(
        expected.index,
        Cid::from(pinned().cid().unwrap()),
        "pinned certificate/judgment index"
    );
    assert_eq!(
        expected.index.to_string(),
        covalence_math_hol::totalized::special::THEOREM_INDEX_CID
    );
    for (name, statement) in statements {
        assert_eq!(
            expected.entries[&name].judgment,
            Value::from_json(&statement.to_string()).unwrap(),
            "complete quantified law with its exact context: {name}"
        );
    }

    let mut wasm = session();
    let actual = run_component_many(&mut wasm, &guest(), "totalized").unwrap();
    assert_eq!(
        actual.entries, expected.entries,
        "proofs and full judgments"
    );
    assert_eq!(actual.index, expected.index, "canonical result index");

    let bundle = named_certificate_bundle(&mut wasm, &actual.index).unwrap();
    let mut fresh = session();
    import_bundle(&mut fresh, &bundle, None);
    assert_eq!(
        fresh.checked_len(),
        0,
        "imported data establishes no theorem"
    );
    let replayed = replay_named_index(&mut fresh, &actual.index).unwrap();
    assert_eq!(replayed.entries, expected.entries);
    assert_eq!(replayed.index, expected.index);
    for entry in expected.entries.values() {
        assert_eq!(
            fresh.replay(&entry.proof).unwrap(),
            *entry,
            "every exported certificate is independently available after fresh replay"
        );
    }
}

#[test]
fn totalized_index_requires_the_actual_checked_nonemptiness_certificate() {
    let mut native = session();
    let proofs = native_proofs(&mut native);
    let checked = check_named_proofs(&mut native, proofs, 256).unwrap();
    let bundle = named_certificate_bundle(&mut native, &checked.index).unwrap();
    let dependency = bundle["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|block| {
            let certificate: serde_json::Value =
                serde_json::from_str(block["json"].as_str().unwrap()).unwrap();
            (certificate["$type"] == "vc.cov.proof#typedefAbsRep").then(|| {
                certificate["premise"]["$link"]
                    .as_str()
                    .unwrap()
                    .parse::<Cid>()
                    .unwrap()
            })
        })
        .expect("ordinary typedef law has a checked totalized witness dependency");
    let mut missing = session();
    import_bundle(&mut missing, &bundle, Some(dependency));
    assert_eq!(missing.checked_len(), 0);
    assert!(matches!(
        replay_named_index(&mut missing, &checked.index),
        Err(Error::Kernel { .. })
    ));
    assert!(missing.replay(&dependency).is_err());
    assert!(
        missing
            .insert_block(dependency, Value::Integer(0).encode().unwrap())
            .is_err(),
        "corrupt replacement bytes cannot authenticate a missing proof"
    );

    let mut forged = pinned();
    let Value::Map(fields) = &mut forged else {
        panic!("named index record")
    };
    let Value::Map(entries) = fields.get_mut("entries").unwrap() else {
        panic!("entry map")
    };
    let Value::Map(entry) = entries.values_mut().next().unwrap() else {
        panic!("entry record")
    };
    entry.insert("proof".into(), entry["judgment"].clone());
    let mut forged_store = session();
    import_bundle(&mut forged_store, &bundle, None);
    let forged_index = forged_store.intern(forged).unwrap();
    assert_eq!(forged_store.checked_len(), 0);
    assert!(matches!(
        replay_named_index(&mut forged_store, &forged_index),
        Err(Error::Kernel { .. })
    ));
    assert_eq!(
        forged_store.checked_len(),
        0,
        "success labels grant no truth"
    );
}

#[test]
fn totalized_law_replay_reconstructs_generated_descriptor_and_role_blocks() {
    let mut native = session();
    let proofs = native_proofs(&mut native);
    let checked = check_named_proofs(&mut native, proofs, 256).unwrap();
    let bundle = named_certificate_bundle(&mut native, &checked.index).unwrap();
    let generated = bundle["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|block| {
            let value: serde_json::Value =
                serde_json::from_str(block["json"].as_str().unwrap()).unwrap();
            value["$type"] == "vc.cov.def#typedef"
                || (value["$type"] == "vc.cov.def#schemeDecl"
                    && value["name"].as_str().unwrap().starts_with("typedef:"))
        })
        .map(|block| block["cid"].as_str().unwrap().parse::<Cid>().unwrap())
        .collect::<std::collections::BTreeSet<_>>();
    assert!(!generated.is_empty());
    let stripped = serde_json::json!({"blocks":bundle["blocks"].as_array().unwrap()
        .iter().filter(|block| !generated.contains(&block["cid"].as_str().unwrap().parse::<Cid>().unwrap()))
        .collect::<Vec<_>>()});
    let mut fresh = session();
    import_bundle(&mut fresh, &stripped, None);
    assert_eq!(fresh.checked_len(), 0);
    assert_eq!(
        replay_named_index(&mut fresh, &checked.index)
            .unwrap()
            .entries,
        checked.entries
    );
    for cid in generated {
        assert!(fresh.block(&cid).is_ok(), "law replay reconstructs {cid}");
    }
}

#[test]
fn a_totalized_defined_predicate_still_requires_its_authenticated_body() {
    use covalence_math_hol::{Hol, all, bool_type, function_type, type_variable, variable};

    let mut native = session();
    let a = type_variable("A");
    let r = variable("r", &a);
    let body = covalence_math_hol::typedef::lambda(&r, &all(&[]));
    let definition = native
        .define_json(
            &serde_json::json!({"$type":"vc.cov.def#schemeTerm",
                "params":["A"],"body":body})
            .to_string(),
        )
        .unwrap();
    let predicate = serde_json::json!({"$type":"vc.cov.tm#const",
        "def":{"$link":definition.to_string()},"tys":[a.clone()],
        "ty":function_type(&a,&bool_type())});
    let proofs = {
        let mut infer = |certificate: &str| {
            native
                .submit_json(certificate)
                .map(|receipt| receipt.proof.to_string())
        };
        Hol::new(&mut infer)
            .total_subtype("DefinedTotalized", &predicate, &a)
            .unwrap()
    };
    let checked = check_named_proofs(
        &mut native,
        vec![
            NamedProof {
                name: "defined_abs_rep".into(),
                proof: proofs.ordinary.abs_rep,
            },
            NamedProof {
                name: "defined_rep_abs".into(),
                proof: proofs.ordinary.rep_abs,
            },
        ],
        256,
    )
    .unwrap();
    let bundle = named_certificate_bundle(&mut native, &checked.index).unwrap();
    assert!(
        bundle["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|block| { block["cid"].as_str().unwrap() == definition.to_string() })
    );

    let mut missing = session();
    import_bundle(&mut missing, &bundle, Some(definition));
    assert_eq!(missing.checked_len(), 0);
    assert!(matches!(
        replay_named_index(&mut missing, &checked.index),
        Err(Error::Kernel { .. })
    ));
    assert!(
        missing
            .insert_block(definition, Value::Integer(9).encode().unwrap())
            .is_err(),
        "foreign syntax cannot replace the authenticated predicate body"
    );
    let mut fresh = session();
    import_bundle(&mut fresh, &bundle, None);
    assert_eq!(fresh.checked_len(), 0);
    assert_eq!(
        replay_named_index(&mut fresh, &checked.index)
            .unwrap()
            .entries,
        checked.entries
    );
}

#[test]
fn totalized_guest_budget_and_count_failures_never_create_a_success_index() {
    let bytes = guest();
    let expected_index = Cid::from(pinned().cid().unwrap());
    let mut exhausted = session();
    assert!(
        run_component_many_with_limits(
            &mut exhausted,
            &bytes,
            "totalized",
            ComponentLimits {
                fuel: 0,
                ..ComponentLimits::default()
            }
        )
        .is_err()
    );
    assert_eq!(exhausted.checked_len(), 0);
    assert!(exhausted.block(&expected_index).is_err());

    let mut too_many = session();
    let rejected = run_component_many_with_limits(
        &mut too_many,
        &bytes,
        "totalized",
        ComponentLimits {
            fuel: 1_000_000_000,
            max_results: covalence_math_hol::totalized::expected_sequents().len() - 1,
            ..ComponentLimits::default()
        },
    );
    assert!(
        matches!(rejected, Err(Error::Guest { message }) if message.contains("named proof result count"))
    );
    assert!(too_many.block(&expected_index).is_err());

    let mut forged_guest = session();
    let data = forged_guest.intern(Value::Integer(7)).unwrap();
    assert!(matches!(
        run_component_many(&mut forged_guest, &bytes, &format!("return:{data}")),
        Err(Error::Kernel { .. })
    ));
    assert_eq!(forged_guest.checked_len(), 0);
    assert!(forged_guest.block(&expected_index).is_err());
}
