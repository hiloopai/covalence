//! Regenerate the checked Nat name/proof/judgment manifest, never authority.
use covalence_cas_memory::MemoryCas;
use covalence_kernel::{KernelSession, Value};
use serde_json::json;
use std::sync::Arc;

fn main() {
    let mut session = KernelSession::foundation(Arc::new(MemoryCas::default()));
    session.install_foundation().unwrap();
    let proofs = covalence_math_hol::nat_foundation::run_nat_foundation_library(|certificate| {
        session
            .submit_json(certificate)
            .map(|receipt| receipt.proof.to_string())
    })
    .unwrap();
    let mut entries = serde_json::Map::new();
    for proof in proofs {
        let receipt = session.replay(&proof.proof.parse().unwrap()).unwrap();
        entries.insert(proof.name, json!({"proof":{"$link":proof.proof},"judgment":{"$link":receipt.judgment.cid().unwrap().to_string()}}));
    }
    let index = json!({"$type":"vc.cov.proofs#index","entries":entries});
    if std::env::args().any(|arg| arg == "--cid") {
        let value = Value::from_json(&index.to_string()).unwrap();
        let cid = value.cid().unwrap();
        let digest = cid
            .digest()
            .iter()
            .map(|byte| format!("\\x{byte:02x}"))
            .collect::<String>();
        println!("{cid} b\"{digest}\"");
    } else {
        println!("{}", serde_json::to_string_pretty(&index).unwrap());
    }
}
