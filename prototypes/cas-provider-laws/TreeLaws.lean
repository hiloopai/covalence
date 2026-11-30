import FsDeltaLaws

/-!
# Directory-rooted CAS filesystem trees

The root is a directory, not an entry. The stored edits are change-map
entries, whereas the pointwise edits describe all affected observations.
-/

namespace CasFs.TreeLaws

/-- An abstract tree whose root is a directory, never a leaf. -/
structure DirectoryTree (Name Leaf : Type) where
  /-- The entries at the root, keyed by name. -/
  entries : FsDelta.Dir Name Leaf

variable {Name Leaf : Type}

/-- Observe each non-root path in a directory-rooted tree. -/
def DirectoryTree.view (tree : DirectoryTree Name Leaf) :
    FsDelta.PathView (List Name) (FsDelta.Obs Leaf) :=
  FsDelta.view tree.entries

/-- The root path has no entry observation. -/
theorem root_is_not_an_observation (tree : DirectoryTree Name Leaf) :
    tree.view [] = none := rfl

/-- Complete path views are equal exactly when their abstract trees are equal. -/
theorem view_eq_iff (basis result : DirectoryTree Name Leaf) :
    basis.view = result.view ↔ basis = result := by
  constructor
  · cases basis with
    | mk before =>
      cases result with
      | mk after =>
        intro same
        exact congrArg DirectoryTree.mk (FsDelta.view_injective same)
  · exact congrArg DirectoryTree.view

/-- Produce the canonical change map from one directory tree to another. -/
noncomputable def diff (basis result : DirectoryTree Name Leaf) : FsDelta.ChangeMap Name Leaf :=
  FsDelta.changeMap (FsDelta.changes basis.entries result.entries)

/-- Rewrite a directory tree with an abstract change map, without validation. -/
def replay (basis : DirectoryTree Name Leaf) (edits : FsDelta.ChangeMap Name Leaf) :
    DirectoryTree Name Leaf :=
  ⟨FsDelta.applyMap basis.entries edits⟩

/-- A generated change map satisfies the canonical replay rules. -/
theorem diff_canonical (basis result : DirectoryTree Name Leaf) :
    FsDelta.CanonicalMap basis.entries (diff basis result) :=
  FsDelta.changeMap_changes_canonical basis.entries result.entries

/-- A generated change map never edits the root path. -/
theorem diff_has_no_root_edit (basis result : DirectoryTree Name Leaf) :
    diff basis result [] = none :=
  (diff_canonical basis result).root

/-- An edited path has no edited descendants in the generated map. -/
theorem diff_is_prefix_free (basis result : DirectoryTree Name Leaf) {path suffix : List Name}
    {edit : FsDelta.PathEdit Name Leaf} (present : diff basis result path = some edit)
    (nonempty : suffix ≠ []) : diff basis result (path ++ suffix) = none :=
  FsDelta.changeMap_prefixFree present nonempty

/-- Diffing a tree against itself gives an empty change map. -/
theorem diff_self (tree : DirectoryTree Name Leaf) : diff tree tree = fun _ => none :=
  FsDelta.changeMap_changes_self tree.entries

/-- Replaying a generated change map reconstructs its declared target tree. -/
theorem replay_diff (basis result : DirectoryTree Name Leaf) : replay basis (diff basis result) = result := by
  cases result with
  | mk entries => exact congrArg DirectoryTree.mk (FsDelta.applyMap_changeMap_changes basis.entries entries)

/-- A canonical change map is exactly the diff to the tree it reconstructs. -/
theorem canonical_iff_diff_of_replay (basis : DirectoryTree Name Leaf)
    (edits : FsDelta.ChangeMap Name Leaf) :
    FsDelta.CanonicalMap basis.entries edits ↔ edits = diff basis (replay basis edits) :=
  FsDelta.canonicalMap_iff basis.entries edits

/-- The canonical structured changes denote the pointwise overlay. -/
theorem changes_denote_overlay [DecidableEq Leaf] (basis result : DirectoryTree Name Leaf) :
    FsDelta.denote basis.entries (FsDelta.changes basis.entries result.entries) =
      FsDelta.between basis.view result.view :=
  FsDelta.denote_changes basis.entries result.entries

/-- Structured replay and pointwise overlay replay produce the same view. -/
theorem replay_views_agree [DecidableEq Leaf] (basis result : DirectoryTree Name Leaf) :
    (replay basis (diff basis result)).view =
      FsDelta.materialize basis.view (FsDelta.between basis.view result.view) := by
  rw [replay_diff, FsDelta.reconstruct]

end CasFs.TreeLaws
