//! The input format: a Haskell Core module as JSON (`silmaril-hscore/0`).
//!
//! The term language is exactly the untyped P0/P4 Core of
//! `Silmaril/Haskell/Core/Untyped/Syntax.lean` (`Untyped.Expr PrimOp`): A-normal form,
//! binders are GHC `Unique`s (natural numbers), arguments are names. Each top-level
//! binding additionally carries its Haskell type (for the idiomatic Lean signature), the
//! occurrence names of its binders (for readable Lean), and the recursion scheme the
//! emitted Lean definition uses. See `README.md` for the schema and the GHC path.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The format tag every input must carry.
pub const FORMAT: &str = "silmaril-hscore/0";

/// A GHC `Unique`: binder, constructor or type-constructor name.
pub type Unique = u64;

/// A translated module: one recursive group of data declarations and bindings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Module {
    /// Must be [`FORMAT`].
    pub format: String,
    /// The Haskell module name.
    pub module: String,
    /// The Lean namespace of the emitted file.
    pub namespace: String,
    /// Data declarations, in source order.
    #[serde(default)]
    pub data: Vec<DataDecl>,
    /// Top-level bindings, one recursive group, in source order. The `i`-th binding is
    /// allocated at heap address `i` by `Module.heap`.
    pub binds: Vec<TopBind>,
    /// Occurrence names of local binders (`Unique` → Haskell name), for readable output.
    #[serde(default)]
    pub occ: BTreeMap<Unique, String>,
}

/// `data T a b = C1 t11 t12 | C2 ...`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataDecl {
    /// The Haskell type constructor name.
    pub name: String,
    /// Its `Unique`.
    pub tycon: Unique,
    /// Type parameters.
    #[serde(default)]
    pub params: Vec<String>,
    /// Constructors, in declaration order.
    pub cons: Vec<ConDecl>,
    /// When set, the type maps to an existing Lean type (e.g. `"List"`) whose `Realize`
    /// instance already exists (`ToLean.instRealizeList`) instead of a new `inductive`.
    #[serde(default)]
    pub builtin: Option<String>,
}

/// One data constructor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConDecl {
    /// The Haskell constructor name.
    pub name: String,
    /// Its `Unique` (`ConName` in Lean).
    pub con: Unique,
    /// Field types, in order.
    #[serde(default)]
    pub fields: Vec<Ty>,
}

/// Haskell types of the translatable fragment (rank-1 polymorphism, prenex).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ty {
    /// `Int#` (translated to `Int64`).
    #[serde(rename = "int#")]
    IntHash,
    /// A type variable bound by the enclosing binding's `tyvars`.
    Var(String),
    /// A saturated data type `T t1 … tn`.
    Con {
        #[doc = "The Lean name."]
        name: String,
        #[serde(default)]
        #[doc = "The args recorded for this value."]
        args: Vec<Ty>,
    },
    /// `a -> b`.
    Fun(Box<Ty>, Box<Ty>),
}

/// How the emitted Lean definition recurses (Breitner et al., ICFP 2018, §5.7).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Recursion {
    /// Not recursive.
    None,
    /// Structural recursion on the given (0-based) argument.
    Structural {
        #[doc = "The arg recorded for this value."]
        arg: usize,
    },
    /// Well-founded recursion with an explicit Lean `termination_by` measure over the
    /// argument names.
    WellFounded {
        #[doc = "The measure recorded for this value."]
        measure: String,
    },
    /// No termination proof: emitted as `partial def`, with no realization theorem
    /// (only allowed with `--allow-partial`).
    Partial,
}

/// A top-level binding.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TopBind {
    /// The Haskell name (mangled for Lean by `mangle::ident`).
    pub name: String,
    /// Its `Unique`.
    pub id: Unique,
    /// Prenex type variables.
    #[serde(default)]
    pub tyvars: Vec<String>,
    /// The Haskell type.
    #[serde(rename = "type")]
    pub ty: Ty,
    /// The recursion scheme.
    pub recursion: Recursion,
    /// The (type-erased) Core right-hand side.
    pub expr: Expr,
}

/// Literals (`Lit` in `Silmaril/Haskell/Core/Basic.lean`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lit {
    #[doc = "The int case."]
    Int(i64),
    #[doc = "The char case."]
    Char(u32),
}

/// The P4 primitive operations (`Prim.PrimOp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrimOp {
    #[serde(rename = "+#")]
    #[doc = "The add case."]
    Add,
    #[serde(rename = "-#")]
    #[doc = "The sub case."]
    Sub,
    #[serde(rename = "*#")]
    #[doc = "The mul case."]
    Mul,
    #[serde(rename = "==#")]
    #[doc = "The eq case."]
    Eq,
    #[serde(rename = "<#")]
    #[doc = "The lt case."]
    Lt,
}

/// Case-alternative heads (`AltCon`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AltCon {
    #[doc = "The default case."]
    Default,
    #[doc = "The data case."]
    Data(Unique),
    #[doc = "The lit case."]
    Lit(Lit),
}

/// `con vars -> rhs`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Alt {
    #[doc = "The con recorded for this value."]
    pub con: AltCon,
    #[serde(default)]
    #[doc = "The vars recorded for this value."]
    pub vars: Vec<Unique>,
    #[doc = "The rhs recorded for this value."]
    pub rhs: Expr,
}

/// One `letrec` binding.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bind {
    #[doc = "The x recorded for this value."]
    pub x: Unique,
    #[doc = "The rhs recorded for this value."]
    pub rhs: Expr,
}

/// Untyped Core expressions (`Untyped.Expr`), in A-normal form.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Expr {
    #[doc = "The var case."]
    Var(Unique),
    #[doc = "The lit case."]
    Lit(Lit),
    #[doc = "The lam case."]
    Lam {
        #[doc = "The x recorded for this value."]
        x: Unique,
        #[doc = "The body recorded for this value."]
        body: Box<Expr>,
    },
    #[doc = "The app case."]
    App {
        #[doc = "The f recorded for this value."]
        f: Box<Expr>,
        #[doc = "The arg recorded for this value."]
        arg: Unique,
    },
    #[doc = "The letrec case."]
    Letrec {
        #[doc = "The binds recorded for this value."]
        binds: Vec<Bind>,
        #[doc = "The body recorded for this value."]
        body: Box<Expr>,
    },
    #[doc = "The con case."]
    Con {
        #[doc = "The con recorded for this value."]
        con: Unique,
        #[doc = "The args recorded for this value."]
        args: Vec<Unique>,
    },
    #[doc = "The case case."]
    Case {
        #[doc = "The scrut recorded for this value."]
        scrut: Box<Expr>,
        #[doc = "The bndr recorded for this value."]
        bndr: Unique,
        #[doc = "The alts recorded for this value."]
        alts: Vec<Alt>,
    },
    #[doc = "The prim case."]
    Prim {
        #[doc = "The op recorded for this value."]
        op: PrimOp,
        #[doc = "The args recorded for this value."]
        args: Vec<Unique>,
    },
}

/// Errors reading an input file.
#[derive(Debug)]
pub enum ReadError {
    #[doc = "The json case."]
    Json(serde_json::Error),
    #[doc = "An object-file envelope or part chain was rejected."]
    Format(String),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadError::Json(e) => write!(f, "invalid JSON: {e}"),
            ReadError::Format(t) => write!(f, "unsupported format {t:?}, expected {FORMAT:?}"),
        }
    }
}

impl std::error::Error for ReadError {}

impl Module {
    /// Parse and check the format tag.
    pub fn from_json(s: &str) -> Result<Module, ReadError> {
        let m: Module = serde_json::from_str(s).map_err(ReadError::Json)?;
        if m.format != FORMAT {
            return Err(ReadError::Format(m.format));
        }
        Ok(m)
    }

    /// The heap address of a top-level binding (its position in `binds`).
    pub fn address_of(&self, id: Unique) -> Option<usize> {
        self.binds.iter().position(|b| b.id == id)
    }
}

impl Expr {
    /// Strip leading lambdas: the parameters and the body.
    pub fn params(&self) -> (Vec<Unique>, &Expr) {
        let mut xs = Vec::new();
        let mut e = self;
        while let Expr::Lam { x, body } = e {
            xs.push(*x);
            e = body;
        }
        (xs, e)
    }
}
