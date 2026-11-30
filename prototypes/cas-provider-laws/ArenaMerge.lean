import ObjectIndex

/-! Logical row and alias laws of `vc.cov.object-merge.v1`. CIDs are tokens;
checked Prolly traversal, ancestry, bytes, policy lookup and retention are not
proved by this model. `FieldResult` abstracts the outcome of field evaluation;
CID equality and an absent side can decide a row without it. -/
namespace ArenaMerge
open ScopedObjectIndex (State Owner Slot attach identify)

abbrev Binding := Option Nat

inductive FieldResult where
  | incompatible
  | combined (value : Binding)
  | missing (blocks : List Nat)
  deriving DecidableEq

inductive Row where
  | clean (value : Binding)
  | conflict (base left right : Binding)
  | pending (draft : Binding) (blocks : List Nat)
  deriving DecidableEq

def mergeRow (base left right : Binding) (fields : FieldResult) : Row :=
  if left = right ∨ right = base then .clean left
  else if left = base then .clean right
  else if left = none ∨ right = none then .conflict base left right
  else match fields with
    | .incompatible => .conflict base left right
    | .combined value => .clean value
    | .missing blocks => .pending left blocks

/-- Independent logical cases for a row, including absence as a binding. -/
inductive Choice (base left right : Binding) (fields : FieldResult) : Row → Prop where
  | takeLeft : left = right ∨ right = base → Choice base left right fields (.clean left)
  | takeRight : left ≠ right → right ≠ base → left = base →
      Choice base left right fields (.clean right)
  | disagree : left ≠ right → right ≠ base → left ≠ base →
      (left = none ∨ right = none ∨ fields = .incompatible) →
      Choice base left right fields (.conflict base left right)
  | combine : left ≠ right → right ≠ base → left ≠ base → left ≠ none → right ≠ none →
      fields = .combined value → Choice base left right fields (.clean value)
  | pending : left ≠ right → right ≠ base → left ≠ base → left ≠ none → right ≠ none →
      fields = .missing blocks → Choice base left right fields (.pending left blocks)

theorem choice_matches (h : Choice b l r f out) : mergeRow b l r f = out := by
  cases h with
  | takeLeft h => simp [mergeRow, h]
  | takeRight lr rb lb =>
    have notFirst : ¬(_ ∨ _) := fun h => h.elim lr rb
    simp only [mergeRow.eq_def, ite_eq_right notFirst, ite_eq_left lb]
  | disagree lr rb lb rule =>
    by_cases absent : l = none ∨ r = none
    · simp [mergeRow, lr, rb, lb, absent]
    · have incompatible : f = .incompatible := by
        rcases rule with left | right | incompatible
        · exact False.elim (absent (.inl left))
        · exact False.elim (absent (.inr right))
        · exact incompatible
      simp [mergeRow, lr, rb, lb, absent, incompatible]
  | combine lr rb lb lp rp rule => simp [mergeRow, lr, rb, lb, lp, rp, rule]
  | pending lr rb lb lp rp rule => simp [mergeRow, lr, rb, lb, lp, rp, rule]

/-- Two resolutions adhering to the same pinned inputs and rule cannot differ. -/
theorem deterministic (a : Choice b l r f x) (c : Choice b l r f y) : x = y :=
  (choice_matches a).symm.trans (choice_matches c)

theorem manual_conflicts_iff : mergeRow b l r .incompatible = .conflict b l r ↔
    l ≠ r ∧ r ≠ b ∧ l ≠ b := by
  by_cases h : l = r ∨ r = b
  · rw [mergeRow.eq_def, ite_eq_left h]
    constructor
    · intro impossible
      cases impossible
    · rintro ⟨lr, rb, _⟩
      exact False.elim (h.elim lr rb)
  · rw [mergeRow.eq_def, ite_eq_right h]
    have ⟨lr, rb⟩ := not_or.mp h
    by_cases lb : l = b
    · rw [ite_eq_left lb]
      simp [lb]
    · by_cases absent : l = none ∨ r = none <;> simp [lb, lr, rb, absent]

/-- Once the bindings disagree, deletion decides the conflict for any field outcome. -/
theorem delete_edit_conflicts (lr : l ≠ r) (rb : r ≠ b) (lb : l ≠ b)
    (absent : l = none ∨ r = none) : mergeRow b l r f = .conflict b l r := by
  simp [mergeRow, lr, rb, lb, absent]

theorem missing_not_conflict (lr : l ≠ r) (rb : r ≠ b) (lb : l ≠ b)
    (lp : l ≠ none) (rp : r ≠ none) :
    mergeRow b l r (.missing blocks) = .pending l blocks := by
  simp [mergeRow, lr, rb, lb, lp, rp]

/-- A checked non-map proves incompatibility even if another operand is missing. -/
def classifyFields (observedNonMap : Bool) (otherwise : FieldResult) : FieldResult :=
  if observedNonMap then .incompatible else otherwise

theorem non_map_conflicts (lr : l ≠ r) (rb : r ≠ b) (lb : l ≠ b) :
    mergeRow b l r (classifyFields true f) = .conflict b l r :=
  manual_conflicts_iff.mpr ⟨lr, rb, lb⟩

inductive RelationLeaf where
  | readable
  | missing
  | denied
  deriving DecidableEq

/-- An absent-pair lookup in a one-leaf relation map. A cached decode can save
decoding, but not a backing GET. The result counts GETs, then decodes. -/
def absentPair (decodeCached : Bool) (backing : RelationLeaf) : RelationLeaf × Nat × Nat :=
  match backing with
  | .readable => (.readable, 1, if decodeCached then 0 else 1)
  | .missing => (.missing, 1, 0)
  | .denied => (.denied, 1, 0)

theorem absent_pair_checks_backing (cached : Bool) (backing : RelationLeaf) :
    (absentPair cached backing).1 = backing ∧ (absentPair cached backing).2.1 = 1 := by
  cases backing <;> exact ⟨rfl, rfl⟩

structure Evidence where
  base : Nat
  parents : Nat × Nat
  policy : Nat
  policyVersion : Nat
  rows : List Row

def record (base left right policy : Nat) (rows : List Row) : Evidence :=
  ⟨base, (left, right), policy, 1, rows⟩

theorem pins_recorded : (record b l r p rows).base = b ∧
    (record b l r p rows).parents = (l, r) ∧ (record b l r p rows).policy = p ∧
    (record b l r p rows).policyVersion = 1 := ⟨rfl, rfl, rfl, rfl⟩

def replay (s : State) (a : Owner) (id : ScopedObjectIndex.Id) (source : Slot) :
    Option (State × Slot × Option (Slot × Slot)) := do
  let (s', to) ← attach s a id
  return (s', to, if source = to then none else some (source, to))

theorem exact_remap (h : replay s a object source = some (t, to, report)) :
    (report = none ↔ source = to) ∧ (source ≠ to → report = some (source, to)) := by
  unfold replay at h
  cases ok : attach s a object with
  | none => simp [ok] at h
  | some pair =>
    rcases pair with ⟨state, slot⟩
    simp [ok] at h
    obtain ⟨rfl, rfl, rfl⟩ := h
    by_cases eq : source = slot <;> simp [eq]

theorem first_parent_preserved (h : replay s a object source = some (t, to, report))
    (bound : identify s b old = some existing) : identify t b old = some existing := by
  unfold replay at h
  cases ok : attach s a object with
  | none => simp [ok] at h
  | some pair =>
    rcases pair with ⟨state, slot⟩
    simp [ok] at h
    obtain ⟨rfl, rfl, _⟩ := h
    exact ScopedObjectIndex.attach_preserves_number ok bound

theorem remap_preserves_identity (h : replay s a object source = some (t, to, report)) :
    identify t a to = some object := by
  unfold replay at h
  cases ok : attach s a object with
  | none => simp [ok] at h
  | some pair =>
    rcases pair with ⟨state, slot⟩
    simp [ok] at h
    obtain ⟨rfl, rfl, _⟩ := h
    exact ScopedObjectIndex.attach_identifies ok

private def binding (v : Binding) : ModelCheck.Json := (v.map .num).getD .null

private def row (v : Row) : ModelCheck.Json := match v with
  | .clean value => .obj [("value", binding value)]
  | .conflict b l r => .obj [("conflict", .arr ([b,l,r].map binding))]
  | .pending draft blocks => .obj [("draft", binding draft), ("missing", .arr (blocks.map .num))]

private def absence (cached : Bool) (backing : RelationLeaf) : ModelCheck.Json :=
  let (answer, gets, _) := absentPair cached backing
  let status := match answer with
    | .readable => "absent"
    | .missing => "missing"
    | .denied => "denied"
  .obj [("status", .str status), ("gets", .num gets)]

def document (_ : Nat) : ModelCheck.Json := _root_.Id.run do
  let cases : List (Binding × Binding × Binding) :=
    [(none, some 2, some 2), (some 1, some 1, some 2), (some 1, some 2, some 1),
     (some 1, none, some 2), (none, some 2, some 3), (some 1, none, none)]
  let roots := record 10 11 12 20 []
  let base := ScopedObjectIndex.put (ScopedObjectIndex.put ScopedObjectIndex.empty 1 101) 2 102
  let some (left, _) := attach base 13 1 | return .null
  let some (right, fromTwo) := attach base 13 2 | return .null
  let some (_, fromOne) := attach right 13 1 | return .null
  let some (merged, two, remapTwo) := replay left 13 2 fromTwo | return .null
  let some (_, one, remapOne) := replay merged 13 1 fromOne | return .null
  let remap (id : Nat) (r : Option (Slot × Slot)) :=
    r.map fun (a,b) => ModelCheck.Json.arr [.num id, .num a.number, .num b.number]
  return .obj [
    ("pins", .arr [.num roots.base, .num roots.parents.1, .num roots.parents.2,
      .num roots.policy, .num roots.policyVersion]),
    ("aliases", .arr [.num one.number, .num two.number]),
    ("remaps", .arr ([remap 2 remapTwo, remap 1 remapOne].filterMap id)),
    ("pending", row (mergeRow (some 1) (some 2) (some 3) (.missing [3]))),
    ("delete_edit", .arr [row (mergeRow (some 1) none (some 3) (.missing [3])),
      row (mergeRow (some 1) (some 3) none (.missing [3]))]),
    ("non_map", row (mergeRow (some 1) (some 2) (some 3) (classifyFields true (.missing [3])))),
    ("relation_reads", .arr ([RelationLeaf.readable, .missing, .denied].map fun backing =>
      .arr [absence true backing, absence false backing])),
    ("manual", .arr (cases.map fun (b,l,r) => .obj [
      ("inputs", .arr ([b,l,r].map binding)), ("outcome", row (mergeRow b l r .incompatible))]))]

end ArenaMerge
