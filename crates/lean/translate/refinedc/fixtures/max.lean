import Silmaril.Cerberus.Assertion.RefinedC

open Silmaril.Cerberus.Assertion
open Pure RefinedC

def translatedContract : Contract :=
  { parameters := ["x", "y", "m"]
    args := [{ kind := .i32, value := some (.var "x") }, { kind := .i32, value := some (.var "y") }]
    returns := { kind := .i32, value := some (.var "m") }
    requires := (.and (.and (.and (.le (.var "x") (.var "m")) (.le (.var "y") (.var "m"))) (.or (.eq (.var "m") (.var "x")) (.eq (.var "m") (.var "y")))) .truth)
    ensures := .truth }

def translatedGoal (before after : Env) (args : List Int) (result : Int) : Prop :=
  translatedContract.leanGoal before after args result

theorem translatedGoal_correct (before after : Env) (args : List Int) (result : Int) :
    translatedGoal before after args result ↔
      translatedContract.obligation before after args result :=
  Contract.leanGoal_correct before after translatedContract args result
