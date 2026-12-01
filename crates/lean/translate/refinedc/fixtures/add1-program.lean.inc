
-- Appended to freshly generated add1.lean after importing RefinedCPrograms.
-- This equality checks the frontend output against the annotation proved below.
open Silmaril.Compile.C.Sem
open Silmaril.Compile.C.Sem.RefinedCPrograms

theorem generated_contract_matches_program : translatedContract = incrementAnnotation := rfl

/-- The actual Rust-generated obligation is proved for every safe signed32 input. -/
theorem generated_add1_goal (n : Int) (safe : SafeIncrement n) :
    translatedGoal (parameterEnv n) (parameterEnv n) [n] (n + 1) := by
  change translatedContract.leanGoal (parameterEnv n) (parameterEnv n) [n] (n + 1)
  rw [generated_contract_matches_program]
  exact annotation_goal n safe

/-- The solver goal is accompanied by real function execution, for arbitrary callers. -/
theorem generated_add1_execution (n : Int) (safe : SafeIncrement n) (caller : C0.Env) :
    ∃ fuel result finalState,
      C0.callFn RefinementContract.Checks.incrementProgram fuel
        AssertionExecution.Checks.xSym [n] caller = .ok (result, finalState) ∧
      translatedGoal (parameterEnv n) (parameterEnv n) [n] result ∧
      finalState = caller :=
  ⟨9, n + 1, caller, add1_call n caller safe, generated_add1_goal n safe, rfl⟩
