import ModelCheck

/-! The application-level state identified by a checked snapshot root. IDs and
CIDs are abstract tokens. The slot representation stores its zero-based offset
internally and exports a positive number. Physical encoding, head publication,
u64 exhaustion, CAS failures and root retention are implementation obligations. -/
namespace ScopedObjectIndex

abbrev Id := Nat
abbrev Owner := Nat
abbrev Cid := Nat

structure Slot where
  offset : Nat
  deriving DecidableEq

def Slot.number (s : Slot) := s.offset + 1

structure State where
  objects : Id → Option Cid
  members : Owner → List Id

def empty : State := ⟨fun _ => none, fun _ => []⟩

/-- Bind an object to the address of its new value in one successor. -/
def put (s : State) (id : Id) (cid : Cid) : State :=
  { s with objects := fun i => if i = id then some cid else s.objects i }

/-- Look up the object assigned to a number in this arena. -/
def identify (s : State) (a : Owner) (slot : Slot) : Option Id :=
  (s.members a)[slot.offset]?

/-- Look up an object's assigned number without allocating one. -/
def slotFor (s : State) (a : Owner) (id : Id) : Option Slot :=
  ((s.members a).idxOf? id).map Slot.mk

private def attachWith (extend : List Id → Id → List Id)
    (s : State) (a : Owner) (id : Id) : Option (State × Slot) := do
  let _ ← s.objects id
  let ids := s.members a
  if let some slot := slotFor s a id then
    return (s, slot)
  return ({s with members := fun b => if b = a then extend ids id else s.members b},
          ⟨ids.length⟩)

/-- Allocate the next number on this lineage, or return the existing number. -/
def attach (s : State) (a : Owner) (id : Id) : Option (State × Slot) :=
  attachWith (fun ids id => ids ++ [id]) s a id

/-- Follow edits and successful attachments, not sibling branches. -/
inductive Lineage : State → State → Prop where
  | here : Lineage s s
  | put : Lineage s t → Lineage s (ScopedObjectIndex.put t obj cid)
  | attach : Lineage s t → ScopedObjectIndex.attach t a obj = some (u, slot) → Lineage s u

inductive Value where
  | null
  | text (s : String)
  deriving DecidableEq

inductive Read where
  | absent
  | missing (cid : Cid)
  | found (v : Value)
  deriving DecidableEq

/-- The content reader supplies exact immutable bytes/values when available. -/
def get (s : State) (backing : Cid → Option Value) (id : Id) : Read :=
  match s.objects id with
  | none => .absent
  | some c => match backing c with
    | none => .missing c
    | some v => .found v

/-- A dangling alias is a malformed application record. A missing payload
under an otherwise valid content link is an incomplete store. -/
inductive ScopedRead where
  | unassigned
  | dangling
  | missing (cid : Cid)
  | found (id : Id) (v : Value)
  deriving DecidableEq

def resolve (s : State) (a : Owner) (slot : Slot) (backing : Cid → Option Value) : ScopedRead :=
  match identify s a slot with
  | none => .unassigned
  | some id => match get s backing id with
    | .absent => .dangling
    | .missing c => .missing c
    | .found v => .found id v

theorem positive (slot : Slot) : 0 < slot.number := Nat.zero_lt_succ _

theorem same_alias_after_put (s : State) (a : Owner) (slot : Slot) (id : Id) (c : Cid) :
    identify (put s id c) a slot = identify s a slot := rfl

/-- Every successful attachment preserves previously assigned numbers in all arenas. -/
def PreservesNumbers (allocate : State → Owner → Id → Option (State × Slot)) : Prop :=
  ∀ {s t a b incoming existing fresh old}, allocate s a incoming = some (t, fresh) →
    identify s b old = some existing → identify t b old = some existing

theorem attach_preserves_number : PreservesNumbers attach := by
  intro s t a b incoming existing fresh old ok bound
  cases ho : s.objects incoming with
  | none => simp [attach, attachWith, ho] at ok
  | some _ =>
    cases hi : slotFor s a incoming with
    | some _ =>
      simp [attach, attachWith, ho, hi] at ok
      obtain ⟨rfl, rfl⟩ := ok
      exact bound
    | none =>
      simp [attach, attachWith, ho, hi] at ok
      obtain ⟨rfl, rfl⟩ := ok
      by_cases eq : b = a
      · subst b
        have valid := (List.getElem?_eq_some_iff.mp bound).choose
        simpa [identify, List.getElem?_append_left valid] using bound
      · simpa [identify, eq] using bound

/-- Every successor on a lineage keeps the identity of an assigned number. -/
theorem lineage_preserves_number (path : Lineage s t) (bound : identify s a n = some obj) :
    identify t a n = some obj := by
  induction path with
  | here => exact bound
  | put _ ih => exact ih
  | attach _ ok ih => exact attach_preserves_number ok ih

/-- A successful attachment preserves unique object membership in each arena. -/
theorem attach_preserves_nodup {id : Id} (ok : attach s a id = some (t, n))
    (valid : ∀ b, (s.members b).Nodup) : ∀ b, (t.members b).Nodup := by
  cases ho : s.objects id with
  | none => simp [attach, attachWith, ho] at ok
  | some _ =>
    cases hi : slotFor s a id with
    | some _ =>
      simp [attach, attachWith, ho, hi] at ok
      obtain ⟨rfl, rfl⟩ := ok
      exact valid
    | none =>
      simp [attach, attachWith, ho, hi] at ok
      obtain ⟨rfl, rfl⟩ := ok
      have absent : id ∉ s.members a := by simpa [slotFor] using hi
      intro b
      by_cases eq : b = a
      · subst b
        simp [List.nodup_append, valid]
        intro x mem eq
        exact absent (eq ▸ mem)
      · simpa [eq] using valid b

/-- The number returned by an attachment identifies the requested object in its successor. -/
theorem attach_identifies {id : Id} (ok : attach s a id = some (t, n)) :
    identify t a n = some id := by
  cases ho : s.objects id with
  | none => simp [attach, attachWith, ho] at ok
  | some _ =>
    cases hi : (s.members a).idxOf? id with
    | some i =>
      simp [attach, attachWith, slotFor, ho, hi] at ok
      obtain ⟨rfl, rfl⟩ := ok
      obtain ⟨valid, hit, _⟩ := List.idxOf?_eq_some_iff.mp hi
      exact List.getElem?_eq_some_iff.mpr ⟨valid, hit⟩
    | none =>
      simp [attach, attachWith, slotFor, ho, hi] at ok
      obtain ⟨rfl, rfl⟩ := ok
      simp [identify]

/-- Attaching an object without a value fails. -/
theorem attach_of_absent {s : State} {a : Owner} {id : Id} (absent : s.objects id = none) :
    attach s a id = none := by
  simp [attach, attachWith, absent]

/-- Attaching a numbered object returns the same state and number. -/
theorem attach_of_bound {s : State} {a : Owner} {id : Id} {c : Cid} {slot : Slot}
    (present : s.objects id = some c) (bound : slotFor s a id = some slot) :
    attach s a id = some (s, slot) := by
  simp [attach, attachWith, present, bound]

/-- Attaching an unnumbered object appends it and returns the next number. -/
theorem attach_of_fresh {s : State} {a : Owner} {id : Id} {c : Cid}
    (present : s.objects id = some c) (fresh : slotFor s a id = none) :
    attach s a id = some ({ s with
        members := fun b => if b = a then s.members a ++ [id] else s.members b },
      ⟨(s.members a).length⟩) := by
  simp [attach, attachWith, present, fresh]

/-- Forward and reverse aliases agree at every state reached from empty. -/
theorem reverse_alias_agrees (path : Lineage empty s) :
    ∀ a n id, identify s a n = some id ↔ slotFor s a id = some n := by
  have valid : ∀ a, (s.members a).Nodup := by
    induction path with
    | here => simp [empty]
    | put _ ih => exact ih
    | attach _ ok ih => exact attach_preserves_nodup ok ih
  rintro a ⟨i⟩ id
  simp only [identify, slotFor, List.getElem?_eq_some_iff, Option.map_eq_some_iff,
    Slot.mk.injEq, exists_eq_right, List.idxOf?_eq_some_iff]
  constructor
  · rintro ⟨hi, hit⟩
    refine ⟨hi, hit, fun j hj other => ?_⟩
    exact (Nat.ne_of_lt hj) ((valid a).eq_of_getElem_eq _ hi (other.trans hit.symm))
  · rintro ⟨hi, hit, _⟩
    exact ⟨hi, hit⟩

theorem other_binding_after_put (s : State) (i j : Id) (c : Cid) (h : j ≠ i) :
    (put s i c).objects j = s.objects j := by simp [put, h]

/-- Under one fixed backing observation, old and successor roots resolve the
old and replacement contents of a stable identity simultaneously. -/
theorem retained_versions (s : State) (id : Id) (old new : Cid)
    (oldValue newValue : Value) (backing : Cid → Option Value)
    (bound : s.objects id = some old) (before : backing old = some oldValue)
    (after : backing new = some newValue) :
    get s backing id = .found oldValue ∧ get (put s id new) backing id = .found newValue := by
  simp [get, put, bound, before, after]

theorem resolve_replacement (s : State) (a : Owner) (slot : Slot) (id : Id) (c : Cid)
    (v : Value) (backing : Cid → Option Value) (member : identify s a slot = some id)
    (retained : backing c = some v) :
    resolve (put s id c) a slot backing = .found id v := by
  unfold resolve
  rw [same_alias_after_put, member]
  simp [get, put, retained]

theorem missing_target (s : State) (id : Id) (c : Cid) (backing : Cid → Option Value)
    (bound : s.objects id = some c) (missing : backing c = none) :
    get s backing id = .missing c := by simp [get, bound, missing]

private theorem first_numbers (extend : List Id → Id → List Id)
    (singleton : ∀ id, extend [] id = [id]) (s : State) (a : Owner) (i j : Id) (c d : Cid)
    (unassigned : s.members a = []) (left : s.objects i = some c) (right : s.objects j = some d) :
    (attachWith extend s a i).map (fun p => (p.2.number, identify p.1 a p.2)) = some (1, some i) ∧
    (attachWith extend s a j).map (fun p => (p.2.number, identify p.1 a p.2)) = some (1, some j) := by
  simp [attachWith, slotFor, left, right, unassigned, Slot.number, identify, singleton]

/-- Two detached proposals can spend the same fresh number on different IDs. -/
theorem competing_first_numbers (s : State) (a : Owner) (i j : Id) (c d : Cid)
    (unassigned : s.members a = []) (left : s.objects i = some c) (right : s.objects j = some d) :
    (attach s a i).map (fun p => (p.2.number, identify p.1 a p.2)) = some (1, some i) ∧
    (attach s a j).map (fun p => (p.2.number, identify p.1 a p.2)) = some (1, some j) :=
  first_numbers _ (fun _ => rfl) s a i j c d unassigned left right

private def reversingAttach := attachWith (fun ids id => ids.reverse ++ [id])

/-- The only old law that uses `attach` also holds for the reversing allocator. -/
theorem reversing_attach_passes_first_numbers (s : State) (a : Owner) (i j : Id) (c d : Cid)
    (unassigned : s.members a = []) (left : s.objects i = some c) (right : s.objects j = some d) :
    (reversingAttach s a i).map (fun p => (p.2.number, identify p.1 a p.2)) = some (1, some i) ∧
    (reversingAttach s a j).map (fun p => (p.2.number, identify p.1 a p.2)) = some (1, some j) :=
  first_numbers _ (fun _ => rfl) s a i j c d unassigned left right

/-- Reversing the existing members before each append changes #1 from ID 1 to ID 2. -/
theorem reversing_attach_breaks_stability : ¬ PreservesNumbers reversingAttach := by
  let base := put (put (put empty 1 7) 2 8) 3 9
  let first := ((reversingAttach base 11 1).map Prod.fst).getD empty
  let before := ((reversingAttach first 11 2).map Prod.fst).getD empty
  let after := ((reversingAttach before 11 3).map Prod.fst).getD empty
  intro stable
  have changed : identify after 11 ⟨0⟩ = some 1 := stable (fresh := ⟨2⟩) (a := 11)
    (incoming := 3) (s := before) rfl rfl
  change some 2 = some 1 at changed
  contradiction

private def showRead : Read → ModelCheck.Json
  | .absent => .str "absent"
  | .missing _ => .str "missing"
  | .found .null => .obj [("found", .null)]
  | .found (.text s) => .obj [("found", .str s)]

/-- The Rust integration test replays these branch and lookup observations. -/
def document (_ : Nat) : ModelCheck.Json := _root_.Id.run do
  let s := put (put empty 1 7) 2 8
  let backing : Cid → Option Value := fun c => match c with
    | 7 => some .null | 8 => some (.text "done") | _ => none
  let some (l, first) := attach s 11 1 | return .null
  let some (r, contested) := attach s 11 2 | return .null
  let some (both, second) := attach l 11 2 | return .null
  let some (also, other) := attach both 12 2 | return .null
  let some (_, retried) := attach also 11 2 | return .null
  let some (three, third) := attach (put also 3 9) 11 3 | return .null
  let idAt := fun (x : State) (a : Owner) (n : Slot) =>
    ((identify x a n).map ModelCheck.Json.num).getD .null
  let numberFor := fun (x : State) (a : Owner) (id : Id) =>
    ((slotFor x a id).map fun n => ModelCheck.Json.num n.number).getD .null
  return .obj [
    ("assigned", .arr ([first, contested, second, other, retried].map fun n => .num n.number)),
     ("identities", .arr [idAt s 11 first, idAt l 11 first, idAt r 11 contested,
                           idAt also 11 second, idAt also 12 other]),
    ("third_attachment", .obj [
      ("assigned", .num third.number),
      ("before", .arr [idAt also 11 first, idAt also 11 second]),
      ("after", .arr [idAt three 11 first, idAt three 11 second, idAt three 11 third]),
      ("reverse", .arr ([1, 2, 3].map (numberFor three 11)))]),
    ("reads", .arr ([get also backing 1, get (put also 1 8) backing 1, get also backing 9].map showRead)),
    ("incomplete", showRead (get also (fun _ => none) 1))]
end ScopedObjectIndex
