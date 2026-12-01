
-- Appended to the freshly generated ACSL contract after importing RefinedCPrograms.
namespace GeneratedAcslAdd1Execution

open Silmaril.Compile.C.Sem
open Silmaril.Compile.C.Sem.RefinedCPrograms

/-- The reserved key reads the actual return. x comes explicitly from the actual
argument, never from the caller's restored local frame. Ordinary result is distinct. -/
def acslView (input result : Int) : Env := fun name =>
  if name = "$result" then result else if name = "x" then input else 0

theorem generated_precondition_correct (n : Int) :
    translatedRequires.holds (acslView n 0) ↔ SafeIncrement n := by
  simp [translatedRequires, Formula.holds, Term.eval, acslView, SafeIncrement]

theorem generated_postcondition (n : Int) :
    translatedEnsuresGoal (acslView n (n + 1)) := by
  apply (translatedEnsuresGoal_correct _).mpr
  simp [translatedEnsures, Formula.holds, Term.eval, acslView]

/-- Universal program proof for the actual generated ACSL contract, retaining
successful execution and preservation of arbitrary caller locals/globals/output. -/
theorem generated_acsl_program (n : Int) (caller : C0.Env)
    (pre : translatedRequires.holds (acslView n 0)) :
    ∃ fuel result finalState,
      C0.callFn RefinementContract.Checks.incrementProgram fuel
        AssertionExecution.Checks.xSym [n] caller = .ok (result, finalState) ∧
      translatedEnsuresGoal (acslView n result) ∧ finalState = caller :=
  ⟨9, n + 1, caller, add1_call n caller ((generated_precondition_correct n).mp pre),
    generated_postcondition n, rfl⟩

/-- The reserved return key cannot be confused with a source variable named result. -/
theorem result_key_is_distinct :
    acslView 0 1 "$result" = 1 ∧ acslView 0 1 "result" = 0 := by decide +kernel

end GeneratedAcslAdd1Execution
