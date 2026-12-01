//! Lean emitter: one module per library under `Silmaril/Logic/Institution/Hets/Lib/`, with
//!
//! * one `FinSig` per distinct signature and one `FinSig.Mor` per link morphism (arity
//!   conditions by `decide`);
//! * symbol helpers (`sim`, `mul`, …) and one `FOL.Sentence` per axiom (`FinSig.closed`, with
//!   the variable `0` bound innermost);
//! * the `Node` type, `finSig`, `axioms`, `globalDef`, `rank`, `wf` and `graph : DevGraph
//!   FOL.institution`;
//! * one `ThmLink` goal per `%implies` annotation and per view;
//! * one `StrSpec` per node (`spec`), for `models_eq_spec`.
//!
//! The golden outputs are `Silmaril/Logic/Institution/Hets/Lib/RelationsAndOrders.lean` and
//! `AlgebraI.lean`; `tests/emit.rs` compares against them. Proofs live in hand-written
//! `…Proofs.lean` modules, which the emitter never touches.

use covalence_lib_error::miette;
use miette::Result;
use rusqlite::Connection;

/// The Lean module emitted for a vendored file, e.g. `Basic/Algebra_I.casl` ↦
/// `Silmaril.Logic.Institution.Hets.Lib.AlgebraI`.
pub fn module_name(path: &str) -> String {
    let stem = path
        .rsplit('/')
        .next()
        .unwrap_or(path)
        .trim_end_matches(".casl");
    let camel: String = stem.split('_').collect();
    format!("Silmaril.Logic.Institution.Hets.Lib.{camel}")
}

/// Emit the Lean module of one vendored file from the database.
#[doc = "\n# Panics\nThis upstream skeleton path is not implemented."]
pub fn emit_module(_conn: &Connection, _path: &str) -> Result<String> {
    todo!("Lean emitter (docs/HetsImport.md)")
}
