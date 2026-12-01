//! Recursive-descent parser for the imported CASL fragment: libraries, `from … get`, spec and
//! view definitions, structured specifications (`then`, `and`, `with`, `hide`, `local … within`,
//! `free`, `{ … }`, named references with fitting arguments) and basic items (`sorts`, `ops` with
//! attributes, `preds`, `forall … .` axioms with labels). Terms and atoms are left as mixfix
//! token sequences (`ast::Term::Mixfix`) for `analysis::resolve_mixfix`.
//!
//! Grammar: CASL Reference Manual, Part II §3.1 (printed pages 89–92, PDF pages 103–106).

use crate::ast::Library;
use crate::lexer::Token;
use covalence_lib_error::miette;

/// Parse a library from its tokens.
#[doc = "\n# Panics\nThis upstream skeleton path is not implemented."]
pub fn parse_library(_tokens: &[Token]) -> miette::Result<Library> {
    todo!("CASL parser (docs/HetsImport.md)")
}

/// Lex and parse a CASL text.
pub fn parse(src: &str) -> miette::Result<Library> {
    let tokens = crate::lexer::lex(src)?;
    parse_library(&tokens)
}
