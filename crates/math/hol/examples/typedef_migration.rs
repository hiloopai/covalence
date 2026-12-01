//! Native checked migration from a legacy defined predicate to an explicit scheme.
#[path = "support/typedef_migration.rs"]
mod migration;

use covalence_cas_memory::MemoryCas;
use covalence_kernel::{Error, KernelSession, Value};
use std::sync::Arc;

fn main() -> Result<(), Error> {
    let mut session = KernelSession::new(Arc::new(MemoryCas::default()));
    let result = migration::prove(&mut session)?;
    println!(
        "legacy predicate: {}\nexplicit scheme: {}\nnew typedef: {}\nchecked legacy witness: {}",
        result.legacy, result.scheme, result.descriptor, result.legacy_nonempty
    );
    let descriptor = Value::decode(&session.block(&result.descriptor)?)?;
    println!("{}", descriptor.to_json()?);
    for (name, proof) in [
        ("abs_rep", result.laws.abs_rep),
        ("rep_abs", result.laws.rep_abs),
        ("nat_abs_rep", result.nat_laws.abs_rep),
        ("nat_rep_abs", result.nat_laws.rep_abs),
    ] {
        let receipt = session.replay(&proof.parse().unwrap())?;
        println!(
            "{name}: proof={} judgment={}\n{}",
            receipt.proof,
            receipt.judgment.cid()?,
            receipt.judgment.to_json()?
        );
    }
    Ok(())
}
