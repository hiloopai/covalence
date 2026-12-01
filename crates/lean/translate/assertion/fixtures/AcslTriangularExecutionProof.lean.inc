
-- Appended to the freshly generated contract after importing HarborTriangular.
namespace GeneratedAcslTriangularExecution
open Silmaril.Compile.C.Sem
open Silmaril.Compile.C.Sem.HarborTriangular

/-- Input names are read from the supplied argument; the reserved key reads the return. -/
def acslView (input result : Int) : Env := fun name =>
  if name = "$result" then result else if name = "n" then input else 0

theorem generated_precondition_correct (n : Nat) :
    translatedRequires.holds (acslView n 0) ↔ n ≤ 65535 := by
  simp [translatedRequires, Formula.holds, Term.eval, acslView]

theorem generated_postcondition (n : Nat) :
    translatedEnsuresGoal (acslView n (triangular n)) := by
  apply (translatedEnsuresGoal_correct _).mpr
  simpa [translatedEnsures, Formula.holds, Term.eval, acslView] using triangular_formula n

/-- Universal actual C0 proof of the generated ACSL contract. The frame conclusion
is proved by the execution theorem separately; `assigns` is not accepted or erased. -/
theorem generated_acsl_program (n : Nat) (caller : C0.Env)
    (pre : translatedRequires.holds (acslView n 0)) :
    ∃ fuel result finalState,
      C0.callFn program fuel fSym [n] caller = .ok (result, finalState) ∧
      translatedEnsuresGoal (acslView n result) ∧ finalState = caller :=
  ⟨7 * n + 26, triangular n, caller,
    triangular_call n caller ((generated_precondition_correct n).mp pre),
    generated_postcondition n, rfl⟩
end GeneratedAcslTriangularExecution
