//! Lean emission.
//!
//! * [`shallow`]: idiomatic Lean. Data declarations become `inductive`s (or map to a
//!   `builtin` Lean type), `Int#` becomes `Int64`, each top-level binding becomes a `def`
//!   whose leading lambdas are parameters, `case` on a parameter becomes equation-style
//!   pattern matching (otherwise `match`), `letrec`-bound thunks are inlined when used
//!   once and become `let` otherwise, case binders of `DEFAULT`-only alternatives on
//!   `Int#` disappear (their value is the scrutinee), and primitives become `Int64`
//!   arithmetic. Recursion follows the binding's `Recursion` scheme.
//! * [`deep`] (`--deep`): additionally, the module's Core as a Lean value of
//!   `Silmaril.Haskell.Core.ToLean.Module PrimOp` (built with `Binds.ofList` and
//!   `Alts.ofList` as in `Untyped/Examples.lean`), a `Realize` instance for each new data
//!   type (from `ConR`, by structural recursion), and for each binding at address `i`
//!   the theorem `Realizes core.heap (.atom (.addr i)) <def>` proved by
//!   `by hscore_realize` (`ToLean/Tactic.lean`).
//!
//! The golden outputs are the checked-in modules
//! `Silmaril/Haskell/Core/ToLean/Examples/{Prelude,Tree}.lean`.

use crate::ast::{Module, TopBind};

/// Emission options.
#[derive(Debug, Clone, Copy, Default)]
pub struct EmitOptions {
    /// Also emit the deep Core term and the realization theorems.
    pub deep: bool,
}

/// Idiomatic Lean declarations for a module (no header).
#[doc = "\n# Panics\nThis upstream skeleton path is not implemented."]
pub fn shallow(_module: &Module) -> String {
    todo!("hscore-lean skeleton: idiomatic Lean emitter (#2451)")
}

/// The deep Core term, `Realize` instances and realization theorems (no header).
#[doc = "\n# Panics\nThis upstream skeleton path is not implemented."]
pub fn deep(_module: &Module) -> String {
    todo!("hscore-lean skeleton: deep Core emitter (#2451)")
}

/// The realization theorem of the top-level binding `bind`, allocated at address `addr`
/// of `core.heap`: `Realizes core.heap (.atom (.addr addr)) <def>`, proved by the single
/// tactic call `hscore_realize` (#2580). Type variables become `Type` binders with a
/// `Realize PrimOp` instance each, and the definition is applied to them explicitly.
pub fn realization_theorem(bind: &TopBind, addr: usize) -> String {
    let name = crate::mangle::ident(&bind.name);
    let mut binders = String::new();
    if !bind.tyvars.is_empty() {
        let vs: Vec<String> = bind
            .tyvars
            .iter()
            .map(|v| crate::mangle::ident(v))
            .collect();
        binders.push_str(&format!(" {{{} : Type}}", vs.join(" ")));
        for v in &vs {
            binders.push_str(&format!(" [Realize PrimOp {v}]"));
        }
    }
    let value = if bind.tyvars.is_empty() {
        name.clone()
    } else {
        let vs: Vec<String> = bind
            .tyvars
            .iter()
            .map(|v| crate::mangle::ident(v))
            .collect();
        format!("(@{name} {})", vs.join(" "))
    };
    let stmt = format!("Realizes core.heap (.atom (.addr {addr})) {value}");
    let head = format!("theorem {name}_realizes{binders} :");
    if head.len() + 1 + stmt.len() + " := by".len() <= 100 {
        format!("theorem {name}_realizes{binders} : {stmt} := by\n  hscore_realize\n")
    } else {
        format!("{head}\n    {stmt} := by\n  hscore_realize\n")
    }
}

/// A complete Lean module: header, imports, namespace, then [`shallow`] and, with
/// `deep`, [`deep`].
#[doc = "\n# Panics\nThis upstream skeleton path is not implemented."]
pub fn module(_module: &Module, _opts: EmitOptions) -> String {
    todo!("hscore-lean skeleton: module emitter (#2451)")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bind(input: &str, name: &str) -> TopBind {
        let text = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/inputs")
                .join(input),
        )
        .unwrap();
        let m = Module::from_json(&text).unwrap();
        m.binds.into_iter().find(|b| b.name == name).unwrap()
    }

    #[test]
    fn realization_theorem_polymorphic() {
        assert_eq!(
            realization_theorem(&bind("prelude.json", "map"), 0),
            "theorem map_realizes {a b : Type} [Realize PrimOp a] [Realize PrimOp b] :\n    \
             Realizes core.heap (.atom (.addr 0)) (@map a b) := by\n  hscore_realize\n"
        );
    }

    #[test]
    fn realization_theorem_monomorphic() {
        assert_eq!(
            realization_theorem(&bind("tree.json", "sumTree"), 0),
            "theorem sumTree_realizes : Realizes core.heap (.atom (.addr 0)) sumTree := by\n  \
             hscore_realize\n"
        );
    }
}
