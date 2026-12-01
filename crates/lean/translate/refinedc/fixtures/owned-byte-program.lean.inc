-- The source fixture is authored; parsing/body correspondence remains unproved.
open Silmaril.Cerberus.Assertion.ConcreteResources

theorem generated_contract_matches_program : translatedContract = incrementContract := rfl

/-- Fresh generated AST, actual pointer call, and arbitrary disjoint resource frame. -/
theorem generated_owned_execution (ρ : Pure.Env) (locations : LocEnv) (initial : C1.Env)
    (pre : translatedContract.pre ρ locations [(locations "p" : Int)] initial.mem)
    (frame : Resources.Heap) (concrete : Realizes initial.mem frame)
    (outside : ∀ n, (locations "p", n) ∉ frame) :
    ∃ finalState,
      C1.callFn RefinedCOwnedByte.program 8 RefinedCOwnedByte.fSym
        [(locations "p" : Int)] initial = .ok (0, finalState) ∧
      translatedContract.post ρ locations finalState.mem ∧
      translatedGoal ρ ρ locations [(locations "p" : Int)] initial.mem finalState.mem ∧
      Realizes finalState.mem frame ∧ finalState.regs = initial.regs ∧
      finalState.frame = initial.frame ∧ finalState.out = initial.out ∧
      finalState.mem.sp = initial.mem.sp := by
  change ∃ finalState, _ ∧ translatedContract.post _ _ _ ∧
    translatedContract.leanGoal _ _ _ _ _ _ ∧ _
  rw [generated_contract_matches_program] at pre ⊢
  exact increment_execution ρ locations initial pre frame concrete outside

/-- Fresh output has concrete precondition witnesses for every safe input byte. -/
theorem generated_owned_nonvacuous (v w : UInt8) (safe : v.toNat < 255) :
    translatedContract.pre (fun _ => (v.toNat : Int)) (fun _ => C1.base)
      [(C1.base : Int)] (pairMemory v w) := by
  rw [generated_contract_matches_program]
  exact increment_pre_pair v w safe
