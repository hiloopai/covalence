import Silmaril.Cerberus.Assertion.Pure

open Silmaril.Cerberus.Assertion.Pure

def translatedRequires : Formula := (.and (.le (.sub (.literal 0) (.literal 2147483648)) (.var "a")) (.and (.lt (.var "a") (.literal 2147483648)) (.and (.le (.sub (.literal 0) (.literal 2147483648)) (.var "b")) (.and (.lt (.var "b") (.literal 2147483648)) (.and (.le (.sub (.literal 0) (.literal 2147483648)) (.add (.var "a") (.var "b"))) (.and (.lt (.add (.var "a") (.var "b")) (.literal 2147483648)) .truth))))))
def translatedEnsures : Formula := (.and (.eq (.var "$result") (.add (.var "a") (.var "b"))) .truth)

def translatedRequiresGoal (ρ : Env) : Prop := translatedRequires.leanGoal ρ

theorem translatedRequiresGoal_correct (ρ : Env) :
    translatedRequiresGoal ρ ↔ translatedRequires.holds ρ :=
  Formula.leanGoal_correct ρ translatedRequires

def translatedEnsuresGoal (ρ : Env) : Prop := translatedEnsures.leanGoal ρ

theorem translatedEnsuresGoal_correct (ρ : Env) :
    translatedEnsuresGoal ρ ↔ translatedEnsures.holds ρ :=
  Formula.leanGoal_correct ρ translatedEnsures
