import Silmaril.Cerberus.Assertion.Pure

open Silmaril.Cerberus.Assertion.Pure

def translatedRequires : Formula := (.and (.and (.le (.literal 0) (.var "n")) (.le (.var "n") (.literal 65535))) .truth)
def translatedEnsures : Formula := (.and (.eq (.mul (.literal 2) (.var "$result")) (.mul (.var "n") (.add (.var "n") (.literal 1)))) .truth)

def translatedRequiresGoal (ρ : Env) : Prop := translatedRequires.leanGoal ρ

theorem translatedRequiresGoal_correct (ρ : Env) :
    translatedRequiresGoal ρ ↔ translatedRequires.holds ρ :=
  Formula.leanGoal_correct ρ translatedRequires

def translatedEnsuresGoal (ρ : Env) : Prop := translatedEnsures.leanGoal ρ

theorem translatedEnsuresGoal_correct (ρ : Env) :
    translatedEnsuresGoal ρ ↔ translatedEnsures.holds ρ :=
  Formula.leanGoal_correct ρ translatedEnsures
