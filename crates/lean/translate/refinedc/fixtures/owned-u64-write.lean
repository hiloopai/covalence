import Silmaril.Compile.C.Sem.RefinedCOwnedUint64Frontend

open Silmaril.Cerberus.Assertion
open Silmaril.Compile.C.Sem
open RefinedCOwnedUint64Frontend

def translatedContract : Contract :=
  { parameters := ["n", "x"]
    locations := ["p"]
    pointer := "p"
    input := (.var "n")
    output := (.var "x")
    args := [.pointer "p", .scalar { kind := .u64, value := some (.var "x") }]
    returns := some { kind := .u64, value := some (.var "x") }
    requires := (.and (.le (.literal 0) (.var "n")) (.and (.le (.literal 0) (.var "x")) .truth))
    ensures := (.and (.eq (.var "x") (.var "x")) .truth) }

def translatedGoal (before after : Pure.Env) (locations : LocEnv) (args : List Int)
    (result : Int) (initial final : C1.Memory) : Prop :=
  translatedContract.leanGoal before after locations args result initial final

theorem translatedGoal_correct (before after : Pure.Env) (locations : LocEnv) (args : List Int)
    (result : Int) (initial final : C1.Memory) :
    translatedGoal before after locations args result initial final ↔
      translatedContract.obligation before after locations args result initial final :=
  Contract.leanGoal_correct translatedContract before after locations args result initial final
