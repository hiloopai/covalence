
/-- The exact fresh generated goal and its target-byte interpretation hold for
all admitted bytes. The actual fetched RV64 machine halts with the new byte in
a0 and in sparse physical memory, while its physical frame byte is unchanged. -/
theorem generated_owned_rv64_execution (v w : UInt8) (safe : v.toNat < 255) :
    ∃ machine,
      translatedGoal (fun _ => (v.toNat : Int)) (fun _ => (v.toNat : Int)) (fun _ => C1.base)
        [C1.base] (pairMemory v w)
        (writeByte (pairMemory v w) C1.base (RefinedCOwnedByte.successor v)) ∧
      RefinedCOwnedLirFrontend.Single.leanGoal translatedContract
        (fun _ => (v.toNat : Int)) (fun _ => (v.toNat : Int)) (fun _ => C1.base) [C1.base]
        (pairMemory v w) (writeByte (pairMemory v w) C1.base (RefinedCOwnedByte.successor v))
        (RefinedCOwnedRV64.memory v w) (RefinedCOwnedRV64.finalMemory v w) ∧
      Relation.ReflTransGen Silmaril.RiscV.Backend.TStep
        (Silmaril.RiscV.Backend.loadState RefinedCOwnedRV64.space RefinedCOwnedRV64.image.code
          RefinedCOwnedRV64.program 0 [BitVec.ofNat 64 C1.base] (RefinedCOwnedRV64.memory v w)) machine ∧
      Silmaril.RiscV.Backend.Returned RefinedCOwnedRV64.assignment RefinedCOwnedRV64.program
        RefinedCOwnedRV64.space RefinedCOwnedRV64.image.slots
        [C1LirMemory.word (RefinedCOwnedByte.successor v)] (RefinedCOwnedRV64.finalMemory v w) machine ∧
      machine.step = .stopped ∧
      machine.core.read (Silmaril.RiscV.Backend.argRegN 0) = C1LirMemory.word (RefinedCOwnedByte.successor v) ∧
      machine.memory.bytes.get? (RefinedCOwnedRV64.space.memBase + C1.base) =
        some (RefinedCOwnedByte.successor v).toBitVec ∧
      machine.memory.bytes.get? (RefinedCOwnedRV64.space.memBase + C1.base + 1) = some w.toBitVec := by
  obtain ⟨finalState, sourceRun, _, goal, _⟩ := generated_owned_execution
    (fun _ => (v.toNat : Int)) (fun _ => C1.base) ⟨{}, {}, pairMemory v w, .empty⟩
    (generated_owned_nonvacuous v w safe) [] ⟨by simp, by simp⟩ (by simp)
  have same := congrArg Prod.snd (Except.ok.inj
    (sourceRun.symm.trans (RefinedCOwnedRV64.source_call v w safe).1))
  dsimp only at same
  subst finalState
  obtain ⟨machine, reached, returned, stopped, result, changed, framed⟩ :=
    RefinedCOwnedRV64.increment_machine v w safe
  refine ⟨machine, goal, ?_, reached, returned, stopped, result, changed, framed⟩
  exact (RefinedCOwnedRV64.generated_goal_iff translatedContract _ _ _ _ v w).mpr goal
