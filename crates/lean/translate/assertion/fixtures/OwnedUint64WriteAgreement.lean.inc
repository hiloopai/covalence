open Silmaril.Cerberus.Assertion.Pure

/-- Both adapters retain the same mathematical unsigned64 bounds and complete
postcondition AST; ordinary returned ghosts use the same explicit spelling. -/
theorem generated_owned_uint64_requires_agree :
    AcslOwnedUint64Write.translatedRequires = CnOwnedUint64Write.translatedRequires := rfl

theorem generated_owned_uint64_ensures_agree :
    AcslOwnedUint64Write.translatedEnsures = CnOwnedUint64Write.translatedEnsures := rfl

theorem generated_owned_uint64_goals_agree (observed : Env) :
    AcslOwnedUint64Write.translatedEnsuresGoal observed ↔
      CnOwnedUint64Write.translatedEnsuresGoal observed := Iff.rfl

theorem generated_owned_uint64_assertions_agree (observed : Env) :
    (SourceAssertion.mk .acsl (.pure AcslOwnedUint64Write.translatedEnsures)).holds observed ↔
    (SourceAssertion.mk .cn (.pure CnOwnedUint64Write.translatedEnsures)).holds observed :=
  frontend_agreement observed (.pure AcslOwnedUint64Write.translatedEnsures)
