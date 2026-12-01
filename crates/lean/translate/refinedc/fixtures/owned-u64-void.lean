import Silmaril.Compile.C.Sem.RefinedCOwnedUint64Frontend

open Silmaril.Cerberus.Assertion
open Silmaril.Compile.C.Sem
open RefinedCOwnedUint64Frontend

def translatedContract : Contract :=
  { parameters := ["n"]
    locations := ["p"]
    pointer := "p"
    input := (.var "n")
    output := (.var "n")
    args := [.scalar { kind := .i32, value := some (.var "n") }, .pointer "p"]
    returns := none
    requires := (.and (.le (.literal 0) (.var "n")) .truth)
    ensures := (.and (.eq (.var "n") (.var "n")) .truth) }

def translatedGoal (before after : Pure.Env) (locations : LocEnv) (args : List Int)
    (result : Int) (initial final : C1.Memory) : Prop :=
  translatedContract.leanGoal before after locations args result initial final

theorem translatedGoal_correct (before after : Pure.Env) (locations : LocEnv) (args : List Int)
    (result : Int) (initial final : C1.Memory) :
    translatedGoal before after locations args result initial final ↔
      translatedContract.obligation before after locations args result initial final :=
  Contract.leanGoal_correct translatedContract before after locations args result initial final
