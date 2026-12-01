//! Untrusted Covalence proof generation over a generic component IR.
//!
//! This crate knows which host operations reconstruct a certificate, but does
//! not check mathematical validity. A native or browser host must execute the
//! generated component through the kernel and check its full expected judgment.

use covalence_ir_wasm::{Call, Outcome, Program};
use covalence_lib_error::snafu::{self, ResultExt};
use serde::{Deserialize, Serialize};

pub const WIT: &str = include_str!("../../../../proofs/methane/wit/proof.wit");

#[derive(Debug, snafu::Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
pub enum Error {
    #[snafu(display("invalid proof bundle JSON: {source}"))]
    Json { source: serde_json::Error },
    #[snafu(display("could not generate proof component: {source}"))]
    Emit { source: covalence_ir_wasm::Error },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Block {
    pub cid: String,
    pub json: String,
    pub proof: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Bundle {
    pub root: String,
    pub blocks: Vec<Block>,
}

pub struct Generated {
    pub program: Program,
    pub bytes: Vec<u8>,
}

/// Lower the existing debug bundle to executable calls, without promoting it to a proof.
pub fn lower(bundle: &Bundle) -> Program {
    Program {
        wit: WIT.into(),
        world: "component".into(),
        import_module: "covalence:kernel/host@0.1.0".into(),
        imports: vec!["intern".into(), "infer".into()],
        export: "covalence:kernel/proof@0.1.0#run".into(),
        calls: bundle
            .blocks
            .iter()
            .map(|block| Call {
                function: if block.proof { "infer" } else { "intern" }.into(),
                input: block.json.clone(),
                expected: Some(block.cid.clone()),
            })
            .collect(),
        outcome: Outcome::Return {
            value: bundle.root.clone(),
        },
    }
}

pub fn generate(bundle: &Bundle) -> Result<Generated, Error> {
    let program = lower(bundle);
    let bytes = covalence_ir_wasm::emit(&program).context(EmitSnafu)?;
    Ok(Generated { program, bytes })
}

/// Shared entry point for native Python bindings and browser JavaScript.
pub fn generate_json(bundle_json: &str) -> Result<Generated, Error> {
    let bundle = serde_json::from_str(bundle_json).context(JsonSnafu)?;
    generate(&bundle)
}

#[cfg(target_arch = "wasm32")]
mod browser {
    use wasm_bindgen::prelude::*;

    /// Generate component bytes in this browser's Rust/Wasm module.
    #[wasm_bindgen]
    pub fn generate_component(bundle_json: &str) -> Result<Vec<u8>, JsValue> {
        super::generate_json(bundle_json)
            .map(|generated| generated.bytes)
            .map_err(|error| JsValue::from_str(&error.to_string()))
    }

    /// Inspect the same low-level IR consumed by the component emitter.
    #[wasm_bindgen]
    pub fn proof_ir(bundle_json: &str) -> Result<String, JsValue> {
        let bundle = serde_json::from_str(bundle_json)
            .map_err(|error: serde_json::Error| JsValue::from_str(&error.to_string()))?;
        serde_json::to_string(&super::lower(&bundle))
            .map_err(|error| JsValue::from_str(&error.to_string()))
    }
}
