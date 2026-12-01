#![doc = include_str!("../README.md")]
#![deny(missing_docs)]
/// Source and elaborated-environment project health reports.
pub mod audit;
/// Source-level proof policy findings; not a kernel checker.
pub mod gate;
/// Compatibility replay ledger bound to Lake traces and policy pins.
pub mod replay_cache;
/// Locked elaborated statement and axiom manifests.
pub mod spec;
mod pins {
    use sha2::{Digest, Sha256};
    pub fn sha256(bytes: &[u8]) -> String {
        data_encoding::HEXLOWER.encode(&Sha256::digest(bytes))
    }
}
fn run(mut command: std::process::Command) -> covalence_lib_error::miette::Result<()> {
    use covalence_lib_error::miette::{IntoDiagnostic, bail};
    let status = command.status().into_diagnostic()?;
    if !status.success() {
        bail!("project command failed: {status}");
    }
    Ok(())
}
