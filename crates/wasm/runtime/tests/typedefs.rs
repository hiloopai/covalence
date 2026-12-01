//! Exact native/WASM conservative typedef laws and fresh-store authority checks.
use std::{fs, path::PathBuf, sync::Arc};

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelSession, Sequent, Tm, Value};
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
    covalence_math_hol::typedef::run_typedef_library(|certificate| {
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
    Value::from_json(include_str!("../../../math/hol/typedef-theorems.json")).unwrap()
}

fn import_bundle(
    fresh: &mut KernelSession,
    bundle: &serde_json::Value,
    skip: Option<covalence_kernel::Cid>,
) {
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
fn rust_typedef_guest_matches_every_exact_native_law_and_replays_fresh() {
    let mut native = session();
    let proofs = native_proofs(&mut native);
    let expected = check_named_proofs(&mut native, proofs, 256).unwrap();
    let statements = covalence_math_hol::typedef::expected_theorems();
    assert_eq!(expected.entries.len(), 16);
    assert_eq!(expected.entries.len(), statements.len());
    assert_eq!(
        expected.index,
        covalence_kernel::Cid::from(pinned().cid().unwrap()),
        "pinned certificate/judgment index"
    );
    assert_eq!(
        expected.index.to_string(),
        covalence_math_hol::typedef::special::THEOREM_INDEX_CID
    );
    for (name, statement) in statements {
        let statement = native
            .term(&Value::from_json(&statement.to_string()).unwrap())
            .unwrap();
        assert_eq!(
            expected.entries[&name].judgment,
            Sequent {
                lhs: Tm::all(vec![]).unwrap(),
                rhs: statement,
            }
            .value(),
            "complete assumption-free law {name}"
        );
    }
    let mut wasm = session();
    let actual = run_component_many(&mut wasm, &guest(), "typedefs").unwrap();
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
}

#[test]
fn generated_descriptors_are_transferable_data_and_checked_laws_reconstruct_them() {
    let mut native = session();
    let proofs = native_proofs(&mut native);
    let checked = check_named_proofs(&mut native, proofs, 256).unwrap();
    let bundle = named_certificate_bundle(&mut native, &checked.index).unwrap();
    let blocks = bundle["blocks"].as_array().unwrap();
    let generated = blocks
        .iter()
        .filter(|block| {
            let value: serde_json::Value =
                serde_json::from_str(block["json"].as_str().unwrap()).unwrap();
            value["$type"] == "vc.cov.def#typedef"
                || (value["$type"] == "vc.cov.def#schemeDecl"
                    && value["name"].as_str().unwrap().starts_with("typedef:"))
        })
        .map(|block| block["cid"].as_str().unwrap().to_owned())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(generated.len(), 9, "three descriptors and six declarations");
    for example in covalence_math_hol::typedef::examples() {
        assert!(generated.contains(example.descriptor_cid()));
    }
    let stripped = serde_json::json!({
        "blocks":blocks.iter().filter(|block| !generated.contains(block["cid"].as_str().unwrap())).collect::<Vec<_>>()
    });
    let mut fresh = session();
    import_bundle(&mut fresh, &stripped, None);
    assert_eq!(fresh.checked_len(), 0);
    let replayed = replay_named_index(&mut fresh, &checked.index).unwrap();
    assert_eq!(replayed.entries, checked.entries);
    for cid in generated {
        assert!(fresh.block(&cid.parse().unwrap()).is_ok());
    }

    // An independently used abstraction term requires its authenticated scheme
    // declaration. A type descriptor or imported result index grants no law.
    let example = covalence_math_hol::typedef::examples().remove(0);
    let abs = example.laws()[0]["body"]["args"][0]["fn"].clone();
    let abs_cid = abs["def"]["$link"].as_str().unwrap().parse().unwrap();
    let reflexivity = serde_json::json!({"$type":"vc.cov.proof#eqRefl","term":abs});
    let mut missing_declaration = session();
    import_bundle(&mut missing_declaration, &bundle, Some(abs_cid));
    assert!(matches!(
        missing_declaration.submit_json(&reflexivity.to_string()),
        Err(covalence_kernel::Error::Missing { .. })
    ));
    assert_eq!(missing_declaration.checked_len(), 0);
    assert!(
        missing_declaration
            .insert_block(abs_cid, Value::Integer(0).encode().unwrap())
            .is_err(),
        "foreign bytes cannot authenticate the required declaration"
    );
    assert_eq!(missing_declaration.checked_len(), 0);
    let declaration = Value::from_json(&example.abs_declaration().to_string()).unwrap();
    missing_declaration
        .insert_block(abs_cid, declaration.encode().unwrap())
        .unwrap();
    let receipt = missing_declaration
        .submit_json(&reflexivity.to_string())
        .unwrap();
    assert_eq!(
        receipt.judgment,
        native
            .submit_json(&reflexivity.to_string())
            .unwrap()
            .judgment
    );

    let mut descriptor_only = session();
    let descriptor = descriptor_only
        .intern_json(&example.descriptor().to_string())
        .unwrap();
    assert_eq!(descriptor.to_string(), example.descriptor_cid());
    assert!(matches!(
        descriptor_only.submit_json(
            &serde_json::json!({"$type":"vc.cov.proof#typedefAbsRep", "name":example.name,
                "premise":{"$link":descriptor.to_string()}})
            .to_string()
        ),
        Err(covalence_kernel::Error::Invalid { .. })
    ));
    assert_eq!(descriptor_only.checked_len(), 0);
}

#[test]
fn typedef_index_rejects_absent_witness_proofs_and_guest_resource_failures() {
    let mut native = session();
    let proofs = native_proofs(&mut native);
    let expected = check_named_proofs(&mut native, proofs, 256).unwrap();
    let bundle = named_certificate_bundle(&mut native, &expected.index).unwrap();
    let witness = bundle["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|block| {
            let certificate: serde_json::Value =
                serde_json::from_str(block["json"].as_str().unwrap()).unwrap();
            matches!(
                certificate["$type"].as_str(),
                Some("vc.cov.proof#typedefAbsRep" | "vc.cov.proof#typedefRepAbs")
            )
            .then(|| {
                certificate["premise"]["$link"]
                    .as_str()
                    .unwrap()
                    .parse()
                    .unwrap()
            })
        })
        .expect("a typedef law must depend on its checked nonemptiness theorem");
    let mut missing = session();
    import_bundle(&mut missing, &bundle, Some(witness));
    assert_eq!(missing.checked_len(), 0);
    assert!(matches!(
        replay_named_index(&mut missing, &expected.index),
        Err(Error::Kernel { .. })
    ));

    let bytes = guest();
    let mut fuel_limited = session();
    assert!(
        run_component_many_with_limits(
            &mut fuel_limited,
            &bytes,
            "typedefs",
            ComponentLimits {
                fuel: 0,
                ..ComponentLimits::default()
            }
        )
        .is_err()
    );
    assert_eq!(fuel_limited.checked_len(), 0);
    assert!(fuel_limited.block(&expected.index).is_err());

    let mut count_limited = session();
    let rejected = run_component_many_with_limits(
        &mut count_limited,
        &bytes,
        "typedefs",
        ComponentLimits {
            fuel: 100_000_000,
            max_results: expected.entries.len() - 1,
            ..ComponentLimits::default()
        },
    );
    assert!(
        matches!(rejected, Err(Error::Guest { message }) if message.contains("named proof result count"))
    );
    assert!(count_limited.block(&expected.index).is_err());
}
