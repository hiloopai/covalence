//! Canonical printer for the AST, used for the `item.casl` and `sentence.casl` columns and for
//! the round-trip test (`parse ∘ print ∘ parse = parse` on every vendored file).

use crate::ast::{Formula, Library, Spec};

/// Print a library in canonical CASL concrete syntax.
#[doc = "\n# Panics\nThis upstream skeleton path is not implemented."]
pub fn print_library(_lib: &Library) -> String {
    todo!("CASL printer (docs/HetsImport.md)")
}

/// Print a structured specification.
#[doc = "\n# Panics\nThis upstream skeleton path is not implemented."]
pub fn print_spec(_spec: &Spec) -> String {
    todo!("CASL printer (docs/HetsImport.md)")
}

/// Print a formula.
#[doc = "\n# Panics\nThis upstream skeleton path is not implemented."]
pub fn print_formula(_f: &Formula) -> String {
    todo!("CASL printer (docs/HetsImport.md)")
}
