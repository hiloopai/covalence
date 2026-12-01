//! Minimal native API probe using the same checking callback as WASM guests.

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelSession, Nat};
use covalence_math_hol::nat_type;
use covalence_math_list::{ListDefinitions, cat, len, list, run_library};
use covalence_math_nat::literal;
use serde_json::json;
use std::sync::Arc;

fn main() {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let definitions = ListDefinitions::install(|declaration| {
        session.define_json(declaration).map(|cid| cid.to_string())
    })
    .unwrap();
    let nat = nat_type();
    let xs = list(
        &nat,
        &[literal(&Nat::from(1_u8)), literal(&Nat::from(2_u8))],
    );
    let ys = definitions.singleton(&nat, &literal(&Nat::from(3_u8)));
    let empty = definitions.empty(&nat);
    let constructed = definitions.cons(&nat, &literal(&Nat::from(3_u8)), &empty);
    let receipt = session
        .submit_json(&json!({"$type":"vc.cov.proof#termReduce","term":constructed}).to_string())
        .unwrap();
    println!("cons 3 empty: {}", receipt.judgment.to_json().unwrap());
    let concatenated = cat(&nat, &xs, &ys);
    let certificate = json!({"$type":"vc.cov.proof#termReduce","term":len(&nat,&concatenated)});
    let receipt = session.submit_json(&certificate.to_string()).unwrap();
    println!("len [1,2] ++ [3]: {}", receipt.judgment.to_json().unwrap());
    for result in run_library(|certificate| {
        session
            .submit_json(certificate)
            .map(|receipt| receipt.proof.to_string())
    })
    .unwrap()
    {
        // The callback checked each result. An external consumer must replay
        // the returned CID and authenticate its exact sequent independently.
        println!("{} => {}", result.name, result.proof);
    }
}
