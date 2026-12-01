open Silmaril.Cerberus.Assertion.Pure

/-- Both freshly emitted frontends use exactly the same arithmetic precondition. -/
theorem generated_signed_add_requires_agree :
    AcslSignedAdd.translatedRequires = CnSignedAdd.translatedRequires := rfl

/-- ACSL and CN differ only in their reserved return spelling. The postcondition
has the same shared arithmetic AST after that explicit substitution. -/
theorem generated_signed_add_ensures_agree :
    AcslSignedAdd.translatedEnsures =
      (.and (.eq (.var "$result") (.add (.var "a") (.var "b"))) .truth) ∧
    CnSignedAdd.translatedEnsures =
      (.and (.eq (.var "return") (.add (.var "a") (.var "b"))) .truth) := ⟨rfl, rfl⟩

theorem generated_signed_add_frontend_agreement (ρ : Env) :
    (SourceAssertion.mk .acsl (.pure AcslSignedAdd.translatedRequires)).holds ρ ↔
      (SourceAssertion.mk .cn (.pure CnSignedAdd.translatedRequires)).holds ρ :=
  frontend_agreement ρ (.pure AcslSignedAdd.translatedRequires)

/-- The return-key correspondence relates the complete emitted postconditions. -/
theorem generated_signed_add_postconditions_agree (a b result : Int) :
    AcslSignedAdd.translatedEnsuresGoal
      (fun name => if name = "$result" then result else if name = "a" then a else b) ↔
    CnSignedAdd.translatedEnsuresGoal
      (fun name => if name = "return" then result else if name = "a" then a else b) := by
  rw [AcslSignedAdd.translatedEnsuresGoal_correct, CnSignedAdd.translatedEnsuresGoal_correct]
  simp [AcslSignedAdd.translatedEnsures, CnSignedAdd.translatedEnsures, Formula.holds, Term.eval]
