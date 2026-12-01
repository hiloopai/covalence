import Silmaril.Compile.C.Sem.RefinedCOwnedBundleFrontend

open Silmaril.Cerberus.Assertion
open Silmaril.Compile.C.Sem
open RefinedCOwnedBundleFrontend

def translatedContract : Contract :=
  { parameters := ["n", "m"]
    locations := ["p", "q"]
    cells := [{ pointer := "p", input := (.var "n"), output := (.var "m") }, { pointer := "q", input := (.var "m"), output := (.var "n") }]
    requires := (.and (.le (.literal 0) (.var "n")) (.and (.le (.var "m") (.literal 255)) .truth))
    ensures := (.and (.eq (.var "n") (.var "n")) (.and .truth .truth)) }

def translatedGoal (before after : Pure.Env) (locations : LocEnv) (args : List Int)
    (initial final : C1.Memory) : Prop :=
  translatedContract.leanGoal before after locations args initial final

theorem translatedGoal_correct (before after : Pure.Env) (locations : LocEnv) (args : List Int)
    (initial final : C1.Memory) :
    translatedGoal before after locations args initial final ↔
      translatedContract.obligation before after locations args initial final :=
  Contract.leanGoal_correct translatedContract before after locations args initial final
