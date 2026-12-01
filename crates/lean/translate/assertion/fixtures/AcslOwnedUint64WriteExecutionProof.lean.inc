namespace GeneratedAcslOwnedUint64Write
open Silmaril.Machine Silmaril.Compile.C.Sem
open RefinedCOwnedScalarWriteReadback C1LirScalarStore
open RefinedCOwnedScalarWrite

/-- The full unsigned64 range is accepted, including the high bit and all ones. -/
theorem generated_bounds (input : Int) :
    translatedRequiresGoal (view input 0 0 0 0) ↔ 0 ≤ input ∧ input < 18446744073709551616 := by
  rw [translatedRequiresGoal_correct]
  simp [translatedRequires, Formula.holds, Term.eval, view]

theorem all_words_admitted (word : Lir.Word) :
    translatedRequiresGoal (view word.toNat 0 0 0 0) := by
  rw [generated_bounds]
  have bound := word.isLt
  exact ⟨Int.natCast_nonneg _, by exact_mod_cast bound⟩

theorem generated_postgoal (word : Lir.Word) (frame : UInt8) :
    translatedEnsuresGoal (view word.toNat word.toNat word.toNat frame.toNat frame.toNat) := by
  rw [translatedEnsuresGoal_correct]
  simp [translatedEnsures, Formula.holds, Term.eval, view]

/-- The generated condition checks all three observations, including the frame. -/
theorem postgoal_iff (input returned stored frame before : Int) :
    translatedEnsuresGoal (view input returned stored frame before) ↔
      returned = input ∧ stored = input ∧ frame = before := by
  rw [translatedEnsuresGoal_correct]
  simp [translatedEnsures, Formula.holds, Term.eval, view, and_assoc]

theorem changed_frame_rejected : ¬translatedEnsuresGoal (view 0 0 0 8 7) := by
  rw [postgoal_iff]
  decide

/-- Both views read the exact actual final memories. Returned and input ghosts
are tied to the actual source call and LIR return, rather than asserted loads. -/
theorem actual_execution (old : Fin 9 → UInt8) (word : Lir.Word) :
    let source := written (C1LirScalarMemory.Checks.memory old) C1.base (C1.Memory.le 8 (word.toNat : Int))
    let target := targetMemory (C1LirMemory.embed (C1LirScalarMemory.Checks.memory old)) C1.base word
    C1.callFn program 8 fSym [C1.base, word.toNat] (Checks.initial old) =
      .ok (word.toNat, updated (Checks.initial old) source) ∧
    Lir.Behaves Checks.targetProgram ⟨⟨0,0,0⟩, Checks.registers word, [],
      C1LirMemory.embed (C1LirScalarMemory.Checks.memory old)⟩ (.returned [word] target) ∧
    (∃ observed, sourceView source word.toNat word.toNat (old 8).toNat = .ok observed ∧
      translatedEnsuresGoal observed) ∧
    (∃ observed, targetView target word.toNat word.toNat (old 8).toNat = some observed ∧
      translatedEnsuresGoal observed) := by
  have executions := Checks.arbitrary_programs old word
  have observations := readback old word
  exact ⟨executions.1, executions.2.1,
    ⟨_, observations.1, generated_postgoal word (old 8)⟩,
    ⟨_, observations.2, generated_postgoal word (old 8)⟩⟩

/-- The emitted Lean postgoal is equivalent to source assertion truth under
matching actual loads. This statement does not assume the postcondition. -/
theorem actual_assertion_iff (source : C1.Memory) (target : Lir.Memory)
    (input returned before : Int) (observed : Env)
    (sourceRead : sourceView source input returned before = .ok observed)
    (targetRead : targetView target input returned before = some observed) :
    (∃ targetObserved, targetView target input returned before = some targetObserved ∧
      translatedEnsuresGoal targetObserved) ↔
    (∃ sourceObserved, sourceView source input returned before = .ok sourceObserved ∧
      (SourceAssertion.mk .acsl (.pure translatedEnsures)).holds sourceObserved) := by
  rw [sourceRead, targetRead]
  simpa [SourceAssertion.holds, RichFormula.holds] using translatedEnsuresGoal_correct observed

/-- The same freshly generated goal holds on actual physical uint64/frame
loads and actual a0 after fetched machine execution. -/
theorem physical_execution (old : Fin 9 → UInt8) (word : Lir.Word) :
    ∃ machine,
      C1.callFn RefinedCOwnedScalarWrite.program 8 RefinedCOwnedScalarWrite.fSym
        [C1.base, word.toNat] (Checks.initial old) =
        .ok (word.toNat, updated (Checks.initial old)
          (RefinedCOwnedScalarWriteRV64.finalSource old word)) ∧
      Relation.ReflTransGen Silmaril.RiscV.Backend.TStep
        (Silmaril.RiscV.Backend.loadState RefinedCOwnedScalarWriteRV64.space
          RefinedCOwnedScalarWriteRV64.image.code Checks.targetProgram 0
          [BitVec.ofNat 64 C1.base, word] (RefinedCOwnedScalarWriteRV64.memory old)) machine ∧
      machine.step = .stopped ∧
      (∃ observed,
        RefinedCOwnedScalarWritePhysicalReadback.physicalView machine word.toNat (old 8).toNat = some observed ∧
        translatedEnsuresGoal observed ∧
        (SourceAssertion.mk .acsl (.pure translatedEnsures)).holds observed) := by
  obtain ⟨machine, source, reached, _, stopped, observed⟩ :=
    RefinedCOwnedScalarWritePhysicalReadback.source_and_physical old word
  have goal := generated_postgoal word (old 8)
  refine ⟨machine, source, reached, stopped, _, observed, goal, ?_⟩
  exact (translatedEnsuresGoal_correct _).mp goal

/-- On a reached physical load view, assertion truth is exactly the emitted
Lean goal, with no assumption that the postcondition already holds. -/
theorem physical_assertion_iff (machine : Silmaril.RiscV.Ext.MState)
    (input before : Int) (observed : Env)
    (loaded : RefinedCOwnedScalarWritePhysicalReadback.physicalView machine input before = some observed) :
    (∃ actual, RefinedCOwnedScalarWritePhysicalReadback.physicalView machine input before = some actual ∧
      translatedEnsuresGoal actual) ↔
    (SourceAssertion.mk .acsl (.pure translatedEnsures)).holds observed := by
  rw [loaded]
  simpa [SourceAssertion.holds, RichFormula.holds] using translatedEnsuresGoal_correct observed

/-- For the witnessed fetched machine, the generated physical postgoal is
true exactly when the original source assertion holds on actual source loads. -/
theorem source_physical_assertion_iff (old : Fin 9 → UInt8) (word : Lir.Word) :
    ∃ machine,
      C1.callFn RefinedCOwnedScalarWrite.program 8 RefinedCOwnedScalarWrite.fSym
        [C1.base, word.toNat] (Checks.initial old) =
        .ok (word.toNat, updated (Checks.initial old)
          (RefinedCOwnedScalarWriteRV64.finalSource old word)) ∧
      Relation.ReflTransGen Silmaril.RiscV.Backend.TStep
        (Silmaril.RiscV.Backend.loadState RefinedCOwnedScalarWriteRV64.space
          RefinedCOwnedScalarWriteRV64.image.code Checks.targetProgram 0
          [BitVec.ofNat 64 C1.base, word] (RefinedCOwnedScalarWriteRV64.memory old)) machine ∧
      machine.step = .stopped ∧
      ((∃ observed,
        RefinedCOwnedScalarWritePhysicalReadback.physicalView machine word.toNat (old 8).toNat = some observed ∧
        translatedEnsuresGoal observed) ↔
      (∃ observed, sourceView (RefinedCOwnedScalarWriteRV64.finalSource old word)
        word.toNat word.toNat (old 8).toNat = .ok observed ∧
        (SourceAssertion.mk .acsl (.pure translatedEnsures)).holds observed)) := by
  obtain ⟨machine, source, reached, _, stopped, physicalRead⟩ :=
    RefinedCOwnedScalarWritePhysicalReadback.source_and_physical old word
  have sourceRead := (RefinedCOwnedScalarWriteReadback.readback old word).1
  change sourceView (RefinedCOwnedScalarWriteRV64.finalSource old word)
    word.toNat word.toNat (old 8).toNat = _ at sourceRead
  refine ⟨machine, source, reached, stopped, ?_⟩
  rw [physicalRead, sourceRead]
  simpa [SourceAssertion.holds, RichFormula.holds] using translatedEnsuresGoal_correct
    (view word.toNat word.toNat word.toNat (old 8).toNat (old 8).toNat)

end GeneratedAcslOwnedUint64Write
