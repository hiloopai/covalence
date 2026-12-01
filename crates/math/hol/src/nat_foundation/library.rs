//! The named Nat library shares one checked dependency stream in native/WASM.
//! Human names and output addresses are claims until the host replays them.

use super::{arithmetic, cases, iter, proof::Writer, recursion};
use crate::{Hol, NamedProof};
use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn};
use serde_json::Value;

/// Pinned identities for a named full sequent and one replayable certificate.
/// Neither address nor this userspace name grants theorem authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TheoremIdentity {
    pub name: &'static str,
    pub judgment: Cid<Bdasl>,
    pub proof: Cid<Bdasl>,
}

const fn pinned(digest: &[u8; 32]) -> Cid<Bdasl> {
    Cid::from_digest(Codec::Drisl, HashFn::Blake3, *digest)
}

include!("library_cids.rs");

/// Find the immutable identity pair for a standard userspace theorem name.
pub fn theorem_identity(name: &str) -> Option<&'static TheoremIdentity> {
    THEOREM_CIDS.iter().find(|entry| entry.name == name)
}

#[cfg(test)]
#[test]
fn all_named_identities_match_the_canonical_manifest() {
    let manifest: Value = serde_json::from_str(include_str!("../../nat-theorems.json")).unwrap();
    let value = covalence_lib_dasl::Value::from_json(&manifest.to_string()).unwrap();
    assert_eq!(value.cid().unwrap(), THEOREM_INDEX_CID);
    let entries = manifest["entries"].as_object().unwrap();
    assert_eq!(entries.len(), THEOREM_CIDS.len());
    assert_eq!(expected_theorems().len(), THEOREM_CIDS.len());
    for entry in THEOREM_CIDS {
        assert_eq!(
            entries[entry.name]["judgment"]["$link"],
            entry.judgment.to_string()
        );
        assert_eq!(
            entries[entry.name]["proof"]["$link"],
            entry.proof.to_string()
        );
        assert!(
            expected_theorems()
                .iter()
                .any(|(name, _)| name == entry.name)
        );
    }
}

/// Exact full statements in the stable writer order.
pub fn expected_theorems() -> Vec<(String, Value)> {
    super::expected_theorems()
        .into_iter()
        .chain(cases::expected_theorems())
        .chain(recursion::expected_theorems())
        .chain(iter::expected_theorems())
        .chain(arithmetic::expected_theorems())
        .collect()
}

/// Explicit canonical declarations needed in addition to certificate blocks.
/// Importing these authenticated Values grants no theorem authority.
pub fn syntax_values() -> Vec<(Cid<Bdasl>, Value)> {
    super::syntax_values()
        .into_iter()
        .chain(recursion::definition_values())
        .chain(iter::definition_values())
        .chain(arithmetic::definition_values())
        .collect()
}

/// Derive Ind Nat, generic recursion/iteration and arithmetic in one stream.
/// The sole nonconservative dependency is the exact sealed infinity fact.
pub fn run_nat_library<E>(
    mut infer: impl FnMut(&str) -> Result<String, E>,
) -> Result<Vec<NamedProof>, E> {
    let mut hol = Hol::new(&mut infer);
    let mut w = Writer { hol: &mut hol };
    let base = super::foundation(&mut w)?;
    let (injectivity, distinct) = super::constructors(&mut w, &base)?;
    let induction = super::induction(&mut w, &base)?;
    let cases = cases::derive_cases(&mut w, &induction)?;
    let rec = recursion::derive_recursion(&mut w, &induction, &injectivity, &distinct)?;
    let iterator = iter::derive_iterator(&mut w, &rec, &induction)?;
    let arithmetic = arithmetic::derive_arithmetic(&mut w, &induction, &rec, &iterator)?;
    let foundation = [
        base.injectivity,
        base.omission,
        base.zero_member,
        base.closure,
        base.least,
        base.abs_rep,
        base.rep_abs,
        base.membership,
        base.zero_def,
        base.succ_def,
        injectivity,
        distinct,
        induction,
    ];
    let proofs = foundation
        .into_iter()
        .chain([cases])
        .chain(rec.ordered())
        .chain(iterator.ordered())
        .chain(arithmetic)
        .collect::<Vec<_>>();
    let statements = expected_theorems();
    assert_eq!(proofs.len(), statements.len(), "fixed named library schema");
    Ok(proofs
        .into_iter()
        .zip(statements)
        .map(|(proof, (name, _))| NamedProof {
            name,
            proof: proof.cid,
        })
        .collect())
}
