//! Native checked example with no caller proof or emptiness decision field.
use covalence_cas_memory::MemoryCas;
use covalence_kernel::{Error, KernelSession};
use covalence_math_hol::totalized::{examples, run_totalized_library};
use std::sync::Arc;

fn main() -> Result<(), Error> {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let example = examples().remove(0);
    let request = serde_json::json!({"$type":"vc.cov.request#totalSubtype","name":"NativeEmpty","predicate":example.predicate});
    println!("request {request}");
    let result = session.total_subtype_json(&request.to_string())?;
    println!(
        "native definition {}\n{}",
        result.definition.cid,
        result.definition.predicate.value().to_json().unwrap()
    );
    let results = run_totalized_library(|certificate| {
        session
            .submit_json(certificate)
            .map(|r| r.proof.to_string())
    })?;
    for example in examples() {
        println!(
            "{} {}\n{}",
            example.name,
            example.descriptor_cid(),
            example.descriptor()
        );
    }
    for result in results {
        let receipt = session.replay(&result.proof.parse().unwrap())?;
        println!(
            "{}: proof={} judgment={}\n{}",
            result.name,
            receipt.proof,
            receipt.judgment.cid().unwrap(),
            receipt.judgment.to_json().unwrap()
        );
    }
    Ok(())
}
