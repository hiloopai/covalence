import ModelCheck

/-! # Local mount observation cache

One key stands for a name (including verified absence), inode attribute, or
checked basis interval. `current` is its uncached observation. The live mutex
serializes cache publication and change. An immutable basis read can run
outside the mutex and install its result only if its observation is still
current. The mount checks its live grant before publishing a reply.
The model does not establish SQLite atomicity or Linux request dispatch.
-/

namespace MountCache

/-- One observation under the live workspace lock. -/
structure State (α : Type) where
  current : α
  memo : Option α := none

/-- A hit must equal the current observation, even for a negative name. -/
def Sound (s : State α) : Prop := ∀ a, s.memo = some a → a = s.current

/-- Only a completed, checked observation may fill a cache line. -/
def fill (s : State α) : State α := { s with memo := some s.current }

/-- A touched key, batch apply, capture or fold discards even a cached absence. -/
def change (next : α) : State α := ⟨next, none⟩

/-- Ordinary edits leave observations for unaffected keys available. -/
def edit (s : State α) (touched : Bool) (next : α) : State α :=
  if touched then change next else { s with current := next }

/-- A denied request cannot consult the memo. -/
def observe (live : Bool) (s : State α) : Option α :=
  if live then some (s.memo.getD s.current) else none

theorem fill_sound (s : State α) : Sound (fill s) := by
  intro a h; simpa [fill] using h.symm

theorem change_sound (a : α) : Sound (change a) := by simp [Sound, change]

theorem edit_sound (s : State α) (h : Sound s) (touched : Bool) (next : α)
    (unchanged : touched = false → next = s.current) : Sound (edit s touched next) := by
  cases touched
  · simpa [edit, unchanged rfl] using h
  · simpa [edit] using change_sound next

theorem observe_refines (s : State α) (h : Sound s) (live : Bool) :
    observe live s = (if live then some s.current else none) := by
  cases e : s.memo with
  | none => simp [observe, e]
  | some a => simp [observe, e, h a e]

/-- Sequential same-size edit, snapshot, remove and reattach replay fixture. -/
def document (_ : Nat) : ModelCheck.Json := Id.run do
  let mut s : State (Option String) := change (some "A")
  let mut rows := #[]
  for (op, touched, next) in [("warm", false, some "A"), ("unrelated edit", false, some "A"),
      ("write", true, some "B"), ("cut", true, some "B"), ("remove", true, none),
      ("warm-negative", false, none), ("attach", true, some "C")] do
    s := edit s touched next
    let out := (observe true s).join
    rows := rows.push (.obj [("op", .str op), ("expected", out.elim .null .str)])
    s := fill s
  return .arr rows.toList

end MountCache
