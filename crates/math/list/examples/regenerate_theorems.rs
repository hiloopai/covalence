//! Regenerate the checked primitive List manifest after canonical encoding changes.
use covalence_cas_memory::MemoryCas;
use covalence_kernel::KernelSession;
use serde_json::json;
use std::sync::Arc;

fn main() {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let proofs = covalence_math_list::run_library(|certificate| {
        session
            .submit_json(certificate)
            .map(|receipt| receipt.proof.to_string())
    })
    .unwrap();
    let mut entries = serde_json::Map::new();
    for proof in proofs {
        let receipt = session.replay(&proof.proof.parse().unwrap()).unwrap();
        entries.insert(proof.name,json!({"proof":{"$link":proof.proof},"judgment":{"$link":receipt.judgment.cid().unwrap().to_string()}}));
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({"$type":"vc.cov.proofs#index","entries":entries}))
            .unwrap()
    );
}
