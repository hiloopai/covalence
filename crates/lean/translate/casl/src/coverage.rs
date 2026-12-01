//! Coverage of CASL constructs by the importer (mirrored in docs/HetsImport.md).

/// Support status of a construct.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Parsed, analysed and emitted to Lean.
    Emitted,
    /// Parsed and stored in SQLite; not emitted (the item is marked unsupported).
    Parsed,
    /// Not parsed yet.
    Planned,
}

/// `(construct, status, Lean target or reason)`.
pub const COVERAGE: &[(&str, Status, &str)] = &[
    ("sorts s₁, …, sₙ", Status::Emitted, "FinSig.nSorts"),
    (
        "ops f : s₁ × ⋯ × sₙ → s (total)",
        Status::Emitted,
        "FinSig.ops",
    ),
    (
        "op attributes assoc, comm, idem, unit",
        Status::Emitted,
        "expanded to axioms",
    ),
    ("preds p : s₁ × ⋯ × sₙ", Status::Emitted, "FinSig.preds"),
    ("forall … • φ, %(label)%", Status::Emitted, "FinSig.closed"),
    (
        "connectives ∧ ∨ ⇒ if ⇔ ¬ true false",
        Status::Emitted,
        "FOL.Formula, FinSig.imp/or/iff/ff",
    ),
    (
        "quantifiers ∀ ∃",
        Status::Emitted,
        "FOL.Formula.all, FinSig.ex",
    ),
    ("∃!", Status::Planned, "derived form, to add to FinSig"),
    ("strong equation t = u", Status::Emitted, "FOL.Formula.eq"),
    (
        "mixfix, %prec, %left_assoc",
        Status::Emitted,
        "resolved in analysis.rs",
    ),
    (
        "SP then SP'",
        Status::Emitted,
        "global definition link (inclusion)",
    ),
    (
        "SP and SP'",
        Status::Emitted,
        "union node, two global definition links",
    ),
    ("SP with σ", Status::Emitted, "renaming node, FinSig.Mor"),
    ("then %implies", Status::Emitted, "global theorem link goal"),
    (
        "view V : SP₁ to SP₂ = σ",
        Status::Emitted,
        "global theorem link goal",
    ),
    (
        "from L get …",
        Status::Parsed,
        "cross-library references not resolved yet",
    ),
    (
        "then %cons / %def / %mono",
        Status::Parsed,
        "conservativity goals (DevGraph ThmLink.cons)",
    ),
    (
        "SP hide symbols",
        Status::Parsed,
        "hiding links (DevGraph.hidingDef)",
    ),
    ("local SP within SP'", Status::Parsed, "derived from hide"),
    (
        "generic specs [SP] given SP'",
        Status::Parsed,
        "instantiation not implemented",
    ),
    (
        "free { SP }, free type",
        Status::Parsed,
        "free links (Hets/Free.lean)",
    ),
    (
        "partial ops, definedness",
        Status::Planned,
        "needs the partial FOL institution",
    ),
    (
        "subsorts s < s', s = { x : s' • φ }",
        Status::Planned,
        "needs subsorted CASL",
    ),
    (
        "sort generation constraints",
        Status::Planned,
        "needs CASL constraints in Lean",
    ),
    (
        "logic L, heterogeneous translations",
        Status::Planned,
        "LGSpec over the Hets logic graph",
    ),
];
