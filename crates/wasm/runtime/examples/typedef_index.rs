//! Regenerate reviewable typedef certificate/judgment addresses, never authority.
use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelSession, Value};
use covalence_wasm_runtime::{NamedProof, check_named_proofs};
use std::sync::Arc;

fn main() {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let proofs = covalence_math_hol::typedef::run_typedef_library(|json| {
        session
            .submit_json(json)
            .map(|receipt| receipt.proof.to_string())
    })
    .unwrap();
    let checked = check_named_proofs(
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
    .unwrap();
    let value = Value::decode(&session.block(&checked.index).unwrap()).unwrap();
    println!("{}", value.to_json().unwrap());
}
