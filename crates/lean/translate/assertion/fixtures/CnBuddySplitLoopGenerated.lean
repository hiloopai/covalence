import Silmaril.Cerberus.Assertion.Pure

open Silmaril.Cerberus.Assertion.Pure

def translatedRequires : Formula := (.and (.and (.le (.literal 0) (.var "count")) (.le (.var "count") (.literal 10))) .truth)
def translatedEnsures : Formula := (.and (.and (.eq (.var "parent") (.literal 0)) (.eq (.var "frame") (.var "frame_before"))) .truth)

def translatedRequiresGoal (ρ : Env) : Prop := translatedRequires.leanGoal ρ

theorem translatedRequiresGoal_correct (ρ : Env) :
    translatedRequiresGoal ρ ↔ translatedRequires.holds ρ :=
  Formula.leanGoal_correct ρ translatedRequires

def translatedEnsuresGoal (ρ : Env) : Prop := translatedEnsures.leanGoal ρ

theorem translatedEnsuresGoal_correct (ρ : Env) :
    translatedEnsuresGoal ρ ↔ translatedEnsures.holds ρ :=
  Formula.leanGoal_correct ρ translatedEnsures
