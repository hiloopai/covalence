-- Custom authored branching program; generated annotation and execution agree.
open Silmaril.Compile.C.Sem
open Silmaril.Compile.C.Sem.RefinedCPrograms
open Silmaril.Compile.C.Sem.RefinedCMax

theorem generated_contract_matches_program : translatedContract = maxAnnotation := rfl

theorem generated_max_goal (x y : Int) (hx : Signed32 x) (hy : Signed32 y) :
    translatedGoal (parameterEnv x y (max x y)) (parameterEnv x y (max x y))
      [x, y] (max x y) := by
  change translatedContract.leanGoal _ _ _ _
  rw [generated_contract_matches_program]
  exact annotation_goal x y hx hy

/-- Both branches are covered universally, with a realizable precondition. -/
theorem generated_max_execution (x y : Int) (hx : Signed32 x) (hy : Signed32 y)
    (caller : C0.Env) :
    ∃ fuel result finalState,
      C0.callFn maxProgram fuel maxSym [x, y] caller = .ok (result, finalState) ∧
      translatedContract.pre (parameterEnv x y (max x y)) [x, y] ∧
      translatedGoal (parameterEnv x y (max x y))
        (parameterEnv x y (max x y)) [x, y] result ∧ finalState = caller := by
  change ∃ fuel result finalState, _ ∧ translatedContract.pre _ _ ∧
    translatedContract.leanGoal _ _ _ _ ∧ _
  rw [generated_contract_matches_program]
  exact annotated_max_call x y hx hy caller
