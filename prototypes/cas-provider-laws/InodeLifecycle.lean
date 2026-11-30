import ModelCheck

/-!
# Immutable FUSE inode lifecycle

One non-root slot, with names represented by natural numbers. The root is
permanent and is not a candidate for recycling. A free list and path index
in the implementation select which slot receives a lookup; this model starts
after that selection. Counts are natural numbers; Rust rejects count overflow.
-/

namespace CasInode

structure Slot where
  name : Option Nat := none
  generation : Nat := 0
  lookups : Nat := 0
  opens : Nat := 0
  deriving Repr

inductive Request where
  | lookup (name : Nat)
  | forget (count : Nat)
  | open (generation : Nat)
  | close
  deriving Repr

def maxGeneration : Nat := 2^64 - 1

def reap (s : Slot) : Slot :=
  if s.lookups = 0 ∧ s.opens = 0 then { s with name := none } else s

def step (s : Slot) : Request → Slot
  | .lookup name =>
    match s.name with
    | some current =>
      if current = name then { s with lookups := s.lookups + 1 } else s
    | none =>
      if s.generation < maxGeneration then
        { name := some name, generation := s.generation + 1, lookups := 1, opens := 0 }
      else s
  | .forget count => reap { s with lookups := s.lookups - count }
  | .open generation =>
    if s.name.isSome ∧ generation = s.generation then { s with opens := s.opens + 1 } else s
  | .close => reap { s with opens := s.opens - 1 }

def Referenced (s : Slot) : Prop := 0 < s.lookups ∨ 0 < s.opens

def WellFormed (s : Slot) : Prop := s.name.isSome ↔ Referenced s

theorem emptyWellFormed : WellFormed {} := by simp [WellFormed, Referenced]

theorem reapPreserves (s : Slot) (h : Referenced s → s.name.isSome) : WellFormed (reap s) := by
  by_cases zero : s.lookups = 0 ∧ s.opens = 0
  · simp [reap, zero, WellFormed, Referenced]
  · simp only [reap, ite_eq_right zero, WellFormed]
    refine ⟨fun _ => ?_, h⟩
    unfold Referenced
    omega

theorem stepPreserves (s : Slot) (h : WellFormed s) (r : Request) : WellFormed (step s r) := by
  cases r with
  | lookup name =>
    simp only [step]
    split
    · split <;> simp_all [WellFormed, Referenced]
    · split <;> simp_all [WellFormed, Referenced]
  | forget count =>
    apply reapPreserves
    simp only [Referenced]
    intro live
    apply h.mpr
    unfold Referenced
    omega
  | «open» generation =>
    simp only [step]
    split <;> simp_all [WellFormed, Referenced]
  | close =>
    apply reapPreserves
    simp only [Referenced]
    intro live
    apply h.mpr
    unfold Referenced
    omega

theorem generationMonotonic (s : Slot) (r : Request) : s.generation ≤ (step s r).generation := by
  cases r <;> simp only [step, reap] <;> split <;> (try split) <;> simp

theorem noReuseWhileReferenced (s : Slot) (valid : WellFormed s) (live : Referenced s)
    (r : Request) : (step s r).generation = s.generation := by
  have allocated := valid.mpr live
  cases r <;> simp only [step, reap] <;> split <;> simp_all <;> split <;> simp

theorem noRetargetWhileReferenced (s : Slot) (valid : WellFormed s) (live : Referenced s)
    (r : Request) : (step s r).name = s.name ∨ (step s r).name = none := by
  have allocated := valid.mpr live
  cases r <;> simp only [step, reap] <;> split <;> simp_all <;> split <;> simp_all

theorem useOfStaleGenerationDoesNotOpen (s : Slot) (old : Nat)
    (stale : old ≠ s.generation) : step s (.open old) = s := by
  simp [step, stale]

theorem reuseStrictlyIncreases (s : Slot) (unallocated : s.name = none) (name : Nat)
    (allocated : (step s (.lookup name)).name = some name) :
    s.generation < (step s (.lookup name)).generation := by
  simp [step, unallocated] at allocated ⊢
  by_cases h : s.generation < maxGeneration <;> simp_all

theorem generationExhaustionRetires (s : Slot) (unallocated : s.name = none)
    (exhausted : s.generation = maxGeneration) (name : Nat) : step s (.lookup name) = s := by
  simp [step, unallocated, exhausted]

namespace Vectors

open ModelCheck (Json)

private def row (request : Request) (state : Slot) : Json :=
  let (op, arg) := match request with
    | .lookup name => ("lookup", name)
    | .forget count => ("forget", count)
    | .open generation => ("open", generation)
    | .close => ("close", 0)
  .obj [("op", .str op), ("arg", .num arg),
    ("name", .num (state.name.getD 0)), ("lookups", .num state.lookups),
    ("opens", .num state.opens), ("generation", .num state.generation)]

private def trace (state : Slot) : List Request → List Json
  | [] => []
  | request :: rest =>
    let next := step state request
    row request next :: trace next rest

def document (_ : Nat) : Json := .arr (trace {} [
  .forget 1, .lookup 1, .lookup 1, .open 1, .lookup 2, .forget 1, .forget 99,
  .lookup 2, .lookup 1, .close, .lookup 2, .forget 1, .lookup 2, .open 1, .open 2,
  .close, .forget 1, .lookup 1, .open 3, .forget 1, .close ])

end Vectors
end CasInode
