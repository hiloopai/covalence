import Silmaril.Cerberus.Assertion.Pure

open Silmaril.Cerberus.Assertion.Pure

def translatedRequires : Formula := (.and (.and (.le (.literal 0) (.var "n")) (.lt (.var "n") (.literal 4294967296))) .truth)
def translatedEnsures : Formula := (.and (.and (.eq (.var "return") (.var "local")) (.or (.and (.lt (.var "n") (.literal 4294967295)) (.eq (.var "local") (.add (.var "n") (.literal 1)))) (.and (.eq (.var "n") (.literal 4294967295)) (.eq (.var "local") (.literal 0))))) .truth)

def translatedRequiresGoal (ρ : Env) : Prop := translatedRequires.leanGoal ρ

theorem translatedRequiresGoal_correct (ρ : Env) :
    translatedRequiresGoal ρ ↔ translatedRequires.holds ρ :=
  Formula.leanGoal_correct ρ translatedRequires

def translatedEnsuresGoal (ρ : Env) : Prop := translatedEnsures.leanGoal ρ

theorem translatedEnsuresGoal_correct (ρ : Env) :
    translatedEnsuresGoal ρ ↔ translatedEnsures.holds ρ :=
  Formula.leanGoal_correct ρ translatedEnsures
