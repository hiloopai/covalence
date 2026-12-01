use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelSession, Value};
use covalence_wasm_runtime::{
    Error, NamedProof, check_named_proofs, named_certificate_bundle, replay_named_index,
    run_component, run_component_many,
};
use std::{fs, path::PathBuf, sync::Arc};

fn session() -> KernelSession {
    KernelSession::new(Arc::new(MemoryCas::default()))
}
fn library(session: &mut KernelSession) -> Vec<NamedProof> {
    covalence_math_hol::run_library(|json| session.submit_json(json).map(|r| r.proof.to_string()))
        .unwrap()
        .into_iter()
        .map(|p| NamedProof {
            name: p.name,
            proof: p.proof,
        })
        .collect()
}
#[test]
fn every_named_proof_is_replayed_and_index_addresses_are_checked() {
    let mut native = session();
    let proofs = library(&mut native);
    let checked = check_named_proofs(&mut native, proofs, 256).unwrap();
    let bundle = named_certificate_bundle(&mut native, &checked.index).unwrap();
    let mut fresh = session();
    for block in bundle["blocks"].as_array().unwrap() {
        let value = Value::from_json(block["json"].as_str().unwrap()).unwrap();
        fresh
            .insert_block(
                block["cid"].as_str().unwrap().parse().unwrap(),
                value.encode().unwrap(),
            )
            .unwrap();
    }
    assert_eq!(fresh.checked_len(), 0);
    let replayed = replay_named_index(&mut fresh, &checked.index).unwrap();
    assert_eq!(replayed.entries, checked.entries);
    assert_eq!(replayed.index, checked.index);
    let data = native.intern(Value::Integer(123)).unwrap();
    let partial = vec![
        NamedProof {
            name: "valid".into(),
            proof: checked.entries["identity"].proof.to_string(),
        },
        NamedProof {
            name: "forged".into(),
            proof: data.to_string(),
        },
    ];
    assert!(matches!(
        check_named_proofs(&mut native, partial, 256),
        Err(Error::Kernel { .. })
    ));
    let duplicate = || NamedProof {
        name: "identity".into(),
        proof: checked.entries["identity"].proof.to_string(),
    };
    assert!(matches!(
        check_named_proofs(&mut native, vec![duplicate(), duplicate()], 256),
        Err(Error::Guest { .. })
    ));
    let mut index = Value::decode(&native.block(&checked.index).unwrap()).unwrap();
    let Value::Map(map) = &mut index else {
        panic!("index record")
    };
    let Value::Map(entries) = map.get_mut("entries").unwrap() else {
        panic!("entries map")
    };
    let Value::Map(entry) = entries.get_mut("identity").unwrap() else {
        panic!("named entry")
    };
    entry.insert("judgment".into(), Value::Link(data.try_into().unwrap()));
    let forged = native.intern(index).unwrap();
    assert!(matches!(
        replay_named_index(&mut native, &forged),
        Err(Error::JudgmentMismatch)
    ));
}

#[test]
fn named_bundle_replays_opaque_type_names_without_requiring_content_blocks() {
    let mut native = session();
    let unavailable = covalence_wasm_runtime::component_cid(b"unavailable opaque type name");
    let proof = native
        .submit_json(
            &serde_json::json!({
                "$type":"vc.cov.proof#eqRefl",
                "term":{
                    "$type":"vc.cov.tm#var", "name":"x",
                    "ty":{"$type":"vc.cov.ty#const", "def":{"$link":unavailable.to_string()}}
                }
            })
            .to_string(),
        )
        .unwrap();
    assert!(native.block(&unavailable).is_err());
    let checked = check_named_proofs(
        &mut native,
        vec![NamedProof {
            name: "opaque_reflexivity".into(),
            proof: proof.proof.to_string(),
        }],
        256,
    )
    .unwrap();
    let bundle = named_certificate_bundle(&mut native, &checked.index).unwrap();
    let mut fresh = session();
    for block in bundle["blocks"].as_array().unwrap() {
        let value = Value::from_json(block["json"].as_str().unwrap()).unwrap();
        fresh
            .insert_block(
                block["cid"].as_str().unwrap().parse().unwrap(),
                value.encode().unwrap(),
            )
            .unwrap();
    }
    assert!(fresh.block(&unavailable).is_err());
    assert_eq!(fresh.checked_len(), 0);
    assert_eq!(
        replay_named_index(&mut fresh, &checked.index)
            .unwrap()
            .entries,
        checked.entries
    );
    assert!(matches!(
        check_named_proofs(
            &mut fresh,
            vec![NamedProof {
                name: "forged".into(),
                proof: unavailable.to_string(),
            }],
            256,
        ),
        Err(Error::Kernel { .. })
    ));
}

#[test]
fn operator_names_with_missing_or_unrelated_contents_remain_opaque_in_bundles() {
    let mut native = session();
    let unavailable = covalence_wasm_runtime::component_cid(b"unavailable opaque operator");
    let unrelated = native.intern(Value::Integer(42)).unwrap();
    for operator in [unavailable, unrelated] {
        let proof = native
            .submit_json(
                &serde_json::json!({
                    "$type":"vc.cov.proof#eqRefl",
                    "term":{
                        "$type":"vc.cov.tm#var", "name":"x",
                        "ty":{"$type":"vc.cov.ty#app", "op":{"$link":operator.to_string()},
                            "arity":1,"args":[{"$type":"vc.cov.ty#nat"}]}
                    }
                })
                .to_string(),
            )
            .unwrap();
        let checked = check_named_proofs(
            &mut native,
            vec![NamedProof {
                name: "opaque_operator_reflexivity".into(),
                proof: proof.proof.to_string(),
            }],
            256,
        )
        .unwrap();
        let bundle = named_certificate_bundle(&mut native, &checked.index).unwrap();
        let mut fresh = session();
        for block in bundle["blocks"].as_array().unwrap() {
            let value = Value::from_json(block["json"].as_str().unwrap()).unwrap();
            fresh
                .insert_block(
                    block["cid"].as_str().unwrap().parse().unwrap(),
                    value.encode().unwrap(),
                )
                .unwrap();
        }
        assert!(fresh.block(&operator).is_err());
        assert_eq!(fresh.checked_len(), 0);
        assert_eq!(
            replay_named_index(&mut fresh, &checked.index)
                .unwrap()
                .entries,
            checked.entries
        );
    }
}
#[test]
fn rust_hol_guest_returns_the_same_multiple_proofs_as_native_execution() {
    let bytes = fs::read(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../target/glu/hol/hol.wasm"),
    )
    .expect("glu build creates hol.wasm");
    let mut native = session();
    let proofs = library(&mut native);
    let expected = check_named_proofs(&mut native, proofs, 256).unwrap();
    let pinned = Value::from_json(include_str!("../../../../proofs/hol/theorems.json")).unwrap();
    let pinned_cid: covalence_kernel::Cid = pinned.cid().unwrap().into();
    assert_eq!(expected.index, pinned_cid);
    let Value::Map(fields) = &pinned else {
        panic!("pinned index record")
    };
    let Some(Value::Map(table)) = fields.get("entries") else {
        panic!("pinned theorem table")
    };
    assert_eq!(table.len(), 17);
    assert_eq!(table.len(), expected.entries.len());
    for (name, receipt) in &expected.entries {
        let Some(Value::Map(entry)) = table.get(name) else {
            panic!("missing pinned theorem {name}")
        };
        assert_eq!(
            entry.get("proof"),
            Some(&Value::Link(receipt.proof.try_into().unwrap())),
            "{name}: pinned certificate"
        );
        assert_eq!(
            entry.get("judgment"),
            Some(&Value::Link(receipt.judgment.cid().unwrap())),
            "{name}: pinned full sequent"
        );
    }
    let mut guest = session();
    let actual = run_component_many(&mut guest, &bytes, "").unwrap();
    assert_eq!(actual.entries, expected.entries);
    assert_eq!(actual.index, pinned_cid);
    // The compatible single export must work under the single-proof runner's
    // standard budget, rather than computing the entire multi-proof library.
    let mut single = session();
    assert_eq!(
        run_component(&mut single, &bytes, "", None).unwrap(),
        expected.entries["identity"]
    );
    assert_eq!(single.checked_len(), 1);
    let mut propositional = session();
    let proofs = covalence_math_hol::prove_propositional(|json| {
        propositional.submit_json(json).map(|r| r.proof.to_string())
    })
    .unwrap()
    .into_iter()
    .map(|p| NamedProof {
        name: p.name,
        proof: p.proof,
    })
    .collect();
    let expected_propositional = check_named_proofs(&mut propositional, proofs, 256).unwrap();
    let mut guest_propositional = session();
    let actual_propositional =
        run_component_many(&mut guest_propositional, &bytes, "propositional").unwrap();
    assert_eq!(actual_propositional.entries, expected_propositional.entries);
    assert_eq!(actual_propositional.index, expected_propositional.index);
    assert!(matches!(
        run_component_many(&mut guest, &bytes, "duplicate"),
        Err(Error::Guest { .. })
    ));
    assert!(matches!(
        run_component_many(&mut guest, &bytes, "malformed"),
        Err(Error::Cid { .. })
    ));
    let judgment = guest
        .intern(actual.entries["identity"].judgment.clone())
        .unwrap();
    assert!(matches!(
        run_component_many(&mut guest, &bytes, &format!("return:{judgment}")),
        Err(Error::Kernel { .. })
    ));
    assert!(matches!(
        run_component_many(&mut guest, &bytes, &format!("append:{judgment}")),
        Err(Error::Kernel { .. })
    ));
}
