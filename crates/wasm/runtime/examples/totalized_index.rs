//! Regenerate totalized certificate/judgment addresses, never theorem authority.
use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelSession, Value};
use covalence_wasm_runtime::{
    ComponentLimits, NamedProof, check_named_proofs, run_component_many_with_limits,
};
use std::{fs, path::PathBuf, sync::Arc};

fn main() {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    // An optional explicit fuel argument measures the actual guest profile.
    // It changes execution resources only; all returned proofs still replay.
    let checked = if let Some(fuel) = std::env::args().nth(1) {
        let fuel = fuel
            .parse()
            .expect("optional argument is WASM execution fuel");
        let bytes = fs::read(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../target/glu/hol/hol.wasm"),
        )
        .expect("glu build creates hol.wasm");
        run_component_many_with_limits(
            &mut session,
            &bytes,
            "totalized",
            ComponentLimits {
                fuel,
                ..ComponentLimits::default()
            },
        )
        .expect("the explicit guest resource profile must complete")
    } else {
        let proofs = covalence_math_hol::totalized::run_totalized_library(|json| {
            session
                .submit_json(json)
                .map(|receipt| receipt.proof.to_string())
        })
        .unwrap();
        check_named_proofs(
            &mut session,
            proofs
                .into_iter()
                .map(|proof| NamedProof {
                    name: proof.name,
                    proof: proof.proof,
                })
                .collect(),
            256,
        )
        .unwrap()
    };
    let value = Value::decode(&session.block(&checked.index).unwrap()).unwrap();
    println!("{}", value.to_json().unwrap());
}
