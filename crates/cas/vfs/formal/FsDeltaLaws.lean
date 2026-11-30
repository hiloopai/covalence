/-!
# Laws of filesystem-tree deltas

A model of the delta laws of `../SPEC.md`: sections 3, 5.1 and 6 for trees and
path views, section 8 for deltas, section 9 for the laws. It has two levels.

## 1. Pointwise model

A tree is its *path view* (section 6): a function from paths to optional
observations. A delta records an optional write at each path.

## 2. Structured model

A tree is a nested directory. A delta is what the format stores: the canonical
changes of section 8.3, found directory by directory, with a single edit for a
whole removed or replaced subtree. They appear in two forms: as a nested
*change set*, which follows the recursion of section 8.3, and as the *change
map* of section 8.2, keyed by path, on which section 8.4 states its checks.

The *refinement* connects the levels: a change set denotes a pointwise delta
on path views, applying it commutes with taking path views, and the canonical
changes denote exactly the pointwise delta between the two path views.

## Where each law of section 9 is proved

For each law: the pointwise theorem; then the one for change sets; then, where
there is one, the one for change maps.

1. Replay: `reconstruct`; `applyChanges_changes`; `changeMap_changes_canonical`
   with `applyMap_changeMap_changes`.
2. Identity: `between_identical`; `changes_self`; `changeMap_changes_self`.
3. Successive snapshots: `incremental_replay`; `applyChanges_successive`.
4. Revert: `replay_reversal`; `applyChanges_revert`.
5. Composition: `normalize_overlay_between`; `composeChanges_changes` with
   `denote_composeChanges`.
6. Canonicity: `view_injective`, at level 2 only. At level 1 a tree is its
   path view.
7. Uniqueness: `canonical_unique`; `canonicalChanges_unique`;
   `canonicalMap_unique`.

Refinement: `view_applyChanges`, `denote_canonical`, `denote_changes` and
`view_applyChanges_changes`. What an edit of the change map denotes:
`denote_of_key`, `denote_of_no_key`, `denote_remove`, `denote_remove_self` and
`denote_set_self`. The canonical-form checks of section 8.4 accept exactly the
change maps that section 8.3 produces: `canonicalMap_iff`. No edit lies below
another: `changeMap_prefixFree`.

## What is not modelled

Bytes and encodings: names and their validity rules, path keys and their
order, DRISL, Prolly maps, file chunking, CIDs and hashing, profiles, the
delta record, missing or malformed blocks, and I/O. A `Leaf` stands for all
that a file or symbolic-link entry records.

Choices made for level 2:

- A directory is a function from names to optional nodes, so it may hold
  infinitely many entries. Trees are still well founded, and no law needs
  finiteness. Section 8.3 visits the names in order; here a change set is a
  function of the name and order plays no part.
- Nodes hold functions, so their equality is not decidable. The definitions
  that compare entries are classical and not computable, and the theorems
  about them depend on `Classical.choice`. Level 1 does not.
- Equality of nodes stands for equality of encoded entries, that is, of
  roots. This assumes law 6 for the encoding: equal directories have equal
  roots. The model proves only that equal path views give equal trees.
- Section 8.4 rejects a change map that is not canonical. Here applying is a
  total function and being canonical is a predicate beside it. The checks of
  the delta record (profile, basis root, result root) are not modelled.
-/

namespace FsDelta

/-! ## 1. Changes to observable paths -/

/-- The optional observation at each path of a snapshot. -/
abbrev PathView (Address Value : Type) := Address → Option Value

/-- An optional write. No write leaves the path alone. A write carries the
new observation, which is absent for a removal. -/
abbrev PathWrite (Value : Type) := Option (Option Value)

/-- A sparse map of writes indexed by path. -/
abbrev Writes (Address Value : Type) := Address → PathWrite Value

section Observations

variable {Address Value : Type}

/-- Read the written observation when present, otherwise read the basis. -/
def resolve (old : Option Value) (write : PathWrite Value) : Option Value :=
  write.getD old

/-- Read the view after a set of writes. -/
def materialize (base : PathView Address Value) (writes : Writes Address Value) :
    PathView Address Value :=
  fun key => resolve (base key) (writes key)

/-- The map that writes no paths. -/
def noWrites : Writes Address Value := fun _ => none

/-- Overlay a later set of writes over an earlier set. -/
def overlay (earlier later : Writes Address Value) : Writes Address Value :=
  fun key => (later key).orElse (fun () => earlier key)

theorem materialize_empty (base : PathView Address Value) :
    materialize base noWrites = base := rfl

theorem materialize_overlay (base : PathView Address Value) (a b : Writes Address Value) :
    materialize (materialize base a) b = materialize base (overlay a b) := by
  ext key : 1
  unfold materialize overlay resolve
  cases b key <;> rfl

theorem overlay_assoc (a b c : Writes Address Value) :
    overlay (overlay a b) c = overlay a (overlay b c) := by
  ext key : 1
  unfold overlay
  cases c key <;> rfl

theorem overlay_empty (writes : Writes Address Value) :
    overlay writes noWrites = writes := rfl

theorem empty_overlay (writes : Writes Address Value) :
    overlay noWrites writes = writes := by
  ext key : 1
  unfold overlay noWrites
  cases writes key <;> rfl

variable [DecidableEq Value]

/-- Record the result at a path only if its observation changed. -/
def recordChange (old new : Option Value) : PathWrite Value :=
  if new = old then none else some new

/-- Record exactly the paths that changed between two views. -/
def between (base target : PathView Address Value) : Writes Address Value :=
  fun key => recordChange (base key) (target key)

theorem resolve_record (old new : Option Value) :
    resolve old (recordChange old new) = new := by
  unfold recordChange
  split
  · rename_i same
    exact same.symm
  · rfl

theorem record_unchanged (value : Option Value) : recordChange value value = none :=
  by simp [recordChange]

theorem record_removed {old : Option Value} (present : old ≠ none) :
    recordChange old none = some none :=
  by simp [recordChange, Ne.symm present]

theorem record_replaced {old : Option Value} {value : Value} (changed : old ≠ some value) :
    recordChange old (some value) = some (some value) :=
  by simp [recordChange, Ne.symm changed]

/-- Reading the writes between two views reconstructs the target view. -/
theorem reconstruct (base target : PathView Address Value) :
    materialize base (between base target) = target :=
  funext fun key => resolve_record (base key) (target key)

/-- Comparing a view to itself records no writes. -/
theorem between_identical (view : PathView Address Value) :
    between view view = noWrites :=
  funext fun key => record_unchanged (view key)

/-- Two incremental replays produce the same view as one cumulative replay. -/
theorem incremental_replay (initial intermediate final : PathView Address Value) :
    materialize (materialize initial (between initial intermediate)) (between intermediate final) =
      materialize initial (between initial final) :=
  (congrArg (materialize · (between intermediate final)) (reconstruct initial intermediate)).trans
    ((reconstruct intermediate final).trans (reconstruct initial final).symm)

/-- Replaying back to the original view cancels the cumulative changes. -/
theorem replay_reversal (initial intermediate : PathView Address Value) :
    materialize (materialize initial (between initial intermediate)) (between intermediate initial)
      = initial ∧ between initial initial = noWrites :=
  And.intro ((incremental_replay initial intermediate initial).trans (reconstruct initial initial))
    (between_identical initial)

/-- Each recorded write changes the basis at its path. -/
def Canonical (base : PathView Address Value) (writes : Writes Address Value) : Prop :=
  ∀ key, writes key = recordChange (base key) (resolve (base key) (writes key))

theorem canonical_iff (base : PathView Address Value) (writes : Writes Address Value) :
    Canonical base writes ↔
      ∀ key value, writes key = some value → value ≠ base key := by
  constructor
  · intro canonical key value written unchanged
    have atKey := canonical key
    rw [written, unchanged] at atKey
    simp [resolve, recordChange] at atKey
  · intro nonredundant key
    cases written : writes key with
    | none => simp [resolve, recordChange]
    | some value => simp [resolve, recordChange, nonredundant key value written]

theorem between_canonical (base target : PathView Address Value) :
    Canonical base (between base target) := by
  intro key
  change recordChange (base key) (target key) =
    recordChange (base key) (resolve (base key) (recordChange (base key) (target key)))
  rw [resolve_record]

/-- The basis and result uniquely determine the canonical writes. -/
theorem canonical_unique {base target : PathView Address Value} {writes : Writes Address Value}
    (canonical : Canonical base writes) (result : materialize base writes = target) :
    writes = between base target := by
  subst target
  exact funext canonical

/-- Recompute a write map from its effect on the basis. -/
def normalize (base : PathView Address Value) (writes : Writes Address Value) :
    Writes Address Value :=
  between base (materialize base writes)

theorem normalize_canonical (base : PathView Address Value) (writes : Writes Address Value) :
    Canonical base (normalize base writes) :=
  between_canonical _ _

theorem materialize_normalize (base : PathView Address Value) (writes : Writes Address Value) :
    materialize base (normalize base writes) = materialize base writes :=
  reconstruct _ _

theorem normalize_eq_self (base : PathView Address Value) (writes : Writes Address Value) :
    normalize base writes = writes ↔ Canonical base writes :=
  ⟨fun same => same ▸ normalize_canonical base writes,
    fun canonical => (canonical_unique canonical rfl).symm⟩

/-- Canonical composition compares the original basis with the final view. -/
theorem normalize_overlay_between (initial middle final : PathView Address Value) :
    normalize initial (overlay (between initial middle) (between middle final)) =
      between initial final := by
  unfold normalize
  rw [← materialize_overlay, incremental_replay, reconstruct]

-- An overlaid write can redundantly restore the basis observation.
example :
    let first : PathView Unit Nat := fun _ => some 1
    let next : PathView Unit Nat := fun _ => some 2
    ¬ Canonical first (overlay (between first next) (between next first)) := by
  dsimp only
  intro canonical
  have changed := (canonical_iff _ _).mp canonical () (some 1) rfl
  exact changed rfl

end Observations

/-! ## 2. Structured model: nested trees and the changes of section 8.3 -/

/-- A node of a tree: a leaf or a directory.

Two nodes are equal when everything under them is equal. This stands for
equality of encoded entries (section 5.1): a directory entry holds the root of
its directory, and that root is a function of what the directory holds.
A directory is a function here, so equality of nodes is not decidable, and the
definitions that compare nodes are classical. -/
inductive Node (Name Leaf : Type) where
  /-- A file or a symbolic link, with everything its entry records. -/
  | leaf (value : Leaf)
  /-- A directory: its entry under each name, `none` where it lacks the name. -/
  | dir (children : Name → Option (Node Name Leaf))

/-- A directory: its entry under each name. A tree is its root directory.
A directory need not be finite here; no law below depends on that. -/
abbrev Dir (Name Leaf : Type) := Name → Option (Node Name Leaf)

/-- An observation of the path view (section 6). -/
inductive Obs (Leaf : Type) where
  /-- A file or a symbolic link, with everything its entry records. -/
  | leaf (value : Leaf)
  /-- A directory is there. What it holds shows at the paths under it. -/
  | dir
  deriving DecidableEq

/-- The change at one name of a directory: the four cases of section 8.3. -/
inductive Change (Name Leaf : Type) where
  /-- The entries are equal, or the name is absent on both sides: no edit. -/
  | same
  /-- The entry is removed: the edit `null`. -/
  | remove
  /-- The entry is set to `node`: one edit, whatever lies under the node. -/
  | replace (node : Node Name Leaf)
  /-- A directory on both sides: no edit of its own, only its children's changes. -/
  | nested (children : Name → Change Name Leaf)

/-- A change set: the change at each name of a directory. -/
abbrev Changes (Name Leaf : Type) := Name → Change Name Leaf

/-- An edit of the change map (section 8.2). -/
inductive PathEdit (Name Leaf : Type) where
  /-- Remove the entry at this path: `null`. -/
  | remove
  /-- Set the entry at this path. -/
  | set (entry : Node Name Leaf)

/-- A change map (section 8.2) as a function of the path: the edit under each
path key, `none` where the map has no such key. -/
abbrev ChangeMap (Name Leaf : Type) := List Name → Option (PathEdit Name Leaf)

section Structured

variable {Name Leaf : Type}

/-! ### 2.1 Trees and path views -/

/-- The observation of a node: a directory shows only that it is one. -/
def Node.obs : Node Name Leaf → Obs Leaf
  | .leaf value => .leaf value
  | .dir _ => .dir

/-- The entry is a directory. -/
def IsDir : Option (Node Name Leaf) → Prop
  | some (.dir _) => True
  | _ => False

/-- Induction on entries: a claim holds of every entry if it holds of the
missing entry, of every leaf, and of every directory whose entries satisfy it. -/
theorem entry_induction {motive : Option (Node Name Leaf) → Prop}
    (none : motive none)
    (leaf : ∀ value, motive (some (.leaf value)))
    (dir : ∀ children, (∀ name, motive (children name)) → motive (some (.dir children)))
    (entry : Option (Node Name Leaf)) : motive entry :=
  Node.rec_1 (motive_1 := fun node => motive (some node)) (motive_2 := motive)
    leaf dir none (fun _ ih => ih) entry

/-- The entry at a path at or below an entry. The empty path is the entry
itself; nothing lies below a leaf or a missing entry. -/
def entryAt (entry : Option (Node Name Leaf)) : List Name → Option (Node Name Leaf)
  | [] => entry
  | name :: rest =>
    match entry with
    | some (.dir children) => entryAt (children name) rest
    | _ => none

/-- The observation at a path at or below an entry. -/
def obsAt (entry : Option (Node Name Leaf)) (path : List Name) : Option (Obs Leaf) :=
  (entryAt entry path).map Node.obs

/-- The path view of a tree (section 6): the observation at each non-root
path. The root path is not observed. -/
def view (tree : Dir Name Leaf) : PathView (List Name) (Obs Leaf)
  | [] => none
  | name :: rest => obsAt (tree name) rest

/-- Nothing lies at or below a missing entry. -/
theorem entryAt_none (path : List Name) :
    entryAt (none : Option (Node Name Leaf)) path = none := by
  cases path <;> rfl

/-- Nothing is observed at or below a missing entry. -/
theorem obsAt_none (path : List Name) : obsAt (none : Option (Node Name Leaf)) path = none :=
  congrArg (Option.map Node.obs) (entryAt_none path)

/-- Entries with the same observation at every path are equal. -/
theorem entry_eq_of_obsAt_eq {basis result : Option (Node Name Leaf)}
    (same : ∀ path, obsAt basis path = obsAt result path) : basis = result := by
  induction basis using entry_induction generalizing result with
  | none =>
    cases result with
    | none => rfl
    | some node => exact nomatch (same [] : none = some node.obs)
  | leaf value =>
    cases result with
    | none => exact nomatch (same [] : some (Obs.leaf value) = none)
    | some node =>
      cases node with
      | leaf value' =>
        have eq : some (Obs.leaf value) = some (Obs.leaf value') := same []
        cases eq
        rfl
      | dir children => exact nomatch (same [] : some (Obs.leaf value) = some Obs.dir)
  | dir children ih =>
    cases result with
    | none => exact nomatch (same [] : some (Obs.dir : Obs Leaf) = none)
    | some node =>
      cases node with
      | leaf value => exact nomatch (same [] : some Obs.dir = some (Obs.leaf value))
      | dir children' =>
        have eq : children = children' :=
          funext fun name => ih name (result := children' name) fun path => same (name :: path)
        rw [eq]

/-- Law 6, canonicity, as far as this model has it: trees with equal path
views are equal. With the node equality above, they have equal roots. -/
theorem view_injective {basis result : Dir Name Leaf} (same : view basis = view result) :
    basis = result :=
  funext fun name => entry_eq_of_obsAt_eq fun path => congrFun same (name :: path)

/-! ### 2.2 Canonical changes (section 8.3) and applying them (section 8.4) -/

/-- `child` is an entry of the directory entry `parent`. -/
inductive IsChild : Option (Node Name Leaf) → Option (Node Name Leaf) → Prop
  /-- The entry under `name` is a child of the directory. -/
  | intro (children : Dir Name Leaf) (name : Name) :
    IsChild (children name) (some (.dir children))

/-- Trees are well founded: there is no infinite descent from an entry into
its children. This is why the procedure of section 8.3 terminates. -/
theorem isChild_wf : WellFounded (IsChild (Name := Name) (Leaf := Leaf)) := by
  refine ⟨fun entry => ?_⟩
  induction entry using entry_induction with
  | none => exact ⟨_, fun _ rel => nomatch rel⟩
  | leaf value => exact ⟨_, fun _ rel => nomatch rel⟩
  | dir children ih =>
    refine ⟨_, fun child rel => ?_⟩
    cases rel
    exact ih _

/-- Recursion on entries descends from a directory to its entries. -/
local instance : WellFoundedRelation (Option (Node Name Leaf)) := ⟨IsChild, isChild_wf⟩

open Classical in
/-- The change from basis entry `eb` to result entry `er` under one name: the
body of the loop of section 8.3, case for case. `none` is an absent entry. -/
noncomputable def changeEntry (eb er : Option (Node Name Leaf)) : Change Name Leaf :=
  if eb = er then .same
  else match eb, er with
    | some (.dir b), some (.dir r) => .nested fun name => changeEntry (b name) (r name)
    | _, none => .remove
    | _, some node => .replace node
termination_by eb
decreasing_by exact .intro b name

/-- The canonical changes from directory `basis` to directory `result`:
`changes(b, r, p)` of section 8.3. A name that neither directory has gets
`same`, like a name with equal entries. -/
noncomputable def changes (basis result : Dir Name Leaf) : Changes Name Leaf :=
  fun name => changeEntry (basis name) (result name)

/-- Equal entries: skip. -/
theorem changeEntry_self (entry : Option (Node Name Leaf)) :
    changeEntry entry entry = .same := by
  rw [changeEntry.eq_def, ite_eq_left rfl]

/-- Two different directories: the changes of their children. -/
theorem changeEntry_dir {b r : Dir Name Leaf} (ne : b ≠ r) :
    changeEntry (some (.dir b)) (some (.dir r)) = .nested (changes b r) := by
  have ne' : ¬ some (Node.dir b) = some (Node.dir r) := fun eq => ne (by cases eq; rfl)
  rw [changeEntry.eq_def, ite_eq_right ne'] <;> rfl

/-- The result lacks the entry: one removal, whatever the entry was. -/
theorem changeEntry_remove (node : Node Name Leaf) :
    changeEntry (some node) none = .remove := by
  have ne : ¬ some node = none := nofun
  cases node <;> rw [changeEntry.eq_def, ite_eq_right ne] <;> rfl

/-- Otherwise: one replacement by the result entry. -/
theorem changeEntry_replace {eb : Option (Node Name Leaf)} {node : Node Name Leaf}
    (ne : eb ≠ some node) (notDirs : ¬ (IsDir eb ∧ IsDir (some node))) :
    changeEntry eb (some node) = .replace node := by
  rw [changeEntry.eq_def, ite_eq_right ne]
  cases eb with
  | none => rfl
  | some basis =>
    cases basis with
    | leaf value => rfl
    | dir b =>
      cases node with
      | leaf value => rfl
      | dir r => exact absurd ⟨trivial, trivial⟩ notDirs

/-- Induction on a basis entry and a result entry along the four cases of
section 8.3: equal entries; two different directories, given the claim for the
entries under each name; a removal; a replacement. -/
theorem entry_pair_induction
    {motive : Option (Node Name Leaf) → Option (Node Name Leaf) → Prop}
    (same : ∀ entry, motive entry entry)
    (nested : ∀ b r : Dir Name Leaf, b ≠ r → (∀ name, motive (b name) (r name)) →
      motive (some (.dir b)) (some (.dir r)))
    (remove : ∀ node, motive (some node) none)
    (replace : ∀ eb node, eb ≠ some node → ¬ (IsDir eb ∧ IsDir (some node)) →
      motive eb (some node))
    (eb er : Option (Node Name Leaf)) : motive eb er := by
  induction eb using entry_induction generalizing er with
  | none =>
    cases er with
    | none => exact same none
    | some node => exact replace none node nofun (fun both => both.1)
  | leaf value =>
    cases er with
    | none => exact remove _
    | some node =>
      by_cases eq : some (Node.leaf value) = some node
      · cases eq
        exact same _
      · exact replace _ node eq (fun both => both.1)
  | dir b ih =>
    cases er with
    | none => exact remove _
    | some node =>
      cases node with
      | leaf value => exact replace _ _ nofun (fun both => both.2)
      | dir r =>
        by_cases eq : b = r
        · subst eq
          exact same _
        · exact nested b r eq fun name => ih name (r name)

/-- The change between two entries is `same` only when they are equal. -/
theorem changeEntry_eq_same {eb er : Option (Node Name Leaf)} :
    changeEntry eb er = .same ↔ eb = er := by
  constructor
  · intro eq
    induction eb, er using entry_pair_induction with
    | same entry => rfl
    | nested b r ne _ => rw [changeEntry_dir ne] at eq; cases eq
    | remove node => rw [changeEntry_remove] at eq; cases eq
    | replace eb node ne notDirs => rw [changeEntry_replace ne notDirs] at eq; cases eq
  · intro eq
    rw [eq, changeEntry_self]

/-- Applies a change to the entry under one name (section 8.4, step 2). A
nested change needs a directory to apply to. Section 8.4 rejects it otherwise;
this total function then leaves the entry as it is. -/
def applyChange (entry : Option (Node Name Leaf)) : Change Name Leaf → Option (Node Name Leaf)
  | .same => entry
  | .remove => none
  | .replace node => some node
  | .nested children =>
    match entry with
    | some (.dir entries) => some (.dir fun name => applyChange (entries name) (children name))
    | _ => entry

/-- Applies a change set to a directory. A directory whose entries are all
removed stays, empty. -/
def applyChanges (basis : Dir Name Leaf) (cs : Changes Name Leaf) : Dir Name Leaf :=
  fun name => applyChange (basis name) (cs name)

/-- Replay at one name. -/
theorem applyChange_changeEntry (eb er : Option (Node Name Leaf)) :
    applyChange eb (changeEntry eb er) = er := by
  induction eb, er using entry_pair_induction with
  | same entry => rw [changeEntry_self]; rfl
  | nested b r ne ih =>
    rw [changeEntry_dir ne]
    exact congrArg (fun children => some (Node.dir children)) (funext ih)
  | remove node => rw [changeEntry_remove]; rfl
  | replace eb node ne notDirs => rw [changeEntry_replace ne notDirs]; rfl

/-- Law 1, replay, for the changes of section 8.3: applying the canonical
changes from `basis` to `result` gives `result`. -/
theorem applyChanges_changes (basis result : Dir Name Leaf) :
    applyChanges basis (changes basis result) = result :=
  funext fun name => applyChange_changeEntry (basis name) (result name)

/-- Law 2, identity: the canonical changes from a tree to itself are empty. -/
theorem changes_self (tree : Dir Name Leaf) : changes tree tree = fun _ => .same :=
  funext fun name => changeEntry_self (tree name)

/-- The canonical changes are empty only between equal trees. -/
theorem changes_eq_same {basis result : Dir Name Leaf} :
    changes basis result = (fun _ => .same) ↔ basis = result :=
  ⟨fun eq => funext fun name => changeEntry_eq_same.mp (congrFun eq name),
    fun eq => eq ▸ changes_self basis⟩

/-- Law 3, successive snapshots, for the changes of section 8.3. -/
theorem applyChanges_successive (origin previous current : Dir Name Leaf) :
    applyChanges (applyChanges origin (changes origin previous)) (changes previous current) =
      applyChanges origin (changes origin current) := by
  simp only [applyChanges_changes]

/-- Law 4, revert, for the changes of section 8.3. -/
theorem applyChanges_revert (origin previous : Dir Name Leaf) :
    applyChanges previous (changes previous origin) = origin ∧
      changes origin origin = fun _ => .same :=
  ⟨applyChanges_changes _ _, changes_self _⟩

/-- A directory whose children change stays a directory, even when every
entry in it is removed (section 8.4, step 2). -/
theorem isDir_applyChange_nested (entries : Dir Name Leaf) (children : Changes Name Leaf) :
    IsDir (applyChange (some (.dir entries)) (.nested children)) :=
  trivial

/-- Composition as section 8.5 defines it: the canonical changes from the
basis to the result of applying both change sets in turn. -/
noncomputable def composeChanges (basis : Dir Name Leaf) (first second : Changes Name Leaf) :
    Changes Name Leaf :=
  changes basis (applyChanges (applyChanges basis first) second)

/-- Law 5, composition, for the changes of section 8.3. With composition
defined as in section 8.5, this is replay twice. -/
theorem composeChanges_changes (origin previous current : Dir Name Leaf) :
    composeChanges origin (changes origin previous) (changes previous current) =
      changes origin current := by
  simp only [composeChanges, applyChanges_changes]

/-! ### 2.3 Canonical form (section 8.4) and uniqueness -/

/-- The conditions of section 8.4 on the change at one name, relative to the
basis entry there:
- a removal names an entry the basis has;
- a replacement differs from the basis entry, and is not a directory where the
  basis has a directory;
- a nested change set sits at a directory of the basis, and its changes meet
  these conditions there.

One more condition belongs to this representation only: a nested change set
holds a change. The change map of section 8.2 has no key for a directory that
is only descended into, so it cannot express an empty nested set. -/
inductive CanonicalChange : Option (Node Name Leaf) → Change Name Leaf → Prop
  /-- `same` is canonical for every entry. -/
  | same (entry : Option (Node Name Leaf)) : CanonicalChange entry .same
  /-- A removal names an entry the basis has. -/
  | remove (node : Node Name Leaf) : CanonicalChange (some node) .remove
  /-- A replacement differs from the basis entry, and is not a directory where
  the basis has a directory. -/
  | replace {entry : Option (Node Name Leaf)} {node : Node Name Leaf}
    (ne : entry ≠ some node) (notDirs : ¬ (IsDir entry ∧ IsDir (some node))) :
    CanonicalChange entry (.replace node)
  /-- A nested change set sits at a directory of the basis, is canonical for
  each of its entries, and holds a change. -/
  | nested {entries : Dir Name Leaf} {children : Changes Name Leaf}
    (each : ∀ name, CanonicalChange (entries name) (children name))
    (nonempty : ∃ name, children name ≠ .same) :
    CanonicalChange (some (.dir entries)) (.nested children)

/-- A change set is in canonical form for a basis directory. -/
def CanonicalChanges (basis : Dir Name Leaf) (cs : Changes Name Leaf) : Prop :=
  ∀ name, CanonicalChange (basis name) (cs name)

/-- The change that section 8.3 finds at one name is in canonical form. -/
theorem canonicalChange_changeEntry (eb er : Option (Node Name Leaf)) :
    CanonicalChange eb (changeEntry eb er) := by
  induction eb, er using entry_pair_induction with
  | same entry => rw [changeEntry_self]; exact .same entry
  | nested b r ne ih =>
    rw [changeEntry_dir ne]
    refine .nested ih ?_
    have differ : ∃ name, b name ≠ r name :=
      Classical.byContradiction fun none =>
        ne (funext fun name => Classical.byContradiction fun differ => none ⟨name, differ⟩)
    obtain ⟨name, differ⟩ := differ
    exact ⟨name, fun same => differ (changeEntry_eq_same.mp same)⟩
  | remove node => rw [changeEntry_remove]; exact .remove node
  | replace eb node ne notDirs => rw [changeEntry_replace ne notDirs]; exact .replace ne notDirs

/-- The changes of section 8.3 pass the checks of section 8.4. -/
theorem changes_canonical (basis result : Dir Name Leaf) :
    CanonicalChanges basis (changes basis result) :=
  fun name => canonicalChange_changeEntry (basis name) (result name)

/-- A canonical change that is not `same` changes the entry. -/
theorem CanonicalChange.apply_ne {entry : Option (Node Name Leaf)} {change : Change Name Leaf}
    (canonical : CanonicalChange entry change) (edit : change ≠ .same) :
    applyChange entry change ≠ entry := by
  induction canonical with
  | same entry => exact absurd rfl edit
  | remove node => exact nofun
  | replace ne notDirs => exact fun eq => ne eq.symm
  | @nested entries children each nonempty ih =>
    intro eq
    obtain ⟨name, edit'⟩ := nonempty
    have same : (fun name => applyChange (entries name) (children name)) = entries :=
      Node.dir.inj (Option.some.inj eq)
    exact ih name edit' (congrFun same name)

/-- Uniqueness at one name: a canonical change is the change that section 8.3
finds from the entry to what the change makes of it. -/
theorem CanonicalChange.eq_changeEntry {entry : Option (Node Name Leaf)}
    {change : Change Name Leaf} (canonical : CanonicalChange entry change) :
    change = changeEntry entry (applyChange entry change) := by
  induction canonical with
  | same entry => exact (changeEntry_self entry).symm
  | remove node => exact (changeEntry_remove node).symm
  | replace ne notDirs => exact (changeEntry_replace ne notDirs).symm
  | @nested entries children each nonempty ih =>
    have ne : entries ≠ fun name => applyChange (entries name) (children name) := by
      intro eq
      obtain ⟨name, edit⟩ := nonempty
      exact (each name).apply_ne edit (congrFun eq name).symm
    exact ((changeEntry_dir ne).trans
      (congrArg Change.nested (funext fun name => (ih name).symm))).symm

/-- Law 7, uniqueness, for change sets: a change set in canonical form that
takes `basis` to `result` is the canonical changes of section 8.3. -/
theorem canonicalChanges_unique {basis result : Dir Name Leaf} {cs : Changes Name Leaf}
    (canonical : CanonicalChanges basis cs) (applied : applyChanges basis cs = result) :
    cs = changes basis result := by
  subst applied
  exact funext fun name => (canonical name).eq_changeEntry

/-- A change set is in canonical form exactly when it is the canonical changes
from its basis to its own result. -/
theorem canonicalChanges_iff (basis : Dir Name Leaf) (cs : Changes Name Leaf) :
    CanonicalChanges basis cs ↔ cs = changes basis (applyChanges basis cs) :=
  ⟨fun canonical => canonicalChanges_unique canonical rfl,
    fun eq => eq ▸ changes_canonical basis _⟩

/-- A canonical replacement changes what is observed at its path. -/
theorem obs_ne_of_ne {entry : Option (Node Name Leaf)} {node : Node Name Leaf}
    (ne : entry ≠ some node) (notDirs : ¬ (IsDir entry ∧ IsDir (some node))) :
    entry.map Node.obs ≠ some node.obs := by
  cases entry with
  | none => exact nofun
  | some basis =>
    cases basis with
    | leaf value =>
      cases node with
      | leaf value' =>
        intro eq
        have eq' : some (Obs.leaf value) = some (Obs.leaf value') := eq
        cases eq'
        exact ne rfl
      | dir children => exact fun eq => nomatch (eq : some (Obs.leaf value) = some Obs.dir)
    | dir children =>
      cases node with
      | leaf value => exact fun eq => nomatch (eq : some Obs.dir = some (Obs.leaf value))
      | dir children' => exact absurd ⟨trivial, trivial⟩ notDirs

/-! ### 2.4 The change map by path (sections 8.2 and 8.4) -/

/-- The entry that an edit leaves at its path. -/
def PathEdit.result : PathEdit Name Leaf → Option (Node Name Leaf)
  | .remove => none
  | .set entry => some entry

/-- The edits of the change at one name, by path at or below that name; the
empty path is the name itself. -/
def flattenChange : Change Name Leaf → ChangeMap Name Leaf
  | .same, _ => none
  | .remove, [] => some .remove
  | .remove, _ :: _ => none
  | .replace node, [] => some (.set node)
  | .replace _, _ :: _ => none
  | .nested _, [] => none
  | .nested children, name :: rest => flattenChange (children name) rest

/-- The change map of a change set. The root is a directory that is only
descended into, so the root path is never a key. -/
def changeMap (cs : Changes Name Leaf) : ChangeMap Name Leaf :=
  flattenChange (.nested cs)

/-- No edit of a change lies below another. -/
theorem flattenChange_prefixFree {change : Change Name Leaf} {path : List Name}
    {edit : PathEdit Name Leaf} (key : flattenChange change path = some edit)
    {more : List Name} (nonempty : more ≠ []) : flattenChange change (path ++ more) = none := by
  induction path generalizing change with
  | nil =>
    cases more with
    | nil => exact absurd rfl nonempty
    | cons name rest =>
      cases change with
      | same => rfl
      | remove => rfl
      | replace node => rfl
      | nested children => exact nomatch (key : none = some _)
  | cons name rest ih =>
    cases change with
    | same => rfl
    | remove => exact nomatch (key : none = some _)
    | replace node => exact nomatch (key : none = some _)
    | nested children => exact ih key

/-- The keys of a change map are prefix-free: no edit lies below a replaced or
removed entry. This holds of every change set, by its shape. -/
theorem changeMap_prefixFree {cs : Changes Name Leaf} {path : List Name}
    {edit : PathEdit Name Leaf} (key : changeMap cs path = some edit)
    {more : List Name} (nonempty : more ≠ []) : changeMap cs (path ++ more) = none :=
  flattenChange_prefixFree key nonempty

/-- Law 2, identity, on the change map: from a tree to itself it is empty. -/
theorem changeMap_changes_self (tree : Dir Name Leaf) :
    changeMap (changes tree tree) = fun _ => none := by
  rw [changes_self]
  funext path
  cases path <;> rfl

/-- The conditions of section 8.4 on a change map, for the keys at and below
one entry of the basis; the empty path is that entry. The first condition of
the spec is in the types: a key is a path, a value is `null` or an entry. -/
structure CanonicalMapAt (entry : Option (Node Name Leaf)) (map : ChangeMap Name Leaf) :
    Prop where
  /-- No key lies under another key. -/
  prefixFree : ∀ path edit, map path = some edit → ∀ more, more ≠ [] → map (path ++ more) = none
  /-- The parent of an edited path is a directory of the basis. -/
  parents : ∀ path name, map (path ++ [name]) ≠ none → IsDir (entryAt entry path)
  /-- A `null` names a path the basis has. -/
  removes : ∀ path, map path = some .remove → entryAt entry path ≠ none
  /-- An entry differs from the basis entry at its path, and is not a
  directory where the basis has a directory. -/
  sets : ∀ path node, map path = some (.set node) →
    entryAt entry path ≠ some node ∧ ¬ (IsDir (entryAt entry path) ∧ IsDir (some node))

/-- A change map is canonical for a basis tree: the canonical-form checks that
section 8.4 makes before it applies a delta. -/
structure CanonicalMap (basis : Dir Name Leaf) (map : ChangeMap Name Leaf) : Prop where
  /-- The root path is not a key (section 8.2). -/
  root : map [] = none
  /-- The conditions hold from the root down. -/
  under : CanonicalMapAt (some (.dir basis)) map

/-- Applies the edits of a change map at and below one entry (section 8.4,
step 2). An edit at the entry replaces or removes it. Otherwise a directory
stays, and the edits below it apply to its entries. Edits below anything else
have nothing to apply to: section 8.4 rejects them; this total function
ignores them. -/
def applyMapAt (entry : Option (Node Name Leaf)) (map : ChangeMap Name Leaf) :
    Option (Node Name Leaf) :=
  match map [] with
  | some .remove => none
  | some (.set node) => some node
  | none =>
    match entry with
    | some (.dir entries) =>
      some (.dir fun name => applyMapAt (entries name) fun rest => map (name :: rest))
    | _ => entry
termination_by entry
decreasing_by exact .intro entries name

/-- Applies a change map to a tree. -/
def applyMap (basis : Dir Name Leaf) (map : ChangeMap Name Leaf) : Dir Name Leaf :=
  fun name => applyMapAt (basis name) fun rest => map (name :: rest)

/-- A `null` at an entry removes it. -/
theorem applyMapAt_remove {entry : Option (Node Name Leaf)} {map : ChangeMap Name Leaf}
    (key : map [] = some .remove) : applyMapAt entry map = none := by
  rw [applyMapAt.eq_def, key] <;> rfl

/-- An entry at the path of an entry replaces it. -/
theorem applyMapAt_set {entry : Option (Node Name Leaf)} {map : ChangeMap Name Leaf}
    {node : Node Name Leaf} (key : map [] = some (.set node)) :
    applyMapAt entry map = some node := by
  rw [applyMapAt.eq_def, key] <;> rfl

/-- With no edit at a directory itself, the edits below it apply to its
entries. -/
theorem applyMapAt_dir {entries : Dir Name Leaf} {map : ChangeMap Name Leaf}
    (key : map [] = none) :
    applyMapAt (some (.dir entries)) map =
      some (.dir fun name => applyMapAt (entries name) fun rest => map (name :: rest)) := by
  rw [applyMapAt.eq_def, key] <;> rfl

/-- With no edit at it, an entry that is not a directory stays as it is. -/
theorem applyMapAt_other {entry : Option (Node Name Leaf)} {map : ChangeMap Name Leaf}
    (key : map [] = none) (notDir : ¬ IsDir entry) : applyMapAt entry map = entry := by
  rw [applyMapAt.eq_def, key]
  cases entry with
  | none => rfl
  | some node =>
    cases node with
    | leaf value => rfl
    | dir entries => exact absurd trivial notDir

/-- Applying no edits changes nothing. -/
theorem applyMapAt_empty (entry : Option (Node Name Leaf)) :
    applyMapAt entry (fun _ => none) = entry := by
  induction entry using entry_induction with
  | none => exact applyMapAt_other (map := fun _ => none) rfl (fun isDir => isDir)
  | leaf value => exact applyMapAt_other (map := fun _ => none) rfl (fun isDir => isDir)
  | dir entries ih =>
    rw [applyMapAt_dir (map := fun _ => none) rfl]
    exact congrArg (fun entries => some (Node.dir entries)) (funext ih)

/-- Applying the edits of a change is applying the change. -/
theorem applyMapAt_flattenChange (entry : Option (Node Name Leaf)) (change : Change Name Leaf) :
    applyMapAt entry (flattenChange change) = applyChange entry change := by
  induction change generalizing entry with
  | same => exact applyMapAt_empty entry
  | remove => exact applyMapAt_remove (entry := entry) (map := flattenChange .remove) rfl
  | replace node =>
    exact applyMapAt_set (entry := entry) (map := flattenChange (.replace node)) rfl
  | nested children ih =>
    cases entry with
    | none =>
      exact applyMapAt_other (map := flattenChange (.nested children)) rfl (fun isDir => isDir)
    | some node =>
      cases node with
      | leaf value =>
        exact applyMapAt_other (map := flattenChange (.nested children)) rfl (fun isDir => isDir)
      | dir entries =>
        rw [applyMapAt_dir (map := flattenChange (.nested children)) rfl]
        exact congrArg (fun entries => some (Node.dir entries))
          (funext fun name => ih name (entries name))

/-- Applying the change map of a change set is applying the change set. -/
theorem applyMap_changeMap (basis : Dir Name Leaf) (cs : Changes Name Leaf) :
    applyMap basis (changeMap cs) = applyChanges basis cs :=
  funext fun name => applyMapAt_flattenChange (basis name) (cs name)

/-- The conditions hold at a directory that is only descended into when they
hold below each of its entries. -/
theorem canonicalMapAt_nested {entries : Dir Name Leaf} {children : Changes Name Leaf}
    (each : ∀ name, CanonicalMapAt (entries name) (flattenChange (children name))) :
    CanonicalMapAt (some (.dir entries)) (flattenChange (.nested children)) := by
  refine ⟨fun _ _ key _ more_ne => flattenChange_prefixFree key more_ne,
    fun path name key => ?_, fun path key => ?_, fun path node key => ?_⟩
  · cases path with
    | nil => exact trivial
    | cons first rest => exact (each first).parents rest name key
  · cases path with
    | nil => exact nomatch (key : none = some _)
    | cons first rest => exact (each first).removes rest key
  · cases path with
    | nil => exact nomatch (key : none = some _)
    | cons first rest => exact (each first).sets rest node key

/-- The edits of a canonical change meet the conditions of section 8.4. -/
theorem CanonicalChange.canonicalMap {entry : Option (Node Name Leaf)}
    {change : Change Name Leaf} (canonical : CanonicalChange entry change) :
    CanonicalMapAt entry (flattenChange change) := by
  induction canonical with
  | same entry =>
    exact ⟨fun _ _ key => (nomatch (key : none = some _)), fun _ _ key => (key rfl).elim,
      fun _ key => (nomatch (key : none = some _)),
      fun _ _ key => (nomatch (key : none = some _))⟩
  | remove node =>
    refine ⟨fun _ _ key _ more_ne => flattenChange_prefixFree key more_ne,
      fun path name key => ?_, fun path key => ?_, fun path node' key => ?_⟩
    · cases path <;> exact (key rfl).elim
    · cases path with
      | nil => exact Option.some_ne_none node
      | cons _ _ => exact nomatch (key : none = some _)
    · cases path with
      | nil => exact nomatch (key : some PathEdit.remove = some (PathEdit.set node'))
      | cons _ _ => exact nomatch (key : none = some _)
  | @replace entry node ne notDirs =>
    refine ⟨fun _ _ key _ more_ne => flattenChange_prefixFree key more_ne,
      fun path name key => ?_, fun path key => ?_, fun path node' key => ?_⟩
    · cases path <;> exact (key rfl).elim
    · cases path with
      | nil => exact nomatch (key : some (PathEdit.set node) = some PathEdit.remove)
      | cons _ _ => exact nomatch (key : none = some _)
    · cases path with
      | nil =>
        have eq : PathEdit.set node = PathEdit.set node' := Option.some.inj key
        cases eq
        exact ⟨ne, notDirs⟩
      | cons _ _ => exact nomatch (key : none = some _)
  | nested each nonempty ih => exact canonicalMapAt_nested ih

/-- A change set in canonical form has a canonical change map: the conditions
of 2.3 on change sets give those of section 8.4 on the map. -/
theorem CanonicalChanges.canonicalMap {basis : Dir Name Leaf} {cs : Changes Name Leaf}
    (canonical : CanonicalChanges basis cs) : CanonicalMap basis (changeMap cs) :=
  ⟨rfl, canonicalMapAt_nested fun name => (canonical name).canonicalMap⟩

/-- Law 1, replay, on the change map, first half: the change map of the
changes of section 8.3 passes the canonical-form checks of section 8.4. -/
theorem changeMap_changes_canonical (basis result : Dir Name Leaf) :
    CanonicalMap basis (changeMap (changes basis result)) :=
  (changes_canonical basis result).canonicalMap

/-- Law 1, replay, on the change map, second half: applying it gives the
result. -/
theorem applyMap_changeMap_changes (basis result : Dir Name Leaf) :
    applyMap basis (changeMap (changes basis result)) = result := by
  rw [applyMap_changeMap, applyChanges_changes]

/-- The conditions below a directory entry hold below each of its entries. -/
theorem CanonicalMapAt.child {entries : Dir Name Leaf} {map : ChangeMap Name Leaf}
    (canonical : CanonicalMapAt (some (.dir entries)) map) (name : Name) :
    CanonicalMapAt (entries name) (fun rest => map (name :: rest)) :=
  ⟨fun path edit key more more_ne => canonical.prefixFree (name :: path) edit key more more_ne,
    fun path last key => canonical.parents (name :: path) last key,
    fun path key => canonical.removes (name :: path) key,
    fun path node key => canonical.sets (name :: path) node key⟩

/-- A path with a directory below it is a directory. -/
theorem isDir_of_isDir_below {entry : Option (Node Name Leaf)} {path more : List Name}
    (isDir : IsDir (entryAt entry (path ++ more))) : IsDir (entryAt entry path) := by
  induction path generalizing entry with
  | nil =>
    cases more with
    | nil => exact isDir
    | cons name rest =>
      cases entry with
      | none => exact isDir
      | some node =>
        cases node with
        | leaf value => exact isDir
        | dir entries => exact trivial
  | cons name rest ih =>
    cases entry with
    | none => exact isDir
    | some node =>
      cases node with
      | leaf value => exact isDir
      | dir entries => exact ih isDir

/-- Section 8.4 names the parent of an edited path. Every path above an edited
path is then a directory of the basis too. -/
theorem CanonicalMapAt.ancestors {entry : Option (Node Name Leaf)} {map : ChangeMap Name Leaf}
    (canonical : CanonicalMapAt entry map) {path more : List Name} (more_ne : more ≠ [])
    (key : map (path ++ more) ≠ none) : IsDir (entryAt entry path) := by
  rcases List.eq_nil_or_concat more with rfl | ⟨init, last, rfl⟩
  · exact absurd rfl more_ne
  · rw [List.concat_eq_append, ← List.append_assoc] at key
    exact isDir_of_isDir_below (canonical.parents (path ++ init) last key)

/-- Uniqueness where the entry itself is edited. -/
theorem CanonicalMapAt.eq_of_edit {entry : Option (Node Name Leaf)} {map : ChangeMap Name Leaf}
    (canonical : CanonicalMapAt entry map) {edit : PathEdit Name Leaf}
    (key : map [] = some edit) :
    map = flattenChange (changeEntry entry (applyMapAt entry map)) := by
  funext path
  cases edit with
  | remove =>
    have has : entry ≠ none := canonical.removes [] key
    cases entry with
    | none => exact absurd rfl has
    | some node =>
      rw [applyMapAt_remove key, changeEntry_remove]
      cases path with
      | nil => exact key
      | cons name rest =>
        exact canonical.prefixFree [] _ key (name :: rest) (List.cons_ne_nil _ _)
  | set node =>
    have sets : entry ≠ some node ∧ ¬ (IsDir entry ∧ IsDir (some node)) :=
      canonical.sets [] node key
    rw [applyMapAt_set key, changeEntry_replace sets.1 sets.2]
    cases path with
    | nil => exact key
    | cons name rest =>
      exact canonical.prefixFree [] _ key (name :: rest) (List.cons_ne_nil _ _)

/-- Uniqueness where the entry is not edited and is not a directory: nothing
below it is edited either. -/
theorem CanonicalMapAt.eq_of_not_dir {entry : Option (Node Name Leaf)}
    {map : ChangeMap Name Leaf} (canonical : CanonicalMapAt entry map)
    (key : map [] = none) (notDir : ¬ IsDir entry) :
    map = flattenChange (changeEntry entry (applyMapAt entry map)) := by
  rw [applyMapAt_other key notDir, changeEntry_self]
  funext path
  cases path with
  | nil => exact key
  | cons name rest =>
    exact Classical.byContradiction fun edited =>
      notDir (canonical.ancestors (path := []) (List.cons_ne_nil name rest) edited)

/-- Uniqueness at and below one entry: a map that meets the conditions holds
exactly the edits of the change that section 8.3 finds from the entry to what
the map makes of it. -/
theorem CanonicalMapAt.eq_flattenChange {entry : Option (Node Name Leaf)}
    {map : ChangeMap Name Leaf} (canonical : CanonicalMapAt entry map) :
    map = flattenChange (changeEntry entry (applyMapAt entry map)) := by
  induction entry using entry_induction generalizing map with
  | none =>
    cases key : map [] with
    | some edit => exact canonical.eq_of_edit key
    | none => exact canonical.eq_of_not_dir key (fun isDir => isDir)
  | leaf value =>
    cases key : map [] with
    | some edit => exact canonical.eq_of_edit key
    | none => exact canonical.eq_of_not_dir key (fun isDir => isDir)
  | dir entries ih =>
    cases key : map [] with
    | some edit => exact canonical.eq_of_edit key
    | none =>
      have below : ∀ name, (fun rest => map (name :: rest)) =
          flattenChange (changeEntry (entries name)
            (applyMapAt (entries name) fun rest => map (name :: rest))) :=
        fun name => ih name (canonical.child name)
      rw [applyMapAt_dir key]
      funext path
      by_cases same :
          entries = fun name => applyMapAt (entries name) fun rest => map (name :: rest)
      · rw [← same, changeEntry_self]
        cases path with
        | nil => exact key
        | cons name rest =>
          have edit := congrFun (below name) rest
          rw [← congrFun same name, changeEntry_self] at edit
          exact edit
      · rw [changeEntry_dir same]
        cases path with
        | nil => exact key
        | cons name rest => exact congrFun (below name) rest

/-- Law 7, uniqueness, on the change map: a change map that is canonical for
`basis` in the sense of section 8.4, and that takes `basis` to `result`, is
the change map of the changes of section 8.3. -/
theorem canonicalMap_unique {basis result : Dir Name Leaf} {map : ChangeMap Name Leaf}
    (canonical : CanonicalMap basis map) (applied : applyMap basis map = result) :
    map = changeMap (changes basis result) := by
  subst applied
  funext path
  cases path with
  | nil => exact canonical.root
  | cons name rest => exact congrFun (canonical.under.child name).eq_flattenChange rest

/-- The canonical-form checks of section 8.4 accept exactly the change maps
that section 8.3 produces. -/
theorem canonicalMap_iff (basis : Dir Name Leaf) (map : ChangeMap Name Leaf) :
    CanonicalMap basis map ↔ map = changeMap (changes basis (applyMap basis map)) :=
  ⟨fun canonical => canonicalMap_unique canonical rfl,
    fun eq => eq ▸ changeMap_changes_canonical basis _⟩

/-! ### 2.5 Refinement: change sets denote pointwise deltas on path views -/

section Refinement

variable [DecidableEq Leaf]

/-- The pointwise edits that the change at one name denotes at the paths at or
below that name, relative to the basis entry there:
- `same`: no edit;
- `remove`: `drop` wherever the basis has something, at the name and below;
- `replace node`: at the name and below, the pointwise delta from what the
  basis has to what `node` has;
- `nested`: no edit at the name, which stays a directory, and below it what
  the children's changes denote. -/
def denoteChange (entry : Option (Node Name Leaf)) :
    Change Name Leaf → List Name → PathWrite (Obs Leaf)
  | .same, _ => none
  | .remove, path => recordChange (obsAt entry path) none
  | .replace node, path => recordChange (obsAt entry path) (obsAt (some node) path)
  | .nested _, [] => none
  | .nested children, name :: rest =>
    match entry with
    | some (.dir entries) => denoteChange (entries name) (children name) rest
    | _ => none

/-- The pointwise delta on path views that a change set denotes, relative to
its basis. -/
def denote (basis : Dir Name Leaf) (cs : Changes Name Leaf) : Writes (List Name) (Obs Leaf)
  | [] => none
  | name :: rest => denoteChange (basis name) (cs name) rest

/-- At one name: observing after a change is editing the observation as the
change denotes. -/
theorem obsAt_applyChange (entry : Option (Node Name Leaf)) (change : Change Name Leaf)
    (path : List Name) :
    obsAt (applyChange entry change) path =
      resolve (obsAt entry path) (denoteChange entry change path) := by
  induction change generalizing entry path with
  | same => rfl
  | remove =>
    show obsAt none path = resolve (obsAt entry path) (recordChange (obsAt entry path) none)
    rw [resolve_record, obsAt_none]
  | replace node =>
    show obsAt (some node) path =
      resolve (obsAt entry path) (recordChange (obsAt entry path) (obsAt (some node) path))
    rw [resolve_record]
  | nested children ih =>
    cases path with
    | nil =>
      cases entry with
      | none => rfl
      | some node => cases node <;> rfl
    | cons name rest =>
      cases entry with
      | none => rfl
      | some node =>
        cases node with
        | leaf value => rfl
        | dir entries => exact ih name (entries name) rest

/-- Applying a change set and then taking the path view is taking the path
view and then applying the pointwise delta the change set denotes. -/
theorem view_applyChanges (basis : Dir Name Leaf) (cs : Changes Name Leaf) :
    view (applyChanges basis cs) = materialize (view basis) (denote basis cs) := by
  funext path
  cases path with
  | nil => rfl
  | cons name rest => exact obsAt_applyChange (basis name) (cs name) rest

/-- At one name: what a change denotes has no redundant edit. -/
theorem denoteChange_canonical (entry : Option (Node Name Leaf)) (change : Change Name Leaf)
    (path : List Name) :
    denoteChange entry change path =
      recordChange (obsAt entry path)
        (resolve (obsAt entry path) (denoteChange entry change path)) := by
  induction change generalizing entry path with
  | same => exact (record_unchanged _).symm
  | remove =>
    show recordChange (obsAt entry path) none =
      recordChange (obsAt entry path)
        (resolve (obsAt entry path) (recordChange (obsAt entry path) none))
    rw [resolve_record]
  | replace node =>
    show recordChange (obsAt entry path) (obsAt (some node) path) =
      recordChange (obsAt entry path)
        (resolve (obsAt entry path) (recordChange (obsAt entry path) (obsAt (some node) path)))
    rw [resolve_record]
  | nested children ih =>
    cases path with
    | nil => exact (record_unchanged _).symm
    | cons name rest =>
      cases entry with
      | none => exact (record_unchanged _).symm
      | some node =>
        cases node with
        | leaf value => exact (record_unchanged _).symm
        | dir entries => exact ih name (entries name) rest

/-- The pointwise delta that a change set denotes has no redundant edit. -/
theorem denote_canonical (basis : Dir Name Leaf) (cs : Changes Name Leaf) :
    Canonical (view basis) (denote basis cs) := by
  intro path
  cases path with
  | nil => exact (record_unchanged _).symm
  | cons name rest => exact denoteChange_canonical (basis name) (cs name) rest

/-- The canonical changes of section 8.3 denote the pointwise delta between
the two path views. -/
theorem denote_changes (basis result : Dir Name Leaf) :
    denote basis (changes basis result) = between (view basis) (view result) :=
  canonical_unique (denote_canonical basis _)
    (by rw [← view_applyChanges, applyChanges_changes])

/-- Replay on path views: the path view of the replayed tree is the pointwise
replay of the pointwise delta between the path views. -/
theorem view_applyChanges_changes (basis result : Dir Name Leaf) :
    view (applyChanges basis (changes basis result)) =
      materialize (view basis) (between (view basis) (view result)) := by
  rw [view_applyChanges, denote_changes]

/-- Replay of the changes of section 8.3 follows from pointwise replay through
the refinement: a second proof of `applyChanges_changes`. -/
example (basis result : Dir Name Leaf) : applyChanges basis (changes basis result) = result :=
  view_injective (by rw [view_applyChanges_changes, reconstruct])

/-- Composition as section 8.5 defines it denotes the canonical pointwise
composition of what the two change sets denote. -/
theorem denote_composeChanges (basis : Dir Name Leaf) (first second : Changes Name Leaf) :
    denote basis (composeChanges basis first second) =
      normalize (view basis)
        (overlay (denote basis first) (denote (applyChanges basis first) second)) := by
  unfold composeChanges normalize
  rw [denote_changes, ← materialize_overlay, ← view_applyChanges, ← view_applyChanges]

/-- Law 5, composition, for the changes of section 8.3 read pointwise: the
canonical composition of two successive canonical change sets is the direct
one. -/
theorem denote_changes_compose (origin previous current : Dir Name Leaf) :
    normalize (view origin)
        (overlay (denote origin (changes origin previous))
          (denote previous (changes previous current))) =
      denote origin (changes origin current) := by
  simp only [denote_changes, normalize_overlay_between]

/-! What each edit of the change map denotes. -/

/-- At one name: what an edit of a canonical change denotes at its path and
under it. -/
theorem denoteChange_of_key {entry : Option (Node Name Leaf)} {change : Change Name Leaf}
    (canonical : CanonicalChange entry change) {path : List Name} {edit : PathEdit Name Leaf}
    (key : flattenChange change path = some edit) (more : List Name) :
    denoteChange entry change (path ++ more) =
      recordChange (obsAt entry (path ++ more)) (obsAt edit.result more) := by
  induction path generalizing entry change with
  | nil =>
    cases change with
    | same => exact nomatch (key : none = some _)
    | remove =>
      have eq : PathEdit.remove = edit := Option.some.inj key
      subst eq
      exact congrArg (recordChange (obsAt entry more)) (obsAt_none more).symm
    | replace node =>
      have eq : PathEdit.set node = edit := Option.some.inj key
      subst eq
      rfl
    | nested children => exact nomatch (key : none = some _)
  | cons name rest ih =>
    cases canonical with
    | same => exact nomatch (key : none = some _)
    | remove node => exact nomatch (key : none = some _)
    | replace ne notDirs => exact nomatch (key : none = some _)
    | nested each nonempty => exact ih (each name) key

/-- An edit of the change map governs its path and every path under it: there
a canonical change set denotes the pointwise delta from what the basis has to
what the edit leaves. -/
theorem denote_of_key {basis : Dir Name Leaf} {cs : Changes Name Leaf}
    (canonical : CanonicalChanges basis cs) {path : List Name} {edit : PathEdit Name Leaf}
    (key : changeMap cs path = some edit) (more : List Name) :
    denote basis cs (path ++ more) =
      recordChange (view basis (path ++ more)) (obsAt edit.result more) := by
  cases path with
  | nil => exact nomatch (key : none = some _)
  | cons name rest => exact denoteChange_of_key (canonical name) key more

/-- At one name: a path that is neither an edit's nor under one is not edited. -/
theorem denoteChange_of_no_key (entry : Option (Node Name Leaf)) {change : Change Name Leaf}
    {path : List Name}
    (noKey : ∀ pre more, path = pre ++ more → flattenChange change pre = none) :
    denoteChange entry change path = none := by
  induction change generalizing entry path with
  | same => rfl
  | remove => exact nomatch (noKey [] path rfl : some PathEdit.remove = none)
  | replace node => exact nomatch (noKey [] path rfl : some (PathEdit.set node) = none)
  | nested children ih =>
    cases path with
    | nil => rfl
    | cons name rest =>
      cases entry with
      | none => rfl
      | some basis =>
        cases basis with
        | leaf value => rfl
        | dir entries =>
          exact ih name (entries name) (path := rest) fun pre more eq =>
            noKey (name :: pre) more (congrArg (name :: ·) eq)

/-- A path that is neither a key of the change map nor under one is not
edited. -/
theorem denote_of_no_key (basis : Dir Name Leaf) {cs : Changes Name Leaf} {path : List Name}
    (noKey : ∀ pre more, path = pre ++ more → changeMap cs pre = none) :
    denote basis cs path = none := by
  cases path with
  | nil => rfl
  | cons name rest =>
    exact denoteChange_of_no_key (basis name) fun pre more eq =>
      noKey (name :: pre) more (congrArg (name :: ·) eq)

/-- A removal denotes `drop` at each path under the removed one that the basis
has. -/
theorem denote_remove {basis : Dir Name Leaf} {cs : Changes Name Leaf}
    (canonical : CanonicalChanges basis cs) {path : List Name}
    (key : changeMap cs path = some .remove) {more : List Name}
    (has : view basis (path ++ more) ≠ none) : denote basis cs (path ++ more) = some none := by
  rw [denote_of_key canonical key]
  show recordChange (view basis (path ++ more)) (obsAt none more) = some none
  rw [obsAt_none]
  exact record_removed has

/-- A removal denotes `drop` at the removed path itself. -/
theorem denote_remove_self {basis : Dir Name Leaf} {cs : Changes Name Leaf}
    (canonical : CanonicalChanges basis cs) {path : List Name}
    (key : changeMap cs path = some .remove) : denote basis cs path = some none := by
  have has : view basis path ≠ none := by
    cases path with
    | nil => exact nomatch (key : none = some _)
    | cons name rest =>
      have present : entryAt (basis name) rest ≠ none :=
        (canonical name).canonicalMap.removes rest key
      intro absent
      have absent' : (entryAt (basis name) rest).map Node.obs = none := absent
      exact present (Option.map_eq_none_iff.mp absent')
  have drop := denote_remove canonical key (more := []) (by rwa [List.append_nil])
  rwa [List.append_nil] at drop

/-- A replacement denotes `put` of the new observation at the replaced path.
Under that path it denotes what `denote_of_key` says: `drop` of what only the
basis has, `put` of what is new or different. -/
theorem denote_set_self {basis : Dir Name Leaf} {cs : Changes Name Leaf}
    (canonical : CanonicalChanges basis cs) {path : List Name} {node : Node Name Leaf}
    (key : changeMap cs path = some (.set node)) : denote basis cs path = some (some node.obs) := by
  cases path with
  | nil => exact nomatch (key : none = some _)
  | cons name rest =>
    have sets := (canonical name).canonicalMap.sets rest node key
    have differs : obsAt (basis name) rest ≠ some node.obs := obs_ne_of_ne sets.1 sets.2
    have edit := denoteChange_of_key (canonical name) key []
    rw [List.append_nil] at edit
    exact edit.trans (record_replaced differs)

end Refinement

end Structured

/-! ### 2.6 A worked example -/

namespace Example

/-- `{true: {true: 1, false: 1}}`: one directory holding two files. -/
def basis : Dir Bool Nat :=
  fun name => if name then some (.dir fun _ => some (.leaf 1)) else none

/-- `{false: 2}`: the directory is gone and a file has appeared beside it. -/
def result : Dir Bool Nat :=
  fun name => if name then none else some (.leaf 2)

/-- The removed directory is one removal, the new file one replacement. -/
example :
    changes basis result true = .remove ∧ changes basis result false = .replace (.leaf 2) :=
  ⟨changeEntry_remove _,
    changeEntry_replace (eb := none) (node := .leaf 2) nofun (fun both => both.1)⟩

/-- In the change map the removal is one key. Nothing is listed under it. -/
example :
    changeMap (changes basis result) [true] = some .remove ∧
      changeMap (changes basis result) [true, false] = none := by
  have removed : changes basis result true = .remove := changeEntry_remove _
  exact ⟨congrArg (flattenChange · []) removed, congrArg (flattenChange · [false]) removed⟩

/-- Read on path views, the one removal is a `drop` of the directory and of
each file under it. -/
example :
    denote basis (changes basis result) [true] = some none ∧
      denote basis (changes basis result) [true, true] = some none ∧
      denote basis (changes basis result) [true, false] = some none ∧
      denote basis (changes basis result) [false] = some (some (.leaf 2)) := by
  rw [denote_changes]
  decide

/-- Section 8.4 rejects a `null` for a path the basis lacks. -/
example : ¬ CanonicalMap basis (fun path => if path = [false] then some .remove else none) :=
  fun canonical => canonical.under.removes [false] rfl rfl

end Example

end FsDelta

/-! ## Axioms used by the main theorems -/

-- Level 1, pointwise.
#print axioms FsDelta.reconstruct
#print axioms FsDelta.between_identical
#print axioms FsDelta.incremental_replay
#print axioms FsDelta.replay_reversal
#print axioms FsDelta.materialize_overlay
#print axioms FsDelta.overlay_assoc
#print axioms FsDelta.between_canonical
#print axioms FsDelta.canonical_unique
#print axioms FsDelta.normalize_overlay_between

-- Level 2, change sets.
#print axioms FsDelta.view_injective
#print axioms FsDelta.applyChanges_changes
#print axioms FsDelta.changes_self
#print axioms FsDelta.applyChanges_successive
#print axioms FsDelta.applyChanges_revert
#print axioms FsDelta.composeChanges_changes
#print axioms FsDelta.changes_canonical
#print axioms FsDelta.canonicalChanges_unique

-- Level 2, change maps.
#print axioms FsDelta.changeMap_prefixFree
#print axioms FsDelta.changeMap_changes_self
#print axioms FsDelta.changeMap_changes_canonical
#print axioms FsDelta.applyMap_changeMap_changes
#print axioms FsDelta.canonicalMap_unique
#print axioms FsDelta.canonicalMap_iff

-- Refinement of level 2 to level 1.
#print axioms FsDelta.view_applyChanges
#print axioms FsDelta.denote_canonical
#print axioms FsDelta.denote_changes
#print axioms FsDelta.view_applyChanges_changes
#print axioms FsDelta.denote_composeChanges
#print axioms FsDelta.denote_of_key
#print axioms FsDelta.denote_of_no_key
#print axioms FsDelta.denote_remove
#print axioms FsDelta.denote_remove_self
#print axioms FsDelta.denote_set_self
