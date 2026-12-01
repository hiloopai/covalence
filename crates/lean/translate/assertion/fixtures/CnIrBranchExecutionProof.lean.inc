
/- Appended to the freshly generated CN AST. This is the adapted pure contract
of the explicit Cminor program, not a full CN frontend adequacy assertion. -/
namespace GeneratedCnIrBranchCheck

open Silmaril.CompCert
open Silmaril.CompCert.VC
open Silmaril.CompCert.VC.Checks

/-- Check the actual parser output, including its contract conjunction wrapper. -/
theorem generated_ast_matches : translatedEnsures = .and branchAssertion .truth := rfl

/-- The input variable n is explicitly the unsigned word argument's integer readback. -/
def inputView (n : Silmaril.CompCert.Word) : Silmaril.Cerberus.Assertion.Pure.Env :=
  fun name => if name = "n" then n.toNat else 0

theorem generated_precondition (n : Silmaril.CompCert.Word) : translatedRequiresGoal (inputView n) := by
  apply (translatedRequiresGoal_correct _).mpr
  have bound : (n.toNat : Int) < 4294967296 := Int.ofNat_lt.mpr n.isLt
  simpa [translatedRequires, Formula.holds, Term.eval, inputView] using
    And.intro (Int.natCast_nonneg n.toNat) bound

/-- The source-generated AST, rather than a manually substituted formula, is proved
for every word input and arbitrary incoming locals. The final view reads the actual
value return and final slot0, rejecting fallthrough, void and missing local values. -/
theorem generated_structural_vc (initial : Silmaril.CompCert.Env) (n : Silmaril.CompCert.Word) :
    generatedFormula incrementBranch translatedEnsures returnLocalView (initial.set 0 n) := by
  apply (generatedFormula_iff _ _ _ _).mpr
  have proved := (generatedFormula_iff _ _ _ _).mp (incrementBranch_formula initial n)
  simpa only [generated_ast_matches, Formula.holds, and_true] using proved

/-- Actual execution succeeds and the freshly generated CN assertion holds of
its returned value and final local under the explicit partial view. -/
theorem generated_execution_assertion (initial : Silmaril.CompCert.Env) (n : Silmaril.CompCert.Word) :
    Contract (incrementBranch.exec (initial.set 0 n)) (fun control finalState =>
      ∃ valuation, returnLocalView control finalState = some valuation ∧
        translatedEnsures.holds valuation) :=
  (generatedFormula_iff _ _ _ _).mp (generated_structural_vc initial n)

/-- The freshly generated Lean goal holds of the explicit result/store readback. -/
theorem generated_final_goal (initial : Silmaril.CompCert.Env) (n : Silmaril.CompCert.Word) :
    ∃ valuation,
      returnLocalView (.returned (some (expected n))) (initial.set 0 (n + 1#32)) = some valuation ∧
      translatedEnsuresGoal valuation := by
  obtain ⟨⟨control, finalState⟩, executed, assertion⟩ := generated_execution_assertion initial n
  obtain ⟨⟨otherControl, otherState⟩, otherExecuted, hcontrol, hstate⟩ :=
    incrementBranch_contract initial n
  have same := Option.some.inj (executed.symm.trans otherExecuted)
  cases same
  dsimp only at hcontrol hstate
  subst control
  subst finalState
  obtain ⟨valuation, accepted, holds⟩ := assertion
  exact ⟨valuation, accepted, (translatedEnsuresGoal_correct valuation).mpr holds⟩

/-- Fresh Rust-generated CN goals hold on the actual RTL return-site registers,
for every input word, arbitrary initialized registers and unrelated partial locals.
The compiled program also contains a dead missing-input suffix after return. -/
theorem generated_rtl_assertion (initial : Silmaril.CompCert.Env) (n : Silmaril.CompCert.Word)
    (state : ToRegisterIR.State)
    (initialized : ToRegisterIR.Initialized (initial.set 0 n) state)
    (slots : Nat → Option Silmaril.Machine.Lir.Word)
    (memory : Silmaril.Machine.Lir.Memory) :
    ∃ finalState values,
      Silmaril.Machine.RTL.Steps
        (Silmaril.Machine.RTL.Prog.ofLir
          (ControlFlowToLir.program ControlFlowToLir.Checks.compiled))
        (Silmaril.Machine.RTL.liftState
          (ControlFlowToLir.program ControlFlowToLir.Checks.compiled)
          (ControlFlowToLir.start ControlFlowToLir.Checks.compiled state slots memory)) finalState ∧
      Silmaril.Machine.RTL.step
        (Silmaril.Machine.RTL.Prog.ofLir
          (ControlFlowToLir.program ControlFlowToLir.Checks.compiled)) finalState =
            .returned values memory ∧
      Contract (ControlFlowToRTL.observe ControlFlowToLir.Checks.compiled
        (ControlFlowToLir.arm ControlFlowToLir.Checks.compiled (n + 1#32))
        (initial.set 0 n) finalState.frame) (fun control finalEnv =>
          ∃ valuation, returnLocalView control finalEnv = some valuation ∧
            translatedEnsuresGoal valuation) ∧ finalState.mem = memory := by
  obtain ⟨finalState, values, reached, returned, observed, preserved⟩ :=
    ControlFlowToRTL.Checks.branches initial n state initialized slots memory
  refine ⟨finalState, values, reached, returned, ?_, preserved⟩
  refine ⟨_, observed, ?_⟩
  exact generated_final_goal initial n

/-- The same freshly generated CN goal holds of actual machine a0/a1 for every
32-bit input, without a target path certificate acceptance premise. -/
theorem generated_rv64_assertion (initial : Silmaril.CompCert.Env) (n : Silmaril.CompCert.Word) :
    ∃ m,
      Relation.ReflTransGen Silmaril.RiscV.Backend.TStep
        (Silmaril.RiscV.Backend.loadState Silmaril.RiscV.Backend.Examples.space
          ControlFlowToRV64Checks.image.code ControlFlowToRV64Checks.program 0
          [n.setWidth 64] ControlFlowToRV64Checks.memory) m ∧
      m.step = .stopped ∧
      (∃ valuation,
        returnLocalView
          (.returned (some ((m.core.read (Silmaril.RiscV.Backend.argRegN 0)).setWidth 32)))
          (initial.set 0 ((m.core.read (Silmaril.RiscV.Backend.argRegN 1)).setWidth 32)) =
            some valuation ∧ translatedEnsuresGoal valuation) ∧
      Silmaril.RiscV.Backend.MemRel Silmaril.RiscV.Backend.Examples.space.memBase
        ControlFlowToRV64Checks.memory m.memory := by
  exact ControlFlowToRV64Universal.source_assertion n
    (fun result finalLocal => ∃ valuation,
      returnLocalView (.returned (some result)) (initial.set 0 finalLocal) = some valuation ∧
        translatedEnsuresGoal valuation) (generated_final_goal initial n)

end GeneratedCnIrBranchCheck
