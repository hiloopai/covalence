import ModelCheck

/-! A single authority models binding changes, membership retirement, claim
release, physical removal and erasure as distinct transitions. A guard contains a
verified, complete closure. A registered copy is readable and verified.
Transitions are serialized and atomic. The model assumes closure
verification, copy integrity and transaction durability. -/
namespace ArenaRetention

inductive Kind where
  | job
  | snapshot
  | backup
  | reader
  | head
  deriving DecidableEq

structure Guard where
  id : Nat
  kind : Kind
  closure : List Nat

inductive Membership where
  | live (object : Nat)
  | retired (object : Nat)

structure State where
  bindings : Nat → Option Nat := fun _ => none
  memberships : Nat → Option Membership := fun _ => none
  guards : List Guard := []
  copies : Nat → List Nat := fun _ => []

/-- A block belongs to a live job, snapshot, backup, reader or head closure. -/
def covered (s : State) (block : Nat) : Bool :=
  s.guards.any fun guard => guard.closure.contains block

/-- All covered blocks have at least one verified copy. -/
def Safe (s : State) : Prop :=
  ∀ block, covered s block = true → s.copies block ≠ []

def bind (s : State) (object : Nat) (version : Option Nat) : State :=
  { s with bindings := fun k => if k = object then version else s.bindings k }

def assign (s : State) (number object : Nat) : State :=
  { s with memberships := fun n =>
      if n = number then
        (s.memberships n).orElse (fun _ => some (.live object))
      else s.memberships n }

def retire (s : State) (number : Nat) : State :=
  { s with memberships := fun n =>
      if n = number then
        match s.memberships n with
        | some (.live object) => some (.retired object)
        | other => other
      else s.memberships n }

def release (s : State) (kind : Kind) (id : Nat) : State :=
  { s with guards := s.guards.filter fun guard => decide (guard.kind ≠ kind ∨ guard.id ≠ id) }

def admit (s : State) (guard : Guard) : State :=
  if guard.closure.all (fun block => !(s.copies block).isEmpty)
    then { s with guards := guard :: s.guards }
    else s

/-- Replace the current root and its own claim with a checked closure in one commit. -/
def publish (s : State) (head root : Nat) (closure : List Nat) : State :=
  if closure.all (fun block => !(s.copies block).isEmpty) && closure.contains root then
    bind (admit (release s .head head) ⟨head, .head, closure⟩) head (some root)
  else s

def copy (s : State) (block place : Nat) : State :=
  { s with copies := fun k =>
      if k = block then place :: s.copies k else s.copies k }

/-- Remove a copy only if it exists and either a verified copy remains or
no current guard covers the block. -/
def removeCopy (s : State) (block place : Nat) : State × Bool :=
  let keep := (s.copies block).filter (· != place)
  if (s.copies block).contains place && (!keep.isEmpty || !covered s block) then
    ({ s with copies := fun k => if k = block then keep else s.copies k }, true)
  else (s, false)

/-- Remove every copy of all the blocks, or of none if a guard covers any. -/
def erase (s : State) (blocks : List Nat) : State × Bool :=
  if blocks.any (covered s) then (s, false)
  else ({ s with copies := fun k => if k ∈ blocks then [] else s.copies k }, true)

theorem binding_keeps_membership_and_claims (s : State) (object : Nat) (v : Option Nat) :
    (bind s object v).memberships = s.memberships ∧ (bind s object v).guards = s.guards ∧
    (bind s object v).copies = s.copies := ⟨rfl, rfl, rfl⟩

theorem retirement_keeps_bindings_and_claims (s : State) (number : Nat) :
    (retire s number).bindings = s.bindings ∧ (retire s number).guards = s.guards ∧
    (retire s number).copies = s.copies := ⟨rfl, rfl, rfl⟩

theorem retirement_reserves_number (s : State) (number object replacement : Nat)
    (h : s.memberships number = some (.live object)) :
    (assign (retire s number) number replacement).memberships number =
      some (.retired object) := by
  simp [assign, retire, h]

theorem release_keeps_bindings_membership_and_copies (s : State) (kind : Kind) (id : Nat) :
    (release s kind id).bindings = s.bindings ∧
      (release s kind id).memberships = s.memberships ∧ (release s kind id).copies = s.copies :=
  ⟨rfl, rfl, rfl⟩

theorem release_keeps_other_guard (s : State) (kind : Kind) (id : Nat) (other : Guard)
    (different : other.kind ≠ kind ∨ other.id ≠ id) (live : other ∈ s.guards) :
    other ∈ (release s kind id).guards := by
  simp [release, live, different]

theorem release_safe (s : State) (kind : Kind) (id : Nat) (safe : Safe s) :
    Safe (release s kind id) := by
  intro block live
  obtain ⟨guard, member, covers⟩ := List.any_eq_true.mp live
  exact safe block (List.any_eq_true.mpr ⟨guard, (List.mem_filter.mp member).1, covers⟩)

theorem admit_safe (s : State) (guard : Guard) (safe : Safe s) : Safe (admit s guard) := by
  unfold admit
  split
  next checked =>
    intro block live
    simp only [covered, List.any_cons, Bool.or_eq_true] at live
    rcases live with fromNew | fromOld
    · have found := (List.all_eq_true.mp checked) block (List.contains_iff_mem.mp fromNew)
      simpa using found
    · exact safe block fromOld
  next => exact safe

theorem publish_safe (s : State) (head root : Nat) (closure : List Nat) (safe : Safe s) :
    Safe (publish s head root closure) := by
  unfold publish
  split
  · exact admit_safe _ _ (release_safe s .head head safe)
  · exact safe

theorem publish_keeps_other_guard (s : State) (head root : Nat) (closure : List Nat)
    (other : Guard) (different : other.kind ≠ .head ∨ other.id ≠ head)
    (live : other ∈ s.guards) :
    other ∈ (publish s head root closure).guards := by
  unfold publish
  split
  next checked =>
    have found : closure.all (fun block => !(s.copies block).isEmpty) = true := by
      simp only [Bool.and_eq_true] at checked
      exact checked.1
    have kept := release_keeps_other_guard s .head head other different live
    simpa only [bind, admit, release, found, ite_true, List.mem_cons] using Or.inr kept
  next => exact live

theorem copy_safe (s : State) (block place : Nat) (safe : Safe s) :
    Safe (copy s block place) := by
  intro k live
  change covered s k = true at live
  by_cases same : k = block
  · simp [copy, same]
  · simpa [copy, same] using safe k live

theorem remove_keeps_bindings_membership_and_claims (s : State) (block place : Nat) :
    (removeCopy s block place).1.bindings = s.bindings ∧
    (removeCopy s block place).1.memberships = s.memberships ∧
    (removeCopy s block place).1.guards = s.guards := by
  simp only [removeCopy]
  split <;> exact ⟨rfl, rfl, rfl⟩

theorem remove_safe (s : State) (block place : Nat) (safe : Safe s) :
    Safe (removeCopy s block place).1 := by
  simp only [removeCopy]
  split
  next allowed =>
    intro k live
    change covered s k = true at live
    by_cases same : k = block
    · subst k
      simp [live] at allowed
      simpa using allowed.2
    · simpa [same] using safe k live
  next => exact safe

theorem live_last_copy_refused (s : State) (block place : Nat)
    (live : covered s block = true) (last : s.copies block = [place]) :
    removeCopy s block place = (s, false) := by
  simp [removeCopy, last, live]

theorem erase_keeps_bindings_membership_and_claims (s : State) (blocks : List Nat) :
    (erase s blocks).1.bindings = s.bindings ∧
    (erase s blocks).1.memberships = s.memberships ∧
    (erase s blocks).1.guards = s.guards := by
  simp only [erase]
  split <;> exact ⟨rfl, rfl, rfl⟩

theorem erase_refuses_covered (s : State) (blocks : List Nat) (block : Nat)
    (member : block ∈ blocks) (live : covered s block = true) :
    erase s blocks = (s, false) := by
  have found : blocks.any (covered s) = true := List.any_eq_true.mpr ⟨block, member, live⟩
  simp [erase, found]

theorem erase_leaves_no_copy (s : State) (blocks : List Nat) (block : Nat)
    (member : block ∈ blocks) (done : (erase s blocks).2 = true) :
    (erase s blocks).1.copies block = [] := by
  unfold erase at done ⊢
  split
  next refused => simp [refused] at done
  next => simp [member]

theorem erase_keeps_other_block (s : State) (blocks : List Nat) (block : Nat)
    (other : block ∉ blocks) : (erase s blocks).1.copies block = s.copies block := by
  unfold erase
  split
  · rfl
  · simp [other]

theorem erase_safe (s : State) (blocks : List Nat) (safe : Safe s) :
    Safe (erase s blocks).1 := by
  intro block live
  have before : covered s block = true := by
    simpa only [covered, (erase_keeps_bindings_membership_and_claims s blocks).2.2] using live
  by_cases member : block ∈ blocks
  · rw [erase_refuses_covered s blocks block member before]
    exact safe block before
  · rw [erase_keeps_other_block s blocks block member]
    exact safe block before

/-- A checked destination keeps the last copy after the source is released. -/
theorem handoff_preserves_last_copy (s : State) (source dest : Guard) (block place : Nat)
    (distinct : dest.kind ≠ source.kind ∨ dest.id ≠ source.id)
    (complete : dest.closure.all (fun b => !(s.copies b).isEmpty) = true)
    (inClosure : block ∈ dest.closure) (last : s.copies block = [place]) :
    let after := release (admit s dest) source.kind source.id
    removeCopy after block place = (after, false) := by
  have admitted : dest ∈ (admit s dest).guards := by
    simp [admit, complete]
  have member := release_keeps_other_guard (admit s dest) source.kind source.id dest distinct admitted
  have live : covered (release (admit s dest) source.kind source.id) block = true :=
    List.any_eq_true.mpr ⟨dest, member, List.contains_iff_mem.mpr inClosure⟩
  apply live_last_copy_refused _ _ _ live
  simpa [release, admit, complete] using last

theorem move_preserves_snapshot_access (s : State) (block old new : Nat)
    (safe : Safe s) : Safe (removeCopy (copy s block new) block old).1 :=
  remove_safe _ _ _ (copy_safe s block new safe)

private def Kind.label : Kind → String
  | .job => "job"
  | .snapshot => "snapshot"
  | .backup => "backup"
  | .reader => "reader"
  | .head => "head"

private def scenario (name : String) (kinds : List Kind) (order : List Nat) : ModelCheck.Json :=
  let block := 1
  let place := 1
  let initial := copy {} block place
  let guarded := kinds.zipIdx.foldl (fun s (kind, id) => admit s ⟨id, kind, [block]⟩) initial
  let replay (remove : State → State × Bool) : ModelCheck.Json :=
    let (_, outcomes) := order.foldl (fun (s, seen) id =>
      let (next, removed) := remove (release s (kinds[id]?.getD .job) id)
      (next, seen ++ [removed])) (guarded, [])
    .arr (outcomes.map .bool)
  .obj [("name", .str name), ("guards", .arr (kinds.map fun kind => .str kind.label)),
    ("release", .arr (order.map .num)), ("collect", replay (removeCopy · block place)),
    ("erase", replay (erase · [block]))]

def document (_ : Nat) : ModelCheck.Json :=
  .obj [("cases", .arr [
    scenario "shared-import-first" [.job, .job] [0, 1],
    scenario "shared-import-second" [.job, .job] [1, 0],
    scenario "shared-pdf-first" [.snapshot, .snapshot] [0, 1],
    scenario "shared-pdf-second" [.snapshot, .snapshot] [1, 0],
    scenario "backup-guards" [.job, .backup] [0, 1],
    scenario "reader-guards" [.job, .reader] [0, 1]
  ])]

end ArenaRetention
