
open Silmaril.Machine Silmaril.CompCert

/-- Freshly emitted signed32 refinements hold on the value read from the actual
LIR final frame, for every safe input including negatives and signed extrema. -/
theorem generated_add1_signed_lir (n : Int) (safe : SafeIncrement n) (caller : C0.Env)
    (state : ToRegisterIR.State) (input : state (.inl 0) = BitVec.ofInt 32 n)
    (slots : Nat → Option Lir.Word) (memory : Lir.Memory) :
    ∃ frame word,
      C0.callFn RefinementContract.Checks.incrementProgram 9 AssertionExecution.Checks.xSym [n] caller =
        .ok (RefinedCProgramsSignedLir.signedResult word, caller) ∧
      Lir.execOps RefinedCProgramsLir.incrementLir (RegisterIRToLir.embed state slots) memory =
        some (frame, memory) ∧
      frame.get (.inr 4) = some word ∧ frame.slots = slots ∧
      translatedGoal (parameterEnv n) (parameterEnv n) [n]
        (RefinedCProgramsSignedLir.signedResult word) := by
  obtain ⟨frame, word, call, run, read, result, saved, _⟩ :=
    RefinedCProgramsSignedLir.add1_c0_lir n safe caller state input slots memory
  exact ⟨frame, word, call, run, read, saved, result ▸ generated_add1_goal n safe⟩
