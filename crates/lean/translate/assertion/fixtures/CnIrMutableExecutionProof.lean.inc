
/- Appended to the freshly emitted CN AST. The explicit original-input ghost and
actual final local/return readback remain separate from source-parser adequacy. -/
namespace GeneratedCnIrMutableCheck

open Silmaril.CompCert
open Silmaril.CompCert.MutableAssertion

theorem generated_ast_matches : translatedEnsures = .and assertion .truth := rfl

def inputView (n : Word) : Silmaril.Cerberus.Assertion.Pure.Env :=
  fun name => if name = "n" then n.toNat else 0

theorem generated_precondition (n : Word) : translatedRequiresGoal (inputView n) := by
  apply (translatedRequiresGoal_correct _).mpr
  have bound : (n.toNat : Int) < 4294967296 := Int.ofNat_lt.mpr n.isLt
  simpa [translatedRequires, Formula.holds, Term.eval, inputView] using
    And.intro (Int.natCast_nonneg n.toNat) bound

theorem generated_structural_vc (initial : Silmaril.CompCert.Env) (n : Word) :
    VC.generatedFormula statement translatedEnsures (view n) (initial.set 0 n) := by
  apply (VC.generatedFormula_iff _ _ _ _).mpr
  have proved := (VC.generatedFormula_iff _ _ _ _).mp (generated_vc initial n)
  simpa only [generated_ast_matches, Formula.holds, and_true] using proved

/-- The fresh assertion holds on actual Lir execution for every word input,
arbitrary incoming locals, every initialized machine and arbitrary slots/memory. -/
theorem generated_lir_assertion (initial : Silmaril.CompCert.Env) (n : Word)
    (state : ToRegisterIR.State)
    (initialized : ToRegisterIR.Initialized (initial.set 0 n) state)
    (slots : Nat → Option Silmaril.Machine.Lir.Word) (memory : Silmaril.Machine.Lir.Memory) :
    VC.Contract (StatementsToLir.exec artifact ops (initial.set 0 n) state slots memory)
      (fun control finalState => ∃ valuation,
        view n control finalState = some valuation ∧ translatedEnsures.holds valuation) :=
  (StatementsToLir.generatedFormula_iff statement_lowered lir_lowered initialized
    slots memory translatedEnsures (view n)).mp (generated_structural_vc initial n)

end GeneratedCnIrMutableCheck
