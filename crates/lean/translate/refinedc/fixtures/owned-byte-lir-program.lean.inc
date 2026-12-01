
/-- The exact freshly emitted goal has a target-byte interpretation, retaining
independent source access evidence in both memories. -/
theorem generated_owned_lir_goal_iff (before after : Pure.Env) (locations : LocEnv)
    (args : List Int) {initial final : C1.Memory}
    {targetInitial targetFinal : Silmaril.Machine.Lir.Memory}
    (beforeRelated : C1LirMemory.Rel initial targetInitial)
    (afterRelated : C1LirMemory.Rel final targetFinal) :
    translatedGoal before after locations args initial final ↔
      RefinedCOwnedLirFrontend.Single.leanGoal translatedContract before after locations
        args initial final targetInitial targetFinal :=
  (RefinedCOwnedLirFrontend.Single.leanGoal_iff translatedContract before after
    locations args beforeRelated afterRelated).symm

/-- An admitted generated precondition drives four real LIR byte operations.
The source goal and its target-byte interpretation hold for the exact final
memories; source initialization/writability remains explicit in the latter. -/
theorem generated_owned_lir_execution (ρ : Pure.Env) (locations : LocEnv) (initial : C1.Env)
    (pre : translatedContract.pre ρ locations [(locations "p" : Int)] initial.mem)
    (target : Silmaril.Machine.Lir.Memory) (related : C1LirMemory.Rel initial.mem target)
    (registers : Silmaril.Machine.Lir.Frame RefinedCOwnedLir.Reg)
    (pointer : registers.get 0 = some (BitVec.ofNat 64 (locations "p"))) :
    ∃ value : UInt8,
      Silmaril.Machine.Lir.execOps RefinedCOwnedLir.operations registers target =
        some (RefinedCOwnedLir.finalFrame registers value,
          C1LirMemory.stored target (locations "p") (RefinedCOwnedByte.successor value)) ∧
      translatedGoal ρ ρ locations [(locations "p" : Int)] initial.mem
        (writeByte initial.mem (locations "p") (RefinedCOwnedByte.successor value)) ∧
      RefinedCOwnedLirFrontend.Single.leanGoal translatedContract ρ ρ locations
        [(locations "p" : Int)] initial.mem
        (writeByte initial.mem (locations "p") (RefinedCOwnedByte.successor value)) target
        (C1LirMemory.stored target (locations "p") (RefinedCOwnedByte.successor value)) := by
  have oldPre : incrementContract.pre ρ locations [(locations "p" : Int)] initial.mem := by
    simpa only [generated_contract_matches_program] using pre
  obtain ⟨_, fits, owned, purePre⟩ := oldPre
  obtain ⟨_, value, equality, concrete⟩ := (refinedC_owned_iff _ _ _ _ _).mp owned
  change ρ "n" = (value.toNat : Int) at equality
  have safe : value.toNat < 255 := Int.ofNat_lt.mp (equality ▸ purePre.1)
  have validation := RefinedCOwnedLir.increment_validation initial target related
    (locations "p") value concrete safe fits registers pointer []
    ⟨by simp, by simp⟩ (by simp)
  obtain ⟨finalState, sourceRun, _, goal, _⟩ :=
    generated_owned_execution ρ locations initial pre [] ⟨by simp, by simp⟩ (by simp)
  have same := congrArg Prod.snd (Except.ok.inj (sourceRun.symm.trans validation.1))
  dsimp only at same
  subst finalState
  refine ⟨value, validation.2.1, goal, ?_⟩
  exact (generated_owned_lir_goal_iff ρ ρ locations [(locations "p" : Int)]
    related validation.2.2.1).mp goal
