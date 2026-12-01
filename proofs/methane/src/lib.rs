wit_bindgen::generate!({ world: "component" });

use covalence_math_nat::{Nat, NatDefinitions, literal};
use exports::covalence::kernel::proof::Guest;

#[derive(serde::Deserialize)]
struct Block {
    cid: String,
    json: String,
    proof: bool,
}

#[derive(serde::Deserialize)]
struct Bundle {
    root: String,
    blocks: Vec<Block>,
}

struct Proof;

/// Shared userspace proof procedures drive exactly the same host API as native
/// Rust callers. Their JSON syntax acquires authority only after host inference.
fn prove_nat(mode: &str) -> Result<String, String> {
    let definitions = NatDefinitions::install(covalence::kernel::host::define).map_err(|error| error.to_string())?;
    match mode {
        "nat-add" => {
            let term = definitions.add(&literal(&Nat::from(3_u8)), &literal(&Nat::from(4_u8)));
            covalence::kernel::host::infer(
                &serde_json::json!({"$type":"vc.cov.proof#natReduce","term":term}).to_string(),
            )
        }
        "nat-add-zero" => definitions.prove_add_zero(covalence::kernel::host::infer),
        "nat-mul-zero" => definitions.prove_mul_zero(covalence::kernel::host::infer),
        "nat-pow-zero" => definitions.prove_pow_zero(covalence::kernel::host::infer),
        _ => Err(format!("unknown natural-number proof: {mode}")),
    }
}

impl Guest for Proof {
    fn run(args: String) -> Result<String, String> {
        if args == "trap" {
            panic!("requested prototype trap");
        }
        // Test deliberately untrusted return values at the host boundary.
        if let Some(cid) = args.strip_prefix("return:") {
            return Ok(cid.to_owned());
        }
        if matches!(
            args.as_str(),
            "nat-add" | "nat-add-zero" | "nat-mul-zero" | "nat-pow-zero"
        ) {
            return prove_nat(&args);
        }
        let bundle: Bundle = serde_json::from_str(include_str!("../bundle.json"))
            .map_err(|error| error.to_string())?;
        for block in bundle.blocks {
            let actual = if block.proof {
                covalence::kernel::host::infer(&block.json)?
            } else {
                covalence::kernel::host::intern(&block.json)?
            };
            if actual != block.cid {
                return Err(format!("embedded block CID mismatch: {}", block.cid));
            }
        }
        Ok(bundle.root)
    }
}

export!(Proof);
