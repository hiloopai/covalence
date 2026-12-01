-- The authored body is connected to the fresh annotation AST, without claiming
-- a C parser certificate or provenance/Iris adequacy.
open Silmaril.Cerberus.Assertion.ConcreteResources
open RefinedCOwnedSwapFrontend

theorem generated_swap_contract_matches_program : translatedContract = swapContract := rfl

/-- Freshly emitted multi-owned AST, actual typed-Ail call, and arbitrary frame. -/
theorem generated_swap_execution (ρ : Pure.Env) (locations : LocEnv) (args : List Int)
    (initial : C1.Env) (pre : translatedContract.pre ρ locations args initial.mem)
    (frame : Resources.Heap) (concrete : Realizes initial.mem frame)
    (outsideP : ∀ n, (locations "p", n) ∉ frame)
    (outsideQ : ∀ n, (locations "q", n) ∉ frame) :
    ∃ finalState, C1.callFn RefinedCOwnedSwap.program 21 RefinedCOwnedSwap.fSym args initial =
      .ok (0, finalState) ∧ translatedContract.post ρ locations finalState.mem ∧
      translatedGoal ρ ρ locations args initial.mem finalState.mem ∧
      Realizes finalState.mem frame ∧ finalState.regs = initial.regs ∧
      finalState.frame = initial.frame ∧ finalState.out = initial.out ∧
      finalState.mem.sp = initial.mem.sp := by
  rw [generated_swap_contract_matches_program] at pre
  obtain ⟨finalState, run, post, framed, regs, localFrame, out, sp⟩ :=
    swap_contract_call ρ locations args initial pre frame concrete outsideP outsideQ
  refine ⟨finalState, run, ?_, ?_, framed, regs, localFrame, out, sp⟩
  · rw [generated_swap_contract_matches_program]
    exact post
  · apply (translatedGoal_correct _ _ _ _ _ _).mpr
    intro _
    rw [generated_swap_contract_matches_program]
    exact post

/-- Every byte pair, including equal values, 0 and 255, realizes the full pre. -/
theorem generated_swap_nonvacuous (v w : UInt8) :
    translatedContract.pre (pairGhosts v w) pairLocations [C1.base, C1.base + 1] (pairMemory v w) := by
  rw [generated_swap_contract_matches_program]
  exact pair_pre v w

/-- The freshly generated goal has the same truth value over related source and
actual LIR byte memories, with source access evidence retained explicitly. -/
theorem generated_swap_target_goal_iff (before after : Pure.Env) (locations : LocEnv)
    (args : List Int) (initial final : C1.Memory)
    (targetInitial targetFinal : Silmaril.Machine.Lir.Memory)
    (beforeRelated : C1LirMemory.Rel initial targetInitial)
    (afterRelated : C1LirMemory.Rel final targetFinal) :
    RefinedCOwnedLirFrontend.Bundle.leanGoal translatedContract before after locations args
      initial final targetInitial targetFinal ↔
      translatedGoal before after locations args initial final :=
  RefinedCOwnedLirFrontend.Bundle.leanGoal_iff translatedContract before after locations args
    beforeRelated afterRelated

/-- Starting from the fresh annotation precondition, execute the actual target
and establish the swapped singleton post on its exact returned memory. -/
theorem generated_swap_target_execution (ρ : Pure.Env) (locations : LocEnv) (args : List Int)
    (initial : C1.Env) (target : Silmaril.Machine.Lir.Memory)
    (frame : Silmaril.Machine.Lir.Frame Nat)
    (pre : translatedContract.pre ρ locations args initial.mem)
    (related : C1LirMemory.Rel initial.mem target)
    (rp : frame.get 0 = some (BitVec.ofNat 64 (locations "p")))
    (rq : frame.get 1 = some (BitVec.ofNat 64 (locations "q"))) :
    ∃ (v w : UInt8),
      Silmaril.Machine.Lir.Steps RefinedCOwnedSwapLir.program ⟨⟨0, 0, 0⟩, frame, [], target⟩
        ⟨⟨0, 0, 4⟩, RefinedCOwnedSwapLir.finalFrame frame v w, [],
          RefinedCOwnedSwapLir.finalMemory target (locations "p") (locations "q") v w⟩ ∧
      Silmaril.Machine.Lir.step RefinedCOwnedSwapLir.program
        ⟨⟨0, 0, 4⟩, RefinedCOwnedSwapLir.finalFrame frame v w, [],
          RefinedCOwnedSwapLir.finalMemory target (locations "p") (locations "q") v w⟩ =
        .returned [] (RefinedCOwnedSwapLir.finalMemory target (locations "p") (locations "q") v w) ∧
      RefinedCOwnedLirFrontend.Bundle.post translatedContract ρ locations
        (RefinedCOwnedSwap.finalMemory initial.mem (locations "p") (locations "q") v w)
        (RefinedCOwnedSwapLir.finalMemory target (locations "p") (locations "q") v w) := by
  rw [generated_swap_contract_matches_program] at pre ⊢
  exact RefinedCOwnedSwapLirFrontend.swap_target_contract ρ locations args initial target frame
    pre related rp rq
