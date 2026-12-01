import Silmaril.Cerberus.Assertion.Pure

open Silmaril.Cerberus.Assertion.Pure

def translatedRequires : Formula := (.and (.and (.le (.literal 0) (.var "n")) (.lt (.var "n") (.literal 4294967296))) .truth)
def translatedEnsures : Formula := (.and (.or (.and (.eq (.var "local") (.literal 0)) (.eq (.var "return") (.literal 42))) (.and (.not (.eq (.var "local") (.literal 0))) (.eq (.var "return") (.var "local")))) .truth)

def translatedRequiresGoal (ρ : Env) : Prop := translatedRequires.leanGoal ρ

theorem translatedRequiresGoal_correct (ρ : Env) :
    translatedRequiresGoal ρ ↔ translatedRequires.holds ρ :=
  Formula.leanGoal_correct ρ translatedRequires

def translatedEnsuresGoal (ρ : Env) : Prop := translatedEnsures.leanGoal ρ

theorem translatedEnsuresGoal_correct (ρ : Env) :
    translatedEnsuresGoal ρ ↔ translatedEnsures.holds ρ :=
  Formula.leanGoal_correct ρ translatedEnsures
