import TreeLaws

/-!
# CAS filesystem store boundary

Directory resolution, canonical root naming, and change-map decoding are
abstract interfaces. Replay below starts with an admitted directory and a
decoded change map. The last section models only the lazy Rust root checks,
not admission, and is deliberately separate from the typed replay contract.
-/

namespace CasFs.StoreLaws

open TreeLaws (DirectoryTree)

variable {Profile Cid Name Leaf : Type}

/-- Assign an abstract root name to a tree in a profile. -/
abbrev RootNaming (Profile Cid Name Leaf : Type) := Profile → DirectoryTree Name Leaf → Cid

/-- A partial resolver for verified abstract directory trees. -/
structure StoreView (Profile Cid Name Leaf : Type) (root : RootNaming Profile Cid Name Leaf) where
  /-- Resolve a directory tree by profile and root name when evidence is available. -/
  resolve : Profile → Cid → Option (DirectoryTree Name Leaf)
  /-- A successful resolution has the requested root name in that profile. -/
  sound : ∀ {profile cid tree}, resolve profile cid = some tree → root profile tree = cid

/-- Within one resolver and profile, resolved views agree exactly when root names agree. -/
theorem resolved_same_view_iff_same_cid {root : RootNaming Profile Cid Name Leaf}
    (store : StoreView Profile Cid Name Leaf root) {profile : Profile} {first second : Cid}
    {basis result : DirectoryTree Name Leaf} (basisFound : store.resolve profile first = some basis)
    (resultFound : store.resolve profile second = some result) :
    basis.view = result.view ↔ first = second := by
  constructor
  · intro same
    rw [← store.sound basisFound, ← store.sound resultFound, (TreeLaws.view_eq_iff _ _).mp same]
  · intro same
    subst second
    exact (TreeLaws.view_eq_iff _ _).mpr (Option.some.inj (basisFound.symm.trans resultFound))

/-- A store extension preserves every previous successful resolution. -/
def StoreView.Extends {root : RootNaming Profile Cid Name Leaf}
    (older newer : StoreView Profile Cid Name Leaf root) : Prop :=
  ∀ {profile cid tree}, older.resolve profile cid = some tree → newer.resolve profile cid = some tree

/-- Resolving a previously known root through a store extension gives the same view. -/
theorem resolved_view_unchanged {root : RootNaming Profile Cid Name Leaf}
    {older newer : StoreView Profile Cid Name Leaf root} (extension : older.Extends newer)
    {profile : Profile} {cid : Cid} {basis result : DirectoryTree Name Leaf}
    (oldFound : older.resolve profile cid = some basis) (newFound : newer.resolve profile cid = some result) :
    basis.view = result.view :=
  (TreeLaws.view_eq_iff _ _).mpr (Option.some.inj ((extension oldFound).symm.trans newFound))

/-- A delta after decoding its record and referenced change map. -/
structure Delta (Profile Cid Name Leaf : Type) where
  /-- The profile shared by the basis and result. -/
  profile : Profile
  /-- The required basis root name. -/
  basis : Cid
  /-- The required reconstructed root name. -/
  result : Cid
  /-- The decoded change map, not its encoded blocks. -/
  edits : FsDelta.ChangeMap Name Leaf

/-- A refused replay of an already decoded delta. -/
inductive ReplayError where
  /-- The delta is for a different profile. -/
  | profileMismatch
  /-- The supplied basis has a different root name. -/
  | basisMismatch
  /-- The change map is not canonical for the supplied basis. -/
  | noncanonical
  /-- The reconstructed tree has a different root name. -/
  | resultMismatch
  deriving DecidableEq

/-- Name both trees and produce their canonical decoded delta. -/
noncomputable def diff (root : RootNaming Profile Cid Name Leaf) (profile : Profile)
    (basis result : DirectoryTree Name Leaf) : Delta Profile Cid Name Leaf :=
  ⟨profile, root profile basis, root profile result, TreeLaws.diff basis result⟩

/-- Check the headers, change map and result when replaying a decoded delta. -/
noncomputable def apply [DecidableEq Profile] [DecidableEq Cid]
    (root : RootNaming Profile Cid Name Leaf) (profile : Profile) (basis : DirectoryTree Name Leaf)
    (delta : Delta Profile Cid Name Leaf) : Except ReplayError (DirectoryTree Name Leaf) := by
  classical
  exact
    if delta.profile ≠ profile then .error .profileMismatch
    else if delta.basis ≠ root profile basis then .error .basisMismatch
    else if ¬ FsDelta.CanonicalMap basis.entries delta.edits then .error .noncanonical
    else
      let result := TreeLaws.replay basis delta.edits
      if root profile result ≠ delta.result then .error .resultMismatch
      else .ok result

variable [DecidableEq Profile] [DecidableEq Cid]

/-- Replay succeeds exactly when all checks pass and the returned tree is the rewrite. -/
theorem apply_ok_iff (root : RootNaming Profile Cid Name Leaf) (profile : Profile)
    (basis result : DirectoryTree Name Leaf) (delta : Delta Profile Cid Name Leaf) :
    apply root profile basis delta = .ok result ↔
      delta.profile = profile ∧ delta.basis = root profile basis ∧
      FsDelta.CanonicalMap basis.entries delta.edits ∧
      root profile (TreeLaws.replay basis delta.edits) = delta.result ∧
      TreeLaws.replay basis delta.edits = result := by
  classical
  by_cases profileOk : delta.profile = profile <;>
    by_cases basisOk : delta.basis = root profile basis <;>
    by_cases canonical : FsDelta.CanonicalMap basis.entries delta.edits <;>
    by_cases resultOk : root profile (TreeLaws.replay basis delta.edits) = delta.result <;>
    simp [apply, profileOk, basisOk, canonical, resultOk]

/-- Applying the delta produced by diff reconstructs its target tree. -/
theorem apply_diff (root : RootNaming Profile Cid Name Leaf) (profile : Profile)
    (basis result : DirectoryTree Name Leaf) :
    apply root profile basis (diff root profile basis result) = .ok result := by
  apply (apply_ok_iff root profile basis result _).mpr
  exact ⟨rfl, rfl, TreeLaws.diff_canonical basis result,
    congrArg (root profile) (TreeLaws.replay_diff basis result), TreeLaws.replay_diff basis result⟩

/-- A successful replay uses exactly the canonical edits for the resulting tree. -/
theorem apply_ok_has_unique_canonical_edits (root : RootNaming Profile Cid Name Leaf) (profile : Profile)
    (basis result : DirectoryTree Name Leaf) (delta : Delta Profile Cid Name Leaf)
    (accepted : apply root profile basis delta = .ok result) : delta.edits = TreeLaws.diff basis result := by
  obtain ⟨_, _, canonical, _, replayed⟩ := (apply_ok_iff root profile basis result delta).mp accepted
  simpa only [replayed] using (TreeLaws.canonical_iff_diff_of_replay basis delta.edits).mp canonical

namespace LazyRoot

/-- Root shapes used to distinguish the lazy Rust check paths. -/
inductive Shape where
  /-- A valid directory root in the profile. -/
  | directory
  /-- A file manifest with the directory record's CID format but not its shape. -/
  | fileManifest
  /-- A CID that does not have the directory record format. -/
  | wrongFormat
  deriving DecidableEq

/-- Check the codec and hash format without loading or decoding the block. -/
def recordFormat : Shape → Bool
  | .directory | .fileManifest => true
  | .wrongFormat => false

/-- Require a root that actually decodes as a directory in this shape model. -/
def admitted : Shape → Bool
  | .directory => true
  | _ => false

/-- Check root shapes the way the lazy diff fast path checks them. -/
def diffPassesRootChecks (basis result : Shape) (equalCid : Bool) : Bool :=
  recordFormat basis && recordFormat result && (equalCid || (admitted basis && admitted result))

/-- Check the basis shape for replay, assuming the other delta checks pass. -/
def applyPassesRootChecks (basis : Shape) (hasEdits : Bool) : Bool :=
  recordFormat basis && (!hasEdits || admitted basis)

/-- A file manifest cannot be admitted as a directory. -/
theorem manifest_is_not_admitted : admitted .fileManifest = false := rfl

/-- Equal-CID diff and empty replay skip the file manifest's directory decode. -/
theorem same_manifest_skips_root_decode :
    diffPassesRootChecks .fileManifest .fileManifest true = true ∧
    applyPassesRootChecks .fileManifest false = true := ⟨rfl, rfl⟩

/-- Diff or replay that needs the directory shape rejects a file manifest. -/
theorem manifest_with_required_decode_fails (other : Shape) :
    diffPassesRootChecks .fileManifest other false = false ∧
    diffPassesRootChecks other .fileManifest false = false ∧
    applyPassesRootChecks .fileManifest true = false := by
  cases other <;> decide

/-- A no-op does not bypass rejection of the wrong CID format. -/
theorem wrong_format_is_rejected_even_on_noop :
    diffPassesRootChecks .wrongFormat .wrongFormat true = false ∧
    applyPassesRootChecks .wrongFormat false = false := ⟨rfl, rfl⟩

end LazyRoot

end CasFs.StoreLaws
