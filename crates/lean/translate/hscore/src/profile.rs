//! The translatable fragment: which Core modules the shallow translation accepts.
//!
//! The emitted Lean is sound (its realization theorem holds) only on the *total*
//! fragment, where laziness is unobservable (`Silmaril/Haskell/Core/ToLean/Realize.lean`;
//! `not_realizes_blackHole` shows the restriction is necessary). The checker enforces a
//! syntactic approximation; whatever it accepts, the Lean side still has to prove the
//! realization theorem, so the checker is a usability filter, not a trusted component.

use crate::ast::{Module, Unique};

/// Why a module (or one binding) is outside the translatable fragment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Diagnostic {
    /// A name is used but not bound (the input must be closed up to the module group).
    Unbound {
        #[doc = "The binding recorded for this value."]
        binding: Unique,
        #[doc = "The Lean name."]
        name: Unique,
    },
    /// A binder is bound twice (the importer renames apart; the emitter relies on it).
    Shadowed {
        #[doc = "The binding recorded for this value."]
        binding: Unique,
        #[doc = "The Lean name."]
        name: Unique,
    },
    /// A `letrec` inside an expression binds a right-hand side that refers to its own
    /// group without going through a lambda or constructor (a potential black hole such
    /// as `letrec x = x in x`).
    UnguardedRecursion {
        #[doc = "The binding recorded for this value."]
        binding: Unique,
        #[doc = "The Lean name."]
        name: Unique,
    },
    /// `case` alternatives that do not cover every constructor of the scrutinee's data
    /// type and have no `DEFAULT` (a Haskell pattern-match failure: partial).
    NonExhaustive {
        #[doc = "The binding recorded for this value."]
        binding: Unique,
        #[doc = "The bndr recorded for this value."]
        bndr: Unique,
    },
    /// A recursive top-level binding marked `"none"`, or a structural argument index out
    /// of range of the binding's lambdas.
    BadRecursion {
        #[doc = "The binding recorded for this value."]
        binding: Unique,
    },
    /// A `partial` binding without `--allow-partial`.
    Partial {
        #[doc = "The binding recorded for this value."]
        binding: Unique,
    },
    /// The lambda count does not match the arity of the Haskell type.
    ArityMismatch {
        #[doc = "The binding recorded for this value."]
        binding: Unique,
        #[doc = "The lambdas recorded for this value."]
        lambdas: usize,
        #[doc = "The arity recorded for this value."]
        arity: usize,
    },
    /// A constructor not declared in `data` (or applied to the wrong number of fields).
    UnknownCon {
        #[doc = "The binding recorded for this value."]
        binding: Unique,
        #[doc = "The con recorded for this value."]
        con: Unique,
    },
    /// A primitive argument that is not a case binder or `letrec`-bound literal: the
    /// no-update semantics reads primitive arguments syntactically from the heap
    /// (`Heap.litAt`; `Bridge.updateObservable_name`).
    PrimArgNotValue {
        #[doc = "The binding recorded for this value."]
        binding: Unique,
        #[doc = "The arg recorded for this value."]
        arg: Unique,
    },
}

/// Options of the checker.
#[derive(Debug, Clone, Copy, Default)]
pub struct CheckOptions {
    /// Accept `partial` bindings (emitted as `partial def`, without realization theorems).
    pub allow_partial: bool,
}

/// Check a module against the translatable fragment; an empty result means accepted.
#[doc = "\n# Panics\nThis upstream skeleton path is not implemented."]
pub fn check(_module: &Module, _opts: CheckOptions) -> Vec<Diagnostic> {
    todo!("hscore-lean skeleton: profile checker (#2451)")
}
