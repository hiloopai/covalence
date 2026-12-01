//! Abstract syntax of the imported CASL fragment (CASL Reference Manual, Part II §2, printed
//! pages 75–86, PDF pages 89–100; concrete syntax Part II §3, printed pages 87–96, PDF pages
//! 101–110; `papers/model-theory/cofi-2004-casl-reference-manual.pdf`).
//!
//! Terms are parsed as mixfix token sequences (`Term::Mixfix`) and resolved against the
//! declared operation and predicate names (with `%prec`/`%left_assoc` annotations) in
//! `analysis.rs`, as in Hets' mixfix analysis.

use serde::{Deserialize, Serialize};

/// A library: `library L version v` followed by items.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Library {
    #[doc = "The Lean name."]
    pub name: String,
    #[doc = "The version recorded for this value."]
    pub version: Option<String>,
    /// Library-level annotations (`%prec`, `%left_assoc`, `%display`, `%authors`, …).
    pub annotations: Vec<Annotation>,
    #[doc = "The items recorded for this value."]
    pub items: Vec<LibItem>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[doc = "The lib item representation."]
pub enum LibItem {
    /// `from L get N₁, N₂ ↦ M, …`.
    Download {
        #[doc = "The library recorded for this value."]
        library: String,
        #[doc = "The interned declaration and referenced names."]
        names: Vec<(String, Option<String>)>,
    },
    #[doc = "The spec case."]
    Spec(SpecDefn),
    #[doc = "The view case."]
    View(ViewDefn),
}

/// `spec N [params] given imports = SP end`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecDefn {
    #[doc = "The Lean name."]
    pub name: String,
    #[doc = "The params recorded for this value."]
    pub params: Vec<Spec>,
    #[doc = "The given recorded for this value."]
    pub given: Vec<Spec>,
    /// `%def`, `%mono`, … on the whole body.
    pub annotation: Option<SemAnno>,
    #[doc = "The body recorded for this value."]
    pub body: Spec,
}

/// `view V [params] given imports : SP₁ to SP₂ = σ end`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewDefn {
    #[doc = "The Lean name."]
    pub name: String,
    #[doc = "The params recorded for this value."]
    pub params: Vec<Spec>,
    #[doc = "The given recorded for this value."]
    pub given: Vec<Spec>,
    #[doc = "The underlying error."]
    pub source: Spec,
    #[doc = "The target recorded for this value."]
    pub target: Spec,
    #[doc = "The map recorded for this value."]
    pub map: Vec<SymbMap>,
}

/// Semantic annotations on extensions and views (Part II §5.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SemAnno {
    #[doc = "The implies case."]
    Implies,
    #[doc = "The cons case."]
    Cons,
    #[doc = "A definition declaration."]
    Def,
    #[doc = "The mono case."]
    Mono,
}

/// Structured specifications (Part II §4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Spec {
    #[doc = "The basic case."]
    Basic(Vec<BasicItem>),
    /// A reference to a named spec with fitting arguments (`ExtMonoid [Monoid]`,
    /// `ExtAbelianGroup [view AbelianGroup_in_Ring_add]`).
    Named {
        #[doc = "The Lean name."]
        name: String,
        #[doc = "The args recorded for this value."]
        args: Vec<FitArg>,
    },
    /// `SP₁ then [%anno] SP₂ then …`.
    Extension(Vec<(Spec, Option<SemAnno>)>),
    /// `SP₁ and SP₂ and …`.
    Union(Vec<Spec>),
    /// `SP with σ`.
    Rename(Box<Spec>, Vec<SymbMap>),
    /// `SP hide symbols`.
    Hide(Box<Spec>, Vec<Symb>),
    /// `local SP₁ within SP₂`.
    Local(Box<Spec>, Box<Spec>),
    /// `free { SP }`.
    Free(Box<Spec>),
    /// `{ SP }`.
    Group(Box<Spec>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[doc = "The fit arg representation."]
pub enum FitArg {
    #[doc = "The spec case."]
    Spec(Spec, Vec<SymbMap>),
    #[doc = "The view case."]
    View(String),
}

/// A symbol, optionally qualified by its kind and profile (`ops __*__ : Elem * Elem -> Elem`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Symb {
    #[doc = "The declaration or dependency kind."]
    pub kind: Option<SymbKind>,
    #[doc = "The Lean name."]
    pub name: String,
    #[doc = "The profile recorded for this value."]
    pub profile: Option<Profile>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[doc = "The symb kind representation."]
pub enum SymbKind {
    #[doc = "The sort case."]
    Sort,
    #[doc = "The op case."]
    Op,
    #[doc = "The pred case."]
    Pred,
}

/// `s₁ ↦ s₂` (or `s` alone, meaning `s ↦ s`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbMap {
    #[doc = "The from recorded for this value."]
    pub from: Symb,
    #[doc = "The to recorded for this value."]
    pub to: Option<Symb>,
}

/// `s₁ * … * sₙ -> s` (operations) or `s₁ * … * sₙ` (predicates).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    #[doc = "The args recorded for this value."]
    pub args: Vec<String>,
    #[doc = "The result recorded for this value."]
    pub result: Option<String>,
    #[doc = "The partial recorded for this value."]
    pub partial: bool,
}

/// Basic items (Part II §2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BasicItem {
    /// `sorts s₁, s₂; s = { x : s' . φ }` (subsort definitions are recorded, unsupported).
    Sorts(Vec<SortItem>),
    #[doc = "The ops case."]
    Ops(Vec<OpItem>),
    #[doc = "The preds case."]
    Preds(Vec<PredItem>),
    /// `free type s ::= c₁(…) | …` (unsupported in the first fragment).
    FreeTypes(Vec<String>),
    /// `forall x, y : s; … . φ₁ . φ₂ …` or bare `. φ`.
    Axioms {
        #[doc = "The vars recorded for this value."]
        vars: Vec<VarDecl>,
        #[doc = "The formulas recorded for this value."]
        formulas: Vec<Labelled>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[doc = "The sort item representation."]
pub enum SortItem {
    #[doc = "The decl case."]
    Decl(Vec<String>),
    #[doc = "The subsort case."]
    Subsort {
        #[doc = "The Lean name."]
        name: String,
        #[doc = "The var recorded for this value."]
        var: String,
        #[doc = "The of recorded for this value."]
        of: String,
        #[doc = "The formula recorded for this value."]
        formula: Box<Formula>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[doc = "The op item representation."]
pub struct OpItem {
    #[doc = "The interned declaration and referenced names."]
    pub names: Vec<String>,
    #[doc = "The profile recorded for this value."]
    pub profile: Profile,
    #[doc = "The attrs recorded for this value."]
    pub attrs: Vec<OpAttr>,
}

/// Operation attributes, expanded into axioms by the analysis (Part I §2.3.2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpAttr {
    #[doc = "The assoc case."]
    Assoc,
    #[doc = "The comm case."]
    Comm,
    #[doc = "The idem case."]
    Idem,
    #[doc = "The unit case."]
    Unit(Term),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[doc = "The pred item representation."]
pub struct PredItem {
    #[doc = "The interned declaration and referenced names."]
    pub names: Vec<String>,
    #[doc = "The profile recorded for this value."]
    pub profile: Profile,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[doc = "The var decl representation."]
pub struct VarDecl {
    #[doc = "The interned declaration and referenced names."]
    pub names: Vec<String>,
    #[doc = "The sort recorded for this value."]
    pub sort: String,
}

/// A formula with its `%(label)%` and `%implied` marker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Labelled {
    #[doc = "The formula recorded for this value."]
    pub formula: Formula,
    #[doc = "The label recorded for this value."]
    pub label: Option<String>,
    #[doc = "The implied recorded for this value."]
    pub implied: bool,
}

/// Formulas (Part II §2.5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Formula {
    #[doc = "The true case."]
    True,
    #[doc = "The false case."]
    False,
    #[doc = "The not case."]
    Not(Box<Formula>),
    #[doc = "The and case."]
    And(Vec<Formula>),
    #[doc = "The or case."]
    Or(Vec<Formula>),
    /// `φ => ψ`; `ψ if φ` is parsed to the same node with `if_form = true` for printing.
    Implies {
        #[doc = "The lhs recorded for this value."]
        lhs: Box<Formula>,
        #[doc = "The rhs recorded for this value."]
        rhs: Box<Formula>,
        #[doc = "The if form recorded for this value."]
        if_form: bool,
    },
    #[doc = "The equiv case."]
    Equiv(Box<Formula>, Box<Formula>),
    #[doc = "The forall case."]
    Forall(Vec<VarDecl>, Box<Formula>),
    #[doc = "The exists case."]
    Exists(Vec<VarDecl>, Box<Formula>),
    #[doc = "The exists unique case."]
    ExistsUnique(Vec<VarDecl>, Box<Formula>),
    /// Strong equation `t = u`.
    Eq(Term, Term),
    /// An atom before mixfix resolution (`x ~ y`, `isUnit(x)`, `hasNoZeroDivisors`).
    Atom(Term),
}

/// Terms (Part II §2.5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Term {
    /// Unresolved mixfix token sequence.
    Mixfix(Vec<MixToken>),
    /// After resolution: a variable.
    Var(String),
    /// After resolution: an application of a declared operation (or predicate, in atoms).
    Appl(String, Vec<Term>),
    /// `t : s`.
    Sorted(Box<Term>, String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[doc = "The mix token representation."]
pub enum MixToken {
    #[doc = "The ident case."]
    Ident(String),
    #[doc = "The place case."]
    Place,
    #[doc = "The parens case."]
    Parens(Vec<Term>),
    #[doc = "The brackets case."]
    Brackets(Vec<Term>),
    #[doc = "The symbol case."]
    Symbol(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[doc = "The annotation representation."]
pub enum Annotation {
    #[doc = "The prec case."]
    Prec {
        #[doc = "The lower recorded for this value."]
        lower: Vec<String>,
        #[doc = "The higher recorded for this value."]
        higher: Vec<String>,
    },
    #[doc = "The left assoc case."]
    LeftAssoc(Vec<String>),
    #[doc = "The display case."]
    Display(String),
    #[doc = "The comment case."]
    Comment(String),
    #[doc = "The other case."]
    Other(String),
}
