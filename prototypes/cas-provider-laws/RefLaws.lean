import Init

/-!
# Named reference laws

A single authority stores named references to opaque roots. Each name's
version is the authority epoch and a per-name generation. Initially a missing
name has generation zero. Deletion clears the root but retains the incremented
generation, so a deleted name is distinguishable from a never-written name.

A batch contains at most one command per name, including check-only commands.
Every command compares its expected version against the same input state.
Success applies all writes at once, including writes that reuse a root.
Rejection leaves the entire state unchanged.

This sequential model does not prove database isolation or service refinement.
It omits epoch transitions, counter overflow, authorization, leases, seals,
pins, events, receipts, replay, and durability.
-/

set_option autoImplicit false
set_option linter.missingDocs true

namespace RefLaws

/-- An opaque reference name, compared by exact equality. -/
abbrev Name := String

/-- An opaque root label whose contents the model does not inspect. -/
abbrev Root := Nat

/-- A version compared only at the name for which it was read. -/
structure Version where
  /-- The authority's epoch. -/
  epoch : Nat
  /-- The name's counter within that epoch. -/
  generation : Nat
  deriving DecidableEq

/-- The root and persistent generation stored at one name. -/
structure Cell where
  /-- The root, or `none` for a missing or deleted name. -/
  root : Option Root
  /-- The generation, which survives deletion. -/
  generation : Nat
  deriving DecidableEq

/-- The named-reference state of one authority. -/
structure State where
  /-- The current epoch, fixed by every modeled step. -/
  epoch : Nat
  /-- The cell of each name, including missing names. -/
  cell : Name → Cell

/-- Start an epoch with all names missing at generation zero. -/
def State.empty (epoch : Nat) : State := ⟨epoch, fun _ => ⟨none, 0⟩⟩

/-- Read a name's version even when it has no root. -/
def State.version (state : State) (name : Name) : Version :=
  ⟨state.epoch, (state.cell name).generation⟩

/-- The effect of a command after its version check passes. -/
inductive Action where
  /-- Check the expected version without changing the cell. -/
  | check
  /-- Install a root and increment the generation. -/
  | setRoot (root : Root)
  /-- Clear the root and increment the generation. -/
  | delete

/-- A version precondition and action for one name. -/
structure Command where
  /-- The name to compare and optionally write. -/
  name : Name
  /-- The required version of that name in the input state. -/
  expected : Version
  /-- The effect of the command if the batch succeeds. -/
  action : Action

/-- Apply one action to a cell without performing a version check. -/
def Action.apply (action : Action) (cell : Cell) : Cell :=
  match action with
  | .check => cell
  | .setRoot root => ⟨some root, cell.generation + 1⟩
  | .delete => ⟨none, cell.generation + 1⟩

/-- A batch is ready exactly when its names are unique and all versions match. -/
def Ready (state : State) (batch : List Command) : Prop :=
  (batch.map Command.name).Nodup ∧
  ∀ command ∈ batch, command.expected = state.version command.name

private instance (state : State) (batch : List Command) : Decidable (Ready state batch) :=
  decidable_of_iff ((batch.map Command.name).Nodup ∧
    batch.all (fun command => decide (command.expected = state.version command.name)) = true)
    (by simp [Ready])

private def next (before : State) (batch : List Command) : State :=
  ⟨before.epoch, fun name =>
    match batch.find? (fun command => command.name == name) with
    | none => before.cell name
    | some command => command.action.apply (before.cell name)⟩

/-- Return the complete new state on success, or `none` on rejection. -/
def commit (before : State) (batch : List Command) : Option State :=
  if Ready before batch then some (next before batch) else none

/-- Attempt a batch, retaining the input state on rejection. -/
def attempt (before : State) (batch : List Command) : State :=
  (commit before batch).getD before

/-- A batch has a successor exactly when its names are unique and every version matches. -/
theorem commit_succeeds_iff (before : State) (batch : List Command) :
    (∃ after, commit before batch = some after) ↔ Ready before batch := by
  by_cases ready : Ready before batch <;> simp [commit, ready]

/-- A rejected batch leaves the entire state unchanged. -/
theorem rejected_unchanged {before : State} {batch : List Command}
    (rejected : ¬ Ready before batch) : attempt before batch = before := by
  simp [attempt, commit, rejected]

private theorem after_eq_next {before after : State} {batch : List Command}
    (committed : commit before batch = some after) : after = next before batch := by
  have ready := (commit_succeeds_iff before batch).mp ⟨after, committed⟩
  exact (Option.some.inj (by simpa [commit, ready] using committed)).symm

private theorem find_command {batch : List Command} {command : Command}
    (unique : (batch.map Command.name).Nodup) (member : command ∈ batch) :
    batch.find? (fun entry => entry.name == command.name) = some command := by
  induction batch with
  | nil => simp at member
  | cons head tail ih =>
    rw [List.map_cons, List.nodup_cons] at unique
    rcases List.mem_cons.mp member with equal | member
    · subst head
      simp [List.find?]
    · have distinct : head.name ≠ command.name := fun equal =>
        unique.1 (equal.symm ▸ List.mem_map_of_mem member)
      simp [List.find?, beq_eq_false_iff_ne.mpr distinct, ih unique.2 member]

/-- Success applies every command to its own cell in the common input state. -/
theorem committed_cell {before after : State} {batch : List Command} {command : Command}
    (committed : commit before batch = some after) (member : command ∈ batch) :
    after.cell command.name = command.action.apply (before.cell command.name) := by
  have ready := (commit_succeeds_iff before batch).mp ⟨after, committed⟩
  simp [after_eq_next committed, next, find_command ready.1 member]

/-- Success leaves every unmentioned name unchanged. -/
theorem unmentioned_cell {before after : State} {batch : List Command} {name : Name}
    (committed : commit before batch = some after) (unmentioned : name ∉ batch.map Command.name) :
    after.cell name = before.cell name := by
  have missing : batch.find? (fun command => command.name == name) = none := by
    apply List.find?_eq_none.mpr
    intro command member equal
    exact unmentioned ((beq_iff_eq.mp equal) ▸ List.mem_map_of_mem member)
  simp [after_eq_next committed, next, missing]

/-- A mismatched version on any one command rejects the whole batch. -/
theorem mismatch_rejects {before : State} {batch : List Command} {command : Command}
    (member : command ∈ batch) (mismatch : command.expected ≠ before.version command.name) :
    commit before batch = none := by
  have rejected : ¬ Ready before batch := fun ready => mismatch (ready.2 command member)
  simp [commit, rejected]

/-- A successful write increments the name's generation exactly once. -/
theorem write_increments {before after : State} {batch : List Command} {command : Command}
    (committed : commit before batch = some after) (member : command ∈ batch)
    (write : command.action ≠ .check) :
    (after.cell command.name).generation = (before.cell command.name).generation + 1 := by
  rw [committed_cell committed member]
  cases action : command.action with
  | check => exact False.elim (write action)
  | setRoot | delete => rfl

/-- An attempted batch preserves the authority epoch. -/
theorem attempt_epoch (before : State) (batch : List Command) :
    (attempt before batch).epoch = before.epoch := by
  by_cases ready : Ready before batch <;> simp [attempt, commit, ready, next]

/-- An attempted batch never decreases any generation. -/
theorem attempt_generation_mono (before : State) (batch : List Command) (name : Name) :
    (before.cell name).generation ≤ ((attempt before batch).cell name).generation := by
  by_cases ready : Ready before batch
  · simp only [attempt, commit, ite_eq_left ready, Option.getD_some, next]
    split
    · exact Nat.le_refl _
    · rename_i command _
      cases command.action <;> simp [Action.apply, Nat.le_succ]
  · simp [rejected_unchanged ready]

/-- A finite history of attempted batches, including rejected attempts. -/
inductive Reaches (first : State) : State → Prop where
  /-- The empty history leaves the initial state unchanged. -/
  | refl : Reaches first first
  /-- Extend a history with one attempted batch. -/
  | step {before : State} (history : Reaches first before) (batch : List Command) :
      Reaches first (attempt before batch)

/-- All states reached by a history stay in the initial epoch. -/
theorem history_epoch {first last : State} (history : Reaches first last) :
    last.epoch = first.epoch := by
  induction history with
  | refl => rfl
  | step _ batch ih => rw [attempt_epoch, ih]

/-- No reachable history decreases a name's generation. -/
theorem history_generation_mono {first last : State} (history : Reaches first last) (name : Name) :
    (first.cell name).generation ≤ (last.cell name).generation := by
  induction history with
  | refl => exact Nat.le_refl _
  | step _ batch ih => exact Nat.le_trans ih (attempt_generation_mono _ batch name)

/-- After a successful write, the old version cannot pass any later check at that name. -/
theorem old_version_rejected {before after later : State} {batch retry : List Command}
    {write check : Command} (committed : commit before batch = some after) (written : write ∈ batch)
    (mutates : write.action ≠ .check) (history : Reaches after later) (checked : check ∈ retry)
    (same : check.name = write.name) (old : check.expected = before.version write.name) :
    commit later retry = none := by
  apply mismatch_rejects checked
  intro equal
  have strict : (before.cell write.name).generation < (after.cell write.name).generation := by
    rw [write_increments committed written mutates]
    exact Nat.lt_succ_self _
  have versions : before.version write.name = later.version write.name := by
    rw [← old, equal, same]
  have generations := congrArg Version.generation versions
  exact Nat.ne_of_lt (Nat.lt_of_lt_of_le strict (history_generation_mono history write.name))
    generations

/-- A token from a different epoch is rejected even when its generation matches. -/
theorem wrong_epoch_rejected {before : State} {batch : List Command} {command : Command}
    (member : command ∈ batch) (wrong : command.expected.epoch ≠ before.epoch) :
    commit before batch = none :=
  mismatch_rejects member (fun equal => wrong (congrArg Version.epoch equal))

example :
    let empty := State.empty 11
    let before := attempt empty [⟨"main", ⟨11, 0⟩, .setRoot 5⟩, ⟨"other", ⟨11, 0⟩, .setRoot 9⟩]
    let deleted := attempt before [⟨"main", ⟨11, 1⟩, .delete⟩]
    let recreated := attempt deleted [⟨"main", ⟨11, 2⟩, .setRoot 5⟩]
    let stale : List Command := [⟨"other", ⟨11, 1⟩, .setRoot 8⟩, ⟨"main", ⟨11, 1⟩, .check⟩]
    let neverWritten : List Command := [⟨"main", ⟨11, 0⟩, .setRoot 7⟩]
    before.cell "main" = ⟨some 5, 1⟩ ∧
    before.cell "other" = ⟨some 9, 1⟩ ∧
    deleted.cell "main" = ⟨none, 2⟩ ∧
    (commit deleted neverWritten).isNone = true ∧
    recreated.cell "main" = ⟨some 5, 3⟩ ∧
    (commit recreated stale).isNone = true ∧
    (attempt recreated stale).cell "other" = ⟨some 9, 1⟩ := by
  decide

end RefLaws
