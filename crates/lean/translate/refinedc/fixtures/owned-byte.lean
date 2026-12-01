import Silmaril.Compile.C.Sem.RefinedCOwnedFrontend

open Silmaril.Cerberus.Assertion
open Silmaril.Compile.C.Sem
open RefinedCOwnedFrontend

def translatedContract : Contract :=
  { parameters := ["n"]
    locations := ["p"]
    pointer := "p"
    input := (.var "n")
    output := (.add (.var "n") (.literal 1))
    requires := (.and (.lt (.var "n") (.literal 255)) .truth)
    ensures := .truth }

def translatedGoal (before after : Pure.Env) (locations : LocEnv) (args : List Int)
    (initial final : C1.Memory) : Prop :=
  translatedContract.leanGoal before after locations args initial final

theorem translatedGoal_correct (before after : Pure.Env) (locations : LocEnv) (args : List Int)
    (initial final : C1.Memory) :
    translatedGoal before after locations args initial final ↔
      translatedContract.obligation before after locations args initial final :=
  Contract.leanGoal_correct translatedContract before after locations args initial final
