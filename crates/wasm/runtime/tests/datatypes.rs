//! Real Rust/WASM list-library equivalence and result authority boundaries.

use std::{fs, path::PathBuf, sync::Arc};

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelSession, Sequent, Tm, Value};
use covalence_wasm_runtime::{
    ComponentLimits, Error, NamedProof, check_named_proofs, named_certificate_bundle,
    replay_named_index, run_component_many, run_component_many_with_limits,
};
use serde_json::json;

fn session() -> KernelSession {
    KernelSession::new(Arc::new(MemoryCas::default()))
}

fn guest() -> Vec<u8> {
    fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../target/glu/hol/hol.wasm"))
        .expect("glu build creates the Rust-authored hol.wasm")
}

fn native_proofs(session: &mut KernelSession) -> Vec<NamedProof> {
    covalence_math_list::run_library(|certificate| {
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
    Value::from_json(include_str!("../../../math/list/theorems.json")).unwrap()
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
fn rust_list_guest_returns_all_eighteen_universal_exact_pinned_proofs_and_replays_fresh() {
    let mut native = session();
    let proofs = native_proofs(&mut native);
    let expected = check_named_proofs(&mut native, proofs, 256).unwrap();
    let pinned = pinned();
    assert_eq!(
        expected.index,
        covalence_kernel::Cid::from(pinned.cid().unwrap())
    );
    assert_eq!(expected.entries.len(), 18);
    for (name, statement) in covalence_math_list::expected_theorems() {
        let statement = native
            .term(&Value::from_json(&statement.to_string()).unwrap())
            .unwrap();
        let exact = Sequent {
            lhs: Tm::all(vec![]).unwrap(),
            rhs: statement,
        };
        assert_eq!(
            expected.entries[&name].judgment,
            exact.value(),
            "complete universal statement {name}"
        );
    }
    let mut wasm = session();
    let actual = run_component_many(&mut wasm, &guest(), "lists").unwrap_or_else(|error| {
        panic!(
            "list guest failed after {} checked certificates: {error}",
            wasm.checked_len()
        )
    });
    assert_eq!(
        actual.entries, expected.entries,
        "every certificate CID and full sequent agrees"
    );
    assert_eq!(
        actual.index, expected.index,
        "canonical proof/judgment index agrees"
    );
    let bundle = named_certificate_bundle(&mut wasm, &actual.index).unwrap();
    let mut fresh = session();
    import_bundle(&mut fresh, &bundle, None);
    assert_eq!(
        fresh.checked_len(),
        0,
        "authenticated data alone grants no theorem"
    );
    let replayed = replay_named_index(&mut fresh, &actual.index).unwrap();
    assert_eq!(replayed.entries, expected.entries);
    assert_eq!(replayed.index, expected.index);
}

#[test]
fn incomplete_or_forged_list_results_never_produce_an_authenticated_named_index() {
    let mut native = session();
    let proofs = native_proofs(&mut native);
    let expected = check_named_proofs(&mut native, proofs, 256).unwrap();
    let bundle = named_certificate_bundle(&mut native, &expected.index).unwrap();
    let mut fresh = session();
    import_bundle(&mut fresh, &bundle, Some(expected.index));
    assert!(fresh.block(&expected.index).is_err());
    let data = fresh.intern(Value::Integer(7)).unwrap();
    let partial = vec![
        NamedProof {
            name: "cat_assoc".into(),
            proof: expected.entries["cat_assoc"].proof.to_string(),
        },
        NamedProof {
            name: "forged".into(),
            proof: data.to_string(),
        },
    ];
    assert!(matches!(
        check_named_proofs(&mut fresh, partial, 256),
        Err(Error::Kernel { .. })
    ));
    assert!(fresh.block(&expected.index).is_err());
    // Replace an entry's advertised sequent with authenticated unrelated data.
    // CID authenticity is insufficient; fresh proof replay must match it.
    let mut forged: serde_json::Value = serde_json::from_str(&pinned().to_json().unwrap()).unwrap();
    forged["entries"]["cat_assoc"]["judgment"] = json!({"$link":data.to_string()});
    let forged = fresh
        .intern(Value::from_json(&forged.to_string()).unwrap())
        .unwrap();
    assert!(matches!(
        replay_named_index(&mut fresh, &forged),
        Err(Error::JudgmentMismatch)
    ));
}

#[test]
fn unknown_guest_dispatch_and_execution_limits_are_failures_without_index_authority() {
    let bytes = guest();
    let index: covalence_kernel::Cid = pinned().cid().unwrap().into();
    let mut unknown = session();
    assert!(matches!(
        run_component_many(&mut unknown, &bytes, "unknown"),
        Err(Error::Guest { .. })
    ));
    assert_eq!(unknown.checked_len(), 0);
    assert!(unknown.block(&index).is_err());
    let mut limited = session();
    assert!(
        run_component_many_with_limits(
            &mut limited,
            &bytes,
            "lists",
            ComponentLimits {
                fuel: 0,
                ..ComponentLimits::default()
            }
        )
        .is_err()
    );
    assert_eq!(limited.checked_len(), 0);
    assert!(limited.block(&index).is_err());
    let mut count_limited = session();
    let failed = run_component_many_with_limits(
        &mut count_limited,
        &bytes,
        "lists",
        ComponentLimits {
            fuel: 1_000_000_000,
            max_results: 17,
            ..ComponentLimits::default()
        },
    );
    assert!(
        matches!(failed,Err(Error::Guest { message }) if message.contains("named proof result count"))
    );
    assert!(count_limited.block(&index).is_err());
}
