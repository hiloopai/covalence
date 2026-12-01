//! The CLIF abstract syntax shared by the parser, the printer, the database and the emitters.
//!
//! This is the *surface* syntax of CLIF as COLORE uses it (n-ary `and`/`or`, multi-name
//! binders, restricted quantification, comments attached to sentences). The Lean deep embedding
//! (`Silmaril.Logic.CommonLogic.Syntax`) is the *abstract* syntax; the deep emitter folds the
//! surface forms into it (docs/CommonLogic.md, "Deep translation").
//!
//! This file is frozen for the parallel lanes: change it only in coordination, since the
//! parser (lane b) and the emitters (lane c) both depend on it.

use serde::{Deserialize, Serialize};

/// A byte range in the source file, with the 1-based line of its start.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub start: usize,
    pub end: usize,
    pub line: u32,
}

/// One parsed `.clif` file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Document {
    /// Path relative to the COLORE checkout root, e.g. `ontologies/between/sholander.clif`.
    pub path: String,
    /// SHA-256 of the file bytes, lowercase hex.
    pub sha256: String,
    /// The header comment (licence and contributors), if any, verbatim.
    pub header: Option<String>,
    /// Top-level texts. Almost always exactly one `cl-text`; see `Diagnostic`.
    pub texts: Vec<Text>,
    /// Recoveries and warnings from tolerant parsing.
    pub diagnostics: Vec<Diagnostic>,
}

/// `(cl-text name items…)`, or an anonymous text (items outside any `cl-text`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Text {
    /// The text's name, normally its IRI (`http://colore.oor.net/<family>/<module>.clif`).
    pub name: Option<String>,
    pub items: Vec<Item>,
    pub span: Span,
}

/// Which keyword introduced a module.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModuleKeyword {
    /// ISO `cl-module`.
    ClModule,
    /// COLORE's `cl-domain`, read as `cl-module`.
    ClDomain,
}

/// A text item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Item {
    Sentence(Sentence),
    /// `(cl-imports iri)`.
    Imports {
        iri: String,
        span: Span,
    },
    /// `(cl-comment 'text')` standing alone.
    Comment {
        text: String,
        span: Span,
    },
    /// `(cl-module name (cl-excludes names…) items…)`.
    Module {
        keyword: ModuleKeyword,
        name: String,
        excludes: Vec<String>,
        items: Vec<Item>,
        span: Span,
    },
    /// `(cl:outdiscourse names…)`.
    OutDiscourse {
        names: Vec<String>,
        span: Span,
    },
    /// A `cl-text` nested in a text (SUMO does this).
    Text(Text),
}

/// A quantifier binding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Binding {
    /// A name `x`.
    Name(String),
    /// A sequence marker `...s` (the string includes the leading `...`).
    SeqMarker(String),
    /// Restricted quantification `(x T)`: `x` ranges over the extension of `T`.
    Restricted { name: String, sort: Term },
}

/// CLIF sentences.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Sentence {
    /// `(t s…)`.
    Atom {
        head: Term,
        args: Vec<Arg>,
        span: Span,
    },
    /// `(= t u)`.
    Eq { lhs: Term, rhs: Term, span: Span },
    /// `(and φ…)`, n-ary.
    And {
        conjuncts: Vec<Sentence>,
        span: Span,
    },
    /// `(or φ…)`, n-ary.
    Or {
        disjuncts: Vec<Sentence>,
        span: Span,
    },
    /// `(not φ)`.
    Not { body: Box<Sentence>, span: Span },
    /// `(if φ ψ)`.
    If {
        antecedent: Box<Sentence>,
        consequent: Box<Sentence>,
        span: Span,
    },
    /// `(iff φ ψ)`.
    Iff {
        lhs: Box<Sentence>,
        rhs: Box<Sentence>,
        span: Span,
    },
    /// `(forall (bindings…) φ)`.
    Forall {
        bindings: Vec<Binding>,
        body: Box<Sentence>,
        span: Span,
    },
    /// `(exists (bindings…) φ)`.
    Exists {
        bindings: Vec<Binding>,
        body: Box<Sentence>,
        span: Span,
    },
    /// `(cl-comment 'text' φ)`: a comment attached to a sentence.
    Commented {
        comment: String,
        body: Box<Sentence>,
        span: Span,
    },
}

/// CLIF terms.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Term {
    /// A name (symbol).
    Name(String),
    /// A quoted string `'…'` or `"…"` used as a name.
    Quoted(String),
    /// A numeral, kept as written.
    Numeral(String),
    /// `(f s…)`.
    App { head: Box<Term>, args: Vec<Arg> },
}

/// An element of an argument sequence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Arg {
    Term(Term),
    /// A sequence marker `...s` (including the leading `...`; bare `...` is allowed).
    SeqMarker(String),
}

/// How the parser recovered from, or flagged, a deviation from ISO CLIF.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiagnosticKind {
    /// A `cl-text` closed early; the items after it were attached to it.
    ItemsAfterText,
    /// Unbalanced parentheses at end of file.
    UnbalancedParens,
    /// A misspelt keyword such as `cl-commennt`, read as the intended one.
    MisspeltKeyword { found: String, read_as: String },
    /// A sequence marker that is never bound by a quantifier (COLORE uses bare `...` informally).
    FreeSeqMarker { marker: String },
    /// Typographic quotes (`‘…’`) used for a quoted string.
    TypographicQuotes,
    /// Anything else.
    Other(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub kind: DiagnosticKind,
    pub span: Span,
}

/// The prefix of the `DiagnosticKind::Other` detail of an item the parser dropped (a malformed
/// top-level or module list: wrong arity of `not`/`if`/`iff`/`=`, a missing binding list). The whole item is missing from the AST, so every translation of the file is partial.
pub const DROPPED_ITEM: &str = "dropped malformed item: ";

/// The prefix of the `DiagnosticKind::Other` detail of a bare token the parser ignored at item
/// level (prose, a backtick, an unparenthesized `cl-comment`). CLIF sentences are parenthesized,
/// so no sentence is lost and the translation stays complete.
pub const STRAY_TOKEN: &str = "ignored stray token at item level: ";

/// An item the parser dropped: the line where it starts and the diagnostic detail (defect and
/// source excerpt).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DroppedItem {
    pub line: u32,
    pub detail: String,
}

impl Document {
    /// The items the parser dropped, in source order (see `DROPPED_ITEM`).
    pub fn dropped_items(&self) -> Vec<DroppedItem> {
        let mut out: Vec<DroppedItem> = self
            .diagnostics
            .iter()
            .filter_map(|d| match &d.kind {
                DiagnosticKind::Other(s) => s.strip_prefix(DROPPED_ITEM).map(|rest| DroppedItem {
                    line: d.span.line,
                    detail: rest.to_string(),
                }),
                _ => None,
            })
            .collect();
        out.sort_by_key(|d| d.line);
        out
    }

    /// The `cl-imports` IRIs of the file's texts, in order, including those inside modules.
    pub fn imports(&self) -> Vec<&str> {
        fn walk<'a>(items: &'a [Item], out: &mut Vec<&'a str>) {
            for item in items {
                match item {
                    Item::Imports { iri, .. } => out.push(iri),
                    Item::Module { items, .. } => walk(items, out),
                    Item::Text(t) => walk(&t.items, out),
                    _ => {}
                }
            }
        }
        let mut out = Vec::new();
        for t in &self.texts {
            walk(&t.items, &mut out);
        }
        out
    }
}
