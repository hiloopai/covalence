-- Authored annotation/body; parser and source-text correspondence remain unproved.
open Silmaril.Machine
open RefinedCOwnedUint64WriterFrontend

theorem generated_u64_contract_matches_program : translatedContract = writerContract := rfl

/-- Fresh generated ownership goal, actual typed-Ail call, real LIR store/return,
and full64 source reads before and after the write. -/
theorem generated_u64_writer_execution (ρ : Pure.Env) (locations : LocEnv) (initial : C1.Env)
    (target : Lir.Memory) (related : C1LirMemory.Rel initial.mem target)
    (pre : translatedContract.pre ρ locations [locations "p", ρ "x"] initial.mem)
    (registers : Lir.Frame RefinedCOwnedScalarWrite.Reg)
    (pointer : registers.get 0 = some (BitVec.ofNat 64 (locations "p")))
    (input : registers.get 1 = some (asWord (ρ "x"))) :
    ∃ finalState,
      C1.callFn RefinedCOwnedScalarWrite.program 8 RefinedCOwnedScalarWrite.fSym
        [locations "p", ρ "x"] initial = .ok (ρ "x", finalState) ∧
      Lir.Behaves RefinedCOwnedScalarWrite.Checks.targetProgram
        ⟨⟨0,0,0⟩,registers,[],target⟩
        (.returned [asWord (ρ "x")]
          (RefinedCOwnedScalarWrite.targetMemory target (locations "p") (asWord (ρ "x")))) ∧
      translatedContract.post ρ locations (ρ "x") finalState.mem ∧
      translatedGoal ρ ρ locations [locations "p",ρ "x"] (ρ "x") initial.mem finalState.mem ∧
      C1.load initial.mem (.int 8 false) (locations "p") = .ok (ρ "n") ∧
      C1.load finalState.mem (.int 8 false) (locations "p") = .ok (ρ "x") := by
  unfold translatedGoal
  rw [generated_u64_contract_matches_program] at pre ⊢
  exact writer_execution ρ locations initial target related pre registers pointer input

/-- The fresh contract has concrete precondition witnesses for every old/new
64-bit word and every neighboring frame byte, excluding vacuous verification. -/
theorem generated_u64_writer_nonvacuous (old input : Lir.Word) (frame : UInt8) :
    translatedContract.pre (RefinedCOwnedUint64FrontendChecks.ghosts old input)
      RefinedCOwnedUint64FrontendChecks.locations [C1.base,input.toNat]
      (RefinedCOwnedUint64FrontendChecks.memory old frame) := by
  rw [generated_u64_contract_matches_program]
  exact RefinedCOwnedUint64FrontendChecks.writer_pre old input frame
