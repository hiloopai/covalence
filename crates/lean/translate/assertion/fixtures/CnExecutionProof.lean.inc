
/- Appended to the generated CN fixture by check.sh. The precondition and
postcondition below are the actual ASTs generated from cn.contract. -/
namespace GeneratedCnExecutionCheck

open Silmaril.Compile.C.Sem
open Silmaril.Compile.C.Sem.AssertionExecution
open Silmaril.Compile.C.Sem.AssertionExecution.Checks

/-- CN's return spelling reads the actual interpreter return; x reads slot zero.
The concrete execution witness below establishes both are present for this run. -/
def cnView (result : Option Int) (state : C0.Env) : Env := fun name =>
  if name = "return" then result.getD 0 else
  if name = "x" then (state.locals[0]?).getD 0 else 0

theorem generated_precondition_holds :
    translatedRequires.holds (cnView none initial) := by
  simp [translatedRequires, Formula.holds, Term.eval, cnView, initial]

/-- Source-generated CN arithmetic is true of the concrete executable Ail body.
The proof reuses the interpreter equality, not an assumed return-value equation. -/
theorem generated_cn_frame_contract :
    FrameContract program incrementFunction incrementBody initial cnView
      (.pure translatedEnsures) := by
  apply (frameGoal_correct _ _ _ _ _ _).mp
  refine ⟨8, some 256, initial, increment_executes, ?_⟩
  apply (RichFormula.leanGoal_correct _ _).mpr
  simp [translatedEnsures, RichFormula.holds, Formula.holds, Term.eval, cnView, initial]

end GeneratedCnExecutionCheck
