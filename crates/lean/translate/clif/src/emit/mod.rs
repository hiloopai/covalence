//! Lean emitters (lane c).
//!
//! * `deep`: a Lean term of `Silmaril.Logic.CommonLogic.Text String false` (or `true` when the
//!   module uses sequence markers) per CLIF module, under
//!   `Silmaril/Ontology/Colore/Generated/Deep/<Family>/<Module>.lean`;
//! * `shallow`: a Lean `structure` per CLIF module over a domain type, with one field per symbol
//!   and one `Prop` field per axiom, under `Silmaril/Ontology/Colore/Generated/Shallow/<Family>/<Module>.lean`.
//!
//! Both read the database only (`db::load_document`), never the raw files. Layout, name
//! mangling, arity inference and sequence markers: docs/CommonLogic.md.

pub mod correspond;
pub mod deep;
pub mod header;
pub mod mangle;
pub mod shallow;
pub mod symbols;

use serde::Serialize;

/// Where a generated module comes from: the licence header and the provenance comment.
#[derive(Clone, Debug, Serialize)]
pub struct Provenance {
    /// Path relative to the COLORE root.
    pub path: String,
    /// SHA-256 of the source file.
    pub sha256: String,
    /// The pinned COLORE commit.
    pub commit: String,
    /// Copyright line and contributors, from the source header.
    pub attribution: crate::licence::Attribution,
    /// Items of the source the parser dropped as malformed (`ast::Document::dropped_items`):
    /// the translation lacks them, so the module is *partial*.
    pub dropped: Vec<crate::ast::DroppedItem>,
    /// Files in the import closure (excluding this one) with dropped items: the imported
    /// theories are partial too.
    pub partial_imports: Vec<String>,
}

/// A generated Lean module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeanFile {
    /// Module name, e.g. `Silmaril.Ontology.Colore.Generated.Shallow.Between.Sholander`.
    pub module: String,
    /// Path relative to the repository root.
    pub path: String,
    /// The file contents.
    pub contents: String,
}

/// Why a module could not be emitted (recorded as `emission.status = 'unsupported'`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum Unsupported {
    /// A bound name used at the head of an atom or function term (higher-order use).
    VariableHead { name: String },
    /// A function term used at the head of an atom or function term.
    ComplexHead,
    /// A name used both as a term and at a head (not segregated); the deep emitter still works.
    MixedKinds { name: String },
    /// A sequence marker in a position the shallow emitter cannot express.
    SequenceMarker { marker: String },
    /// An import that does not resolve to a vendored file.
    UnresolvedImport { iri: String },
    /// Anything else.
    Other(String),
}
