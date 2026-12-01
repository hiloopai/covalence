//! Explicit offline identity regeneration; never used by production.
use covalence_cas_memory::MemoryCas;
use covalence_kernel::{Error, KernelSession, Value};
use covalence_math_hol::totalized::{examples, run_totalized_library};
use serde_json::json;
use std::sync::Arc;

fn cid(value: &serde_json::Value) -> String {
    Value::from_json(&covalence_math_hol::canonical_syntax(value).to_string())
        .unwrap()
        .cid()
        .unwrap()
        .to_string()
}

fn main() -> Result<(), Error> {
    if std::env::args().any(|arg| arg == "--terms") {
        for example in examples() {
            for (role, term) in [
                ("ABS_TERM", example.abs()),
                ("REP_TERM", example.rep()),
                ("PREDICATE", example.totalized_predicate()),
                ("WITNESS", example.witness()),
            ] {
                println!("{} {role} {}", example.name, cid(&term));
            }
        }
        return Ok(());
    }
    if std::env::args().any(|arg| arg == "--declarations") {
        for example in examples() {
            let actual = cid(&example.descriptor());
            println!("{} DEF {actual}", example.name);
            for (role, declaration) in [
                ("ABS", example.abs_declaration()),
                ("REP", example.rep_declaration()),
            ] {
                let corrected: serde_json::Value = serde_json::from_str(
                    &declaration
                        .to_string()
                        .replace(example.descriptor_cid(), &actual),
                )
                .unwrap();
                println!("{} {role} {}", example.name, cid(&corrected));
            }
        }
        return Ok(());
    }
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let results = run_totalized_library(|certificate| {
        session
            .submit_json(certificate)
            .map(|receipt| receipt.proof.to_string())
    })?;
    let mut entries = serde_json::Map::new();
    for result in results {
        let receipt = session.replay(&result.proof.parse().unwrap())?;
        entries.insert(
            result.name,
            json!({"proof":{"$link":result.proof},
            "judgment":{"$link":receipt.judgment.cid().unwrap().to_string()}}),
        );
    }
    let index = json!({"$type":"vc.cov.proofs#index","entries":entries});
    if std::env::args().any(|arg| arg == "--index-cid") {
        println!("{}", cid(&index));
    } else {
        println!("{}", serde_json::to_string_pretty(&index).unwrap());
    }
    Ok(())
}
