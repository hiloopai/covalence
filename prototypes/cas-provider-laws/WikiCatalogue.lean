import ModelCheck

/-! Extensional view of the catalogue. IDs and CIDs are abstract naturals;
the source resolver returns an admitted immutable map with unique keys. The
ordered byte encoding and the resolver itself are checked outside the model. -/
namespace WikiCatalogue

inductive Row where
  | paper (title doi : String) (pdf note : Nat)
  | article (title : String)
  | note
  deriving DecidableEq

abbrev Source := Nat → Option Row

def title : Option Row → Option String
  | some (.paper t ..) | some (.article t) => some t
  | _ => none

structure Index where
  names : String → Nat → Bool
  dois : Nat → Option String
  relations : Nat → Option Nat

def extract (s : Source) : Index where
  names t i := title (s i) == some t
  dois i := match s i with | some (.paper _ d ..) => some d | _ => none
  relations i := match s i with | some (.paper _ _ _ n) => some n | _ => none

structure Claim where
  source : Option Nat
  version : Option Nat
  index : Index

def Admitted (resolve : Nat → Source) (root : Nat) (c : Claim) : Prop :=
  c.source = some root ∧ c.version = some 1 ∧ c.index = extract (resolve root)

/-- Two readers checking the same source and version get extensionally equal indexes. -/
theorem index_consistency {r s : Nat → Source} {root : Nat} {a b : Claim}
    (same : ∀ i, r root i = s root i) (ha : Admitted r root a) (hb : Admitted s root b) :
    a.source = b.source ∧ a.version = b.version ∧ a.index = b.index := by
  exact ⟨ha.1.trans hb.1.symm, ha.2.1.trans hb.2.1.symm,
    ha.2.2.trans ((congrArg extract (funext same)).trans hb.2.2.symm)⟩

theorem provenance_required {r root c} (h : Admitted r root c) :
    c.source ≠ none ∧ c.version ≠ none := by simp [h.1, h.2.1]

def renameRow (t : String) : Row → Row
  | .paper _ d pdf n => .paper t d pdf n
  | .article _ => .article t
  | .note => .note

def rename (s : Source) (id : Nat) (t : String) : Source :=
  fun i => if i = id then (s i).map (renameRow t) else s i

/-- The edited member moves between buckets; all other members, including
others with the very same old title, keep exactly their memberships. -/
theorem rename_membership {s : Source} {id : Nat} {old new : String}
    (found : title (s id) = some old) (different : new ≠ old) :
    (extract (rename s id new)).names old id = false ∧
    (extract (rename s id new)).names new id = true ∧
    ∀ i, i ≠ id → ∀ t, (extract (rename s id new)).names t i = (extract s).names t i := by
  refine ⟨?_, ?_, fun i h t => by simp [extract, rename, h]⟩ <;>
    cases h : s id with
    | none => simp [title, h] at found
    | some r => cases r <;> simp_all [extract, rename, renameRow, title]

theorem rename_preserves_paper {s : Source} {id pdf note : Nat} {old new doi : String}
    (found : s id = some (.paper old doi pdf note)) :
    rename s id new id = some (.paper new doi pdf note) := by simp [rename, found, renameRow]

def document (_ : Nat) : ModelCheck.Json := Id.run do
  let s : Source := fun i => match i with
    | 1 => some (.paper "Twin" "10.5555/test" 100 4)
    | 2 | 3 => some (.article "Twin")
    | 4 => some .note
    | _ => none
  let emit := fun (src : Source) (t : String) => ModelCheck.Json.arr
    (([1,2,3,4].filter ((extract src).names t)).map ModelCheck.Json.num)
  let after := rename s 1 "Moved"
  return .obj [("before", emit s "Twin"), ("oldAfter", emit after "Twin"),
    ("newAfter", emit after "Moved"), ("doi", .str (((extract after).dois 1).getD "")),
    ("target", .num (((extract after).relations 1).getD 0))]

end WikiCatalogue
