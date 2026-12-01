//! Untrusted HOL proof procedures shared with native execution.
wit_bindgen::generate!({ world: "component" });
use exports::covalence::kernel::proof::{Guest, NamedProof};
struct Proof;
impl Guest for Proof {
    fn run(args: String) -> Result<String, String> {
        if let Some(cid) = args.strip_prefix("return:") {
            return Ok(cid.into());
        }
        if !args.is_empty() && args != "identity" {
            return Err(
                "single-proof HOL export accepts identity; use run-many for other modes".into(),
            );
        }
        // Preserve the single-proof runner's smaller execution budget. Prove
        // this same library entry directly, without deriving every other result.
        let mut infer = covalence::kernel::host::infer;
        covalence_math_hol::Hol::new(&mut infer).identity(&covalence_math_hol::variable(
            "p",
            &covalence_math_hol::bool_type(),
        ))
    }
    fn run_many(args: String) -> Result<Vec<NamedProof>, String> {
        // Host tests exercise malicious multi-result sets through the real ABI.
        if let Some(cid) = args.strip_prefix("return:") {
            return Ok(vec![NamedProof {
                name: "forged".into(),
                proof: cid.into(),
            }]);
        }
        let mut proofs = match args.as_str() {
            "typedefs" => {
                covalence_math_hol::typedef::run_typedef_library(covalence::kernel::host::infer)?
            }
            "totalized" => covalence_math_hol::totalized::run_totalized_library(
                covalence::kernel::host::infer,
            )?,
            "lists" => covalence_math_list::run_library(covalence::kernel::host::infer)?,
            "propositional" => {
                covalence_math_hol::prove_propositional(covalence::kernel::host::infer)?
            }
            "" | "hol" | "duplicate" | "malformed" => {
                covalence_math_hol::run_library(covalence::kernel::host::infer)?
            }
            value if value.starts_with("append:") => {
                covalence_math_hol::run_library(covalence::kernel::host::infer)?
            }
            _ => return Err("unsupported proof-library mode".into()),
        }
        .into_iter()
        .map(|entry| NamedProof {
            name: entry.name,
            proof: entry.proof,
        })
        .collect::<Vec<_>>();
        if args == "duplicate" {
            proofs.push(NamedProof {
                name: proofs[0].name.clone(),
                proof: proofs[0].proof.clone(),
            });
        }
        if args == "malformed" {
            proofs[0].proof = "invalid CID".into();
        }
        if let Some(cid) = args.strip_prefix("append:") {
            proofs.push(NamedProof {
                name: "forged".into(),
                proof: cid.into(),
            });
        }
        Ok(proofs)
    }
}
export!(Proof);
