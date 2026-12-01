import Silmaril.Cerberus.Assertion.RefinedC

open Silmaril.Cerberus.Assertion
open Pure RefinedC

def translatedContract : Contract :=
  { parameters := ["n"]
    args := [{ kind := .i32, value := some (.var "n") }]
    returns := { kind := .i32, value := some (.var "n") }
    requires := .truth
    ensures := .truth }

def translatedGoal (before after : Env) (args : List Int) (result : Int) : Prop :=
  translatedContract.leanGoal before after args result

theorem translatedGoal_correct (before after : Env) (args : List Int) (result : Int) :
    translatedGoal before after args result ↔
      translatedContract.obligation before after args result :=
  Contract.leanGoal_correct before after translatedContract args result
