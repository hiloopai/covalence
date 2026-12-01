namespace GeneratedAcslSignedX86Add
open Silmaril.Compile.C.Sem Silmaril.CompCert
open Silmaril.Compile.C.Sem.C0SignedX86Add

def view (a b result : Int) : Silmaril.Cerberus.Assertion.Pure.Env := fun name =>
  if name = "$result" then result else if name = "a" then a else if name = "b" then b else 0

theorem precondition (a b : Int) :
    translatedRequires.holds (view a b 0) ↔
      SignedAssertionLowering.Fits a ∧ SignedAssertionLowering.Fits b ∧
      SignedAssertionLowering.Fits (a + b) := by
  simp [translatedRequires, Formula.holds, Term.eval, view, SignedAssertionLowering.Fits,
    and_assoc]

theorem postcondition (a b result : Int) :
    translatedEnsuresGoal (view a b result) ↔ result = a + b := by
  rw [translatedEnsuresGoal_correct]
  simp [translatedEnsures, Formula.holds, Term.eval, view]

/-- The emitted goal observes actual finite x86 execution, with explicit source
locals and low32 ABI inputs. No source execution equality is a premise. -/
theorem actual_encoded_goal {entry exit : Silmaril.X86.Word}
    {before : Silmaril.X86.MState}
    (admitted : Silmaril.X86.Verify.CallAdd.Entry
      Silmaril.X86.Verify.Generated.CallAdd.code entry exit before)
    (a b : Int) (pre : translatedRequiresGoal (view a b 0))
    (arguments : Arguments before a b)
    (P : C0.Prog) (fd : C0.FunDef) (env : C0.Env)
    (locals : C0SignedToCminor.Locals symbols (valuation a b) env term) :
    ∃ final, Silmaril.X86.Ext.Returns exit before final ∧
      Silmaril.X86.Verify.CallAdd.Post before final entry exit ∧
      C0.evalE P (C0SignedToCminor.height term) fd
        (C0SignedToCminor.source symbols term) env =
        .ok (((final.core.read .rax).setWidth 32).toInt, env) ∧
      translatedEnsuresGoal (view a b ((final.core.read .rax).setWidth 32).toInt) := by
  obtain ⟨ha, hb, hs⟩ := (precondition a b).mp ((translatedRequiresGoal_correct _).mp pre)
  obtain ⟨final, returned, frame, evaluated, result⟩ :=
    encoded_agreement admitted a b ha hb hs arguments P fd env locals
  exact ⟨final, returned, frame, evaluated, (postcondition _ _ _).mpr result⟩

end GeneratedAcslSignedX86Add
