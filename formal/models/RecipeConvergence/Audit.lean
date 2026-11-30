import RecipeConvergence
import Lean
/-!
# Axiom audit

Building this file fails if any theorem of the models depends on an axiom
other than Lean's three standard ones (`propext`, `Classical.choice`,
`Quot.sound`). In particular it fails on `sorry` and on `native_decide`.
-/

open Lean Elab Command in
/-- `#assert_standard_axioms Ns` checks every theorem whose name starts with
`Ns` and reports how many it checked. -/
elab "#assert_standard_axioms " ns:ident : command => do
  let env ← getEnv
  let allowed : List Name := [``propext, ``Classical.choice, ``Quot.sound]
  let mut checked : Nat := 0
  let mut used : List Name := []
  for (name, info) in env.constants.toList do
    if ns.getId.isPrefixOf name && !name.isInternal then
      if let .thmInfo _ := info then
        let axioms ← liftCoreM (collectAxioms name)
        for a in axioms do
          unless allowed.contains a do
            throwError "{name} depends on the axiom {a}"
          unless used.contains a do
            used := a :: used
        checked := checked + 1
  if checked == 0 then
    throwError "no theorem found in namespace {ns.getId}"
  logInfo m!"{ns.getId}: {checked} theorems, axioms used: {used.reverse}"

#assert_standard_axioms RecipeConvergence
