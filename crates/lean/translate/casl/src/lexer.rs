//! CASL lexical syntax (CASL Reference Manual, Part II §4 and §5; `papers/model-theory/
//! cofi-2004-casl-reference-manual.pdf`, printed pages 97–112, PDF pages 111–126):
//! words, signs (`*`, `->`, `|->`, `=>`, `<=>`, `/\`, `\/`, …), dot words, annotations
//! (`%(label)%`, `%implies`, `%prec {…} < {…}`, `%[ … ]%`, `%% comment`), and the place `__`.

use covalence_lib_error::miette;
use serde::{Deserialize, Serialize};

/// A token with its source position (1-based line and column).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Token {
    #[doc = "The declaration or dependency kind."]
    pub kind: TokenKind,
    #[doc = "Interned name strings in index order."]
    pub text: String,
    #[doc = "The line recorded for this value."]
    pub line: u32,
    #[doc = "The col recorded for this value."]
    pub col: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[doc = "The token kind representation."]
pub enum TokenKind {
    /// A word, possibly with places: `Elem`, `__*__`, `inv`, `isUnit`.
    Word,
    /// A sequence of sign characters: `*`, `->`, `|->`, `=>`, `~`, `<=`.
    Sign,
    /// A digit sequence.
    Number,
    /// A reserved word (`spec`, `then`, `and`, `with`, `hide`, `view`, `forall`, …).
    Keyword,
    /// `.` or `•` before a formula.
    Bullet,
    /// `(`, `)`, `[`, `]`, `{`, `}`, `,`, `;`, `:`.
    Punct,
    /// `%(label)%`.
    Label,
    /// `%implies`, `%cons`, `%def`, `%mono`, `%implied`.
    SemAnno,
    /// Any other annotation or comment (`%prec …`, `%% …`, `%{ … }%`).
    Annotation,
}

/// The reserved words of CASL used by the imported fragment.
pub const KEYWORDS: &[&str] = &[
    "and",
    "arch",
    "as",
    "axiom",
    "axioms",
    "closed",
    "def",
    "else",
    "end",
    "exists",
    "false",
    "fit",
    "forall",
    "free",
    "from",
    "generated",
    "get",
    "given",
    "hide",
    "if",
    "in",
    "lambda",
    "library",
    "local",
    "not",
    "op",
    "ops",
    "pred",
    "preds",
    "result",
    "reveal",
    "sort",
    "sorts",
    "spec",
    "then",
    "to",
    "true",
    "type",
    "types",
    "unit",
    "units",
    "var",
    "vars",
    "version",
    "view",
    "when",
    "with",
    "within",
    "assoc",
    "comm",
    "idem",
];

/// Tokenize a CASL text.
#[doc = "\n# Panics\nThis upstream skeleton path is not implemented."]
pub fn lex(_src: &str) -> miette::Result<Vec<Token>> {
    todo!("CASL lexer (docs/HetsImport.md)")
}
