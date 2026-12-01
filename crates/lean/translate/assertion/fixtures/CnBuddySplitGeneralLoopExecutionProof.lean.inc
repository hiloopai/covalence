namespace GeneratedCnBuddySplitGeneralLoop
open Silmaril.CN.Buddy Silmaril.Cerberus.Assertion.ConcreteResources
open Silmaril.Compile.C.Sem Silmaril.Machine
open SplitWhileReadback

/-- Initial mathematical inputs, with low tied to the source register premise
in actual_execution. These are not final target-register observations. -/
def inputView (low count : Nat) : Env := fun name =>
  if name = "low" then low else if name = "count" then count else 0

theorem generated_bounds (low count : Nat) :
    translatedRequiresGoal (inputView low count) ↔ low + count ≤ 10 := by
  rw [translatedRequiresGoal_correct]
  simp [translatedRequires, Formula.holds, Term.eval, inputView]
  omega

/-- Extend actual parent/frame byte observations by the known requested input.
The target view makes no claim to read an erased or preserved machine register. -/
def withRequested (low : Nat) (view : Env) : Env := fun name =>
  if name = "requested_order" then low else view name

def sourceInputView (memory : C1.Memory) (p frame : Nat) (before : Int) (low : Nat) :
    Except C0.Stop Env := (sourceView memory p frame before).map (withRequested low)
def targetInputView (memory : Lir.Memory) (p frame : Nat) (before : Int) (low : Nat) :
    Option Env := (targetView memory p frame before).map (withRequested low)

theorem generated_postgoal (low : Nat) (value : UInt8) :
    translatedEnsuresGoal (withRequested low (byteView low value.toNat value.toNat)) := by
  rw [translatedEnsuresGoal_correct]
  simp [translatedEnsures, Formula.holds, Term.eval, byteView, withRequested]

/-- A fresh generated CN postgoal is true on actual source/target byte loads.
The requested input is witnessed by both the initial and preserved source local. -/
theorem actual_execution (P : C1.Prog) (fd : C1.FunDef) (live : SplitWhileGeneral.LowLocal fd)
    (e : C1.Env) {target : Lir.Memory} (related : C1LirMemory.Rel e.mem target)
    (p stride low count : Nat) (positive : 0 < stride)
    (pre : translatedRequiresGoal (inputView low count))
    (fitsP : p < 18446744073709551616)
    (fitsHeads : ∀ k, low ≤ k → k < low + count → SplitChain.head p stride k < 18446744073709551616)
    (hp : OwnedByte e.mem p (SplitMetadata.child (low + count)))
    (covered : ∀ k, low ≤ k → k < low + count → OwnedByte e.mem (SplitChain.head p stride k) 255)
    (requested : e.regs[0]? = some (low : Int))
    (frame : Nat) (value : UInt8) (owned : OwnedByte e.mem frame value)
    (outsideP : frame ≠ p)
    (outsideHeads : ∀ k, low ≤ k → k < low + count → frame ≠ SplitChain.head p stride k) :
    ∃ sourceFinal,
      C1.loop P (7 * count + 21) fd (some (SplitWhileGeneralLir.sourceStatement p stride)) .stop e =
        .ok (none, sourceFinal) ∧
      sourceFinal.regs[0]? = some (low : Int) ∧
      Lir.Behaves SplitLoopLir.program (SplitWhileGeneralLir.initial target p stride low)
        (.returned [] (SplitLoopLir.finalMemory target p stride low count)) ∧
      (∃ view, sourceInputView sourceFinal.mem p frame value.toNat low = .ok view ∧
        translatedEnsuresGoal view) ∧
      (∃ view, targetInputView (SplitLoopLir.finalMemory target p stride low count)
        p frame value.toNat low = some view ∧ translatedEnsuresGoal view) := by
  obtain ⟨final, run, regs, behavior, sourceRead, targetRead⟩ :=
    SplitWhileGeneralLir.readback P fd live e related p stride low count positive
      ((generated_bounds low count).mp pre) fitsP fitsHeads hp covered requested
      frame value owned outsideP outsideHeads
  refine ⟨final, run, ?_, behavior, ?_, ?_⟩
  · rw [regs]
    exact requested
  · exact ⟨_, by rw [sourceInputView, sourceRead]; rfl, generated_postgoal low value⟩
  · exact ⟨_, by rw [targetInputView, targetRead]; rfl, generated_postgoal low value⟩

/-- Generated Lean goals and CN assertion truth coincide on the corresponding
actual readbacks extended by the same known requested input. -/
theorem actual_assertion_iff (source : C1.Memory) (target : Lir.Memory)
    (p frame low : Nat) (before : Int) (view : Env)
    (sourceRead : sourceView source p frame before = .ok view)
    (targetRead : targetView target p frame before = some view) :
    (∃ valuation, sourceInputView source p frame before low = .ok valuation ∧
      translatedEnsures.holds valuation) ↔
    (∃ valuation, targetInputView target p frame before low = some valuation ∧
      translatedEnsuresGoal valuation) := by
  simp [sourceInputView, targetInputView, sourceRead, targetRead, translatedEnsuresGoal_correct, Except.map]

/-- The known-input extension specializes to the earlier zero-parent view. -/
theorem zero_view (parent frame before : Int) :
    withRequested 0 (byteView parent frame before) = byteView parent frame before := by
  funext name
  by_cases requested : name = "requested_order"
  · subst name
    simp [withRequested, byteView]
  · simp [withRequested, requested]

/-- The zero-input contract has the earlier zero-parent and unchanged-frame
meaning, alongside the already proved zero-strategy execution agreement. -/
theorem zero_postgoal_iff (parent frame before : Int) :
    translatedEnsuresGoal (withRequested 0 (byteView parent frame before)) ↔
      parent = 0 ∧ frame = before := by
  rw [translatedEnsuresGoal_correct]
  simp [translatedEnsures, Formula.holds, Term.eval, withRequested, byteView]

theorem zero_bounds (count : Nat) :
    translatedRequiresGoal (inputView 0 count) ↔ count ≤ 10 := by
  simpa using generated_bounds 0 count

end GeneratedCnBuddySplitGeneralLoop
