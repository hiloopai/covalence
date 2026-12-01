//! Shared userspace export: execution must reproduce the entire checked receipt.

use std::sync::Arc;

use base64::{Engine, engine::general_purpose::STANDARD};
use covalence_cas_memory::MemoryCas;
use covalence_kernel::KernelSession;
use covalence_wasm_runtime as host;
use serde_json::json;

use crate::{Json, Result, invalid, receipt};

pub fn export(session: &mut KernelSession, proof: &str) -> Result<Json> {
    let proof = proof.parse()?;
    let expected = session.replay(&proof)?;
    let bundle = host::certificate_bundle(session, &proof)?;
    let generated = covalence_proof_wasm::generate_json(&bundle.to_string())?;
    let mut fresh = KernelSession::new(Arc::new(MemoryCas::default()));
    let checked = host::run_component(&mut fresh, &generated.bytes, "", Some(&expected.judgment))?;
    if checked != expected {
        return Err(invalid("export returned a different checked certificate"));
    }
    Ok(json!({
        "bundle": bundle,
        "receipt": receipt(&checked)?,
        "component": {
            "cid": host::component_cid(&generated.bytes).to_string(),
            "base64": STANDARD.encode(&generated.bytes),
        },
        "ir": generated.program,
    }))
}
