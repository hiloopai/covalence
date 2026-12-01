//! Native, checked-certificate counterpart of hol.wasm's `typedefs` mode.
use std::sync::Arc;

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{Error, KernelSession};
use covalence_math_hol::typedef::{examples, run_typedef_library};

fn main() -> Result<(), Error> {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let results = run_typedef_library(|certificate| {
        session
            .submit_json(certificate)
            .map(|receipt| receipt.proof.to_string())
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
