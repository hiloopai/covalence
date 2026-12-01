namespace GeneratedCnBuddySplitLoop

/-- Count is an explicit initial ghost input, rather than a final register read. -/
def countView (count : Nat) : Env := fun name => if name = "count" then count else 0

theorem generated_count_bound (count : Nat) :
    translatedRequiresGoal (countView count) ↔ count ≤ 10 := by
  rw [translatedRequiresGoal_correct]
  simp [translatedRequires, Formula.holds, Term.eval, countView]

open Silmaril.CN.Buddy Silmaril.Cerberus.Assertion.ConcreteResources
open Silmaril.Compile.C.Sem Silmaril.Machine
open SplitWhileReadback

theorem generated_postgoal (value : UInt8) :
    translatedEnsuresGoal (byteView 0 value.toNat value.toNat) := by
  rw [translatedEnsuresGoal_correct]
  simp [translatedEnsures, Formula.holds, Term.eval, byteView]

/-- Freshly emitted CN goals hold on actual loads from both final memories,
retaining the actual source while execution and target runtime behavior. -/
theorem actual_execution (P : C1.Prog) (fd : C1.FunDef) (e : C1.Env)
    {target : Lir.Memory} (related : C1LirMemory.Rel e.mem target)
    (p stride count : Nat) (positive : 0 < stride)
    (pre : translatedRequiresGoal (countView count))
    (fitsP : p < 18446744073709551616)
    (fitsHeads : ∀ k, k < count → SplitChain.head p stride k < 18446744073709551616)
    (hp : OwnedByte e.mem p (SplitMetadata.child count))
    (covered : ∀ k, k < count → OwnedByte e.mem (SplitChain.head p stride k) 255)
    (frame : Nat) (value : UInt8) (owned : OwnedByte e.mem frame value)
    (outsideP : frame ≠ p)
    (outsideHeads : ∀ k, k < count → frame ≠ SplitChain.head p stride k) :
    ∃ sourceFinal,
      C1.loop P (7 * count + 21) fd (some (SplitWhileLir.sourceStatement p stride)) .stop e =
        .ok (none, sourceFinal) ∧
      Lir.Behaves SplitLoopLir.program (SplitWhileLir.initial target p stride)
        (.returned [] (SplitLoopLir.finalMemory target p stride 0 count)) ∧
      (∃ view, sourceView sourceFinal.mem p frame value.toNat = .ok view ∧
        translatedEnsuresGoal view) ∧
      (∃ view, targetView (SplitLoopLir.finalMemory target p stride 0 count)
        p frame value.toNat = some view ∧ translatedEnsuresGoal view) := by
  obtain ⟨final, run, behavior, sourceRead, targetRead⟩ :=
    execution P fd e related p stride count positive ((generated_count_bound count).mp pre)
      fitsP fitsHeads hp covered frame value owned outsideP outsideHeads
  exact ⟨final, run, behavior,
    ⟨_, sourceRead, generated_postgoal value⟩,
    ⟨_, targetRead, generated_postgoal value⟩⟩

/-- The emitted target goal is equivalent to the CN assertion being true on
its corresponding actual source-memory readback. -/
theorem actual_assertion_iff (source : C1.Memory) (target : Lir.Memory)
    (p frame : Nat) (before : Int) (view : Silmaril.Cerberus.Assertion.Pure.Env)
    (sourceRead : sourceView source p frame before = .ok view)
    (targetRead : targetView target p frame before = some view) :
    (∃ valuation, sourceView source p frame before = .ok valuation ∧
      translatedEnsures.holds valuation) ↔
    (∃ valuation, targetView target p frame before = some valuation ∧
      translatedEnsuresGoal valuation) :=
  assertion_iff source target p frame before view sourceRead targetRead translatedEnsures

end GeneratedCnBuddySplitLoop
