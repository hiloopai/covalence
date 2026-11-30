import ModelCheck

/-!
# Git file score v1

One cache is scoped to a fixed module, ABI, runtime configuration and fuel
budget. Every miss starts with zeroed memory, no imports and only the two
byte strings below. The host does not expose commit, mode, size or the rest
of the blob. This model uses one abstract fuel unit per visited byte plus
one for return. It is not Wasmtime's instruction meter.
-/

namespace GitFileFilter

structure Input where
  path : List Nat
  headBytes : List Nat

def cacheKey (input : Input) : List Nat × List Nat := (input.path, input.headBytes)

def observable (input : Input) : List Nat × Nat × List Nat × Nat :=
  (input.path, input.path.length, input.headBytes, input.headBytes.length)

theorem key_sound {a b : Input} (h : cacheKey a = cacheKey b) : observable a = observable b := by
  cases a
  cases b
  simp [cacheKey] at h
  rcases h with ⟨rfl, rfl⟩
  rfl

def stepName (first : Option Nat) (byte : Nat) : Option Nat :=
  if byte == 47 then none else first.or (some byte)

def score (input : Input) : Nat :=
  2 * (input.headBytes.filter (· == 10)).length +
    if input.path.foldl stepName none == some 101 then 1 else 0

def cost (input : Input) : Nat := input.path.length + input.headBytes.length + 1

inductive Runs (input : Input) (fuel : Nat) : Option Nat → Prop where
  | success (enough : cost input ≤ fuel) : Runs input fuel (some (score input))
  | exhausted (short : fuel < cost input) : Runs input fuel none

theorem fuel_deterministic {input fuel x y}
    (hx : Runs input fuel x) (hy : Runs input fuel y) : x = y := by
  cases hx <;> cases hy <;> first | rfl | omega

theorem fuel_more {input fuel more value} (h : Runs input fuel (some value))
    (extra : fuel ≤ more) : Runs input more (some value) := by
  cases h with
  | success enough => exact Runs.success (Nat.le_trans enough extra)

theorem cache_replay {a b fuel value} (h : cacheKey a = cacheKey b) (run : Runs a fuel value) :
    Runs b fuel value := by
  cases a
  cases b
  simp [cacheKey] at h
  rcases h with ⟨rfl, rfl⟩
  exact run

def run (input : Input) (fuel : Nat) : Option Nat :=
  if cost input ≤ fuel then some (score input) else none

theorem run_spec (input : Input) (fuel : Nat) : Runs input fuel (run input fuel) := by
  simp only [run]
  split
  · exact Runs.success (by assumption)
  · exact Runs.exhausted (by omega)

open ModelCheck.Json in
def trial (input : Input) (fuel : Nat) : ModelCheck.Json :=
  obj [("fuel", num fuel), ("result", (run input fuel).elim .null num)]

open ModelCheck.Json in
def row (input : Input) : ModelCheck.Json :=
  obj [("path", arr (input.path.map num)), ("prefix", arr (input.headBytes.map num)),
    ("abstract_cost", num (cost input)), ("score", num (score input)),
    ("abstract_fuel_trials", arr ([cost input - 1, cost input, cost input + 1].map (trial input)))]

open ModelCheck.Json in
def document (_ : Nat) : ModelCheck.Json :=
  obj [("schema", num 1), ("rows", arr ([
      ⟨[100,47,101], [10,0,10]⟩, ⟨[100,47,102], [10,0,10]⟩,
      ⟨[100,47,101], [10,0,10]⟩, ⟨[100,47,101], [0,0,10]⟩,
      ⟨[255,47,101,47,128], []⟩, ⟨[], []⟩, ⟨[101,47], [10]⟩
    ].map row))]

end GitFileFilter
