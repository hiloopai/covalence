import ModelCheck

/-! The local tree API's admission and receipt transitions. CIDs
are abstract names; payload is an ordered, deduplicated closure. The world
assigns a root to each instant, not to each path read. An immutable cut or a
truthful caller assertion supplies an instant. SQLite's sync and filesystem
quiescence are refinement assumptions, not provided by this model. Path
resolution and verification of the saved closure are inputs, not modeled I/O. -/
namespace TreeApi

inductive Source where
  | immutable (instant : Nat)
  | asserted (instant : Nat)
  | scan (observed : Nat)
  deriving DecidableEq

def capture (world : Nat → Nat) (strict : Bool) (source : Source) : Option Nat :=
  match source with
  | .immutable instant | .asserted instant => some (world instant)
  | .scan root => if strict then none else some root

theorem strict_is_a_cut (world : Nat → Nat) (source : Source) (root : Nat)
    (h : capture world true source = some root) : ∃ instant, world instant = root := by
  cases source with
  | immutable instant => exact ⟨instant, by simpa [capture] using h⟩
  | asserted instant => exact ⟨instant, by simpa [capture] using h⟩
  | scan observed => simp [capture] at h

theorem strict_rejects_scan (world : Nat → Nat) (root : Nat) :
    capture world true (.scan root) = none := rfl

def hashOnly (root : Nat) (destination : List Nat) := (root, destination, ([] : List Nat))

theorem hash_does_not_put (root : Nat) (destination : List Nat) :
    (hashOnly root destination).2 = (destination, []) := rfl

structure Receipt where
  binding : Nat
  root : Nat
  originalWrites : List Nat
  deriving DecidableEq

def missing (closure present : List Nat) : List Nat :=
  closure.filter (fun block => !present.contains block)

inductive Destination where
  | volatile
  | sqlite (withinCurrentSource : Bool)

inductive CopyError where
  | volatileDestination
  | bindingMismatch
  | savedClosureUnverifiable
  | nestedDestination
  | unpublished
  deriving DecidableEq

/-- One destination and request-ID slot. Replay uses today's verification of
the saved closure, not today's source or a new publication barrier. A failed
first publication may still leave unacknowledged payload blocks. -/
def copy (prior : Option Receipt) (binding root : Nat) (closure present : List Nat)
    (dest : Destination) (savedClosureVerified verifiedAndSynced : Bool) :
    Except CopyError (Receipt × List Nat) :=
  match dest with
  | .volatile => .error .volatileDestination
  | .sqlite nested =>
    match prior with
    | some saved =>
      if saved.binding ≠ binding then .error .bindingMismatch
      else if savedClosureVerified then .ok (saved, [])
      else .error .savedClosureUnverifiable
    | none =>
      if nested then .error .nestedDestination
      else if verifiedAndSynced then
        let writes := missing closure present
        .ok (⟨binding, root, writes⟩, writes)
      else .error .unpublished

theorem replay_same_outcome (saved : Receipt) (newRoot : Nat) (closure present : List Nat)
    (nested barrier : Bool) :
    copy (some saved) saved.binding newRoot closure present (.sqlite nested) true barrier =
      .ok (saved, []) := by
  simp [copy]

theorem replay_requires_current_verification (saved : Receipt) (newRoot : Nat)
    (closure present : List Nat) (nested barrier : Bool) :
    copy (some saved) saved.binding newRoot closure present (.sqlite nested) false barrier =
      .error .savedClosureUnverifiable := by
  simp [copy]

theorem rejects_changed_binding (saved : Receipt) (binding root : Nat) (closure present : List Nat)
    (nested verified barrier : Bool) (different : saved.binding ≠ binding) :
    copy (some saved) binding root closure present (.sqlite nested) verified barrier =
      .error .bindingMismatch := by
  simp [copy, different]

theorem rejects_new_nested_destination (binding root : Nat) (closure present : List Nat)
    (verified barrier : Bool) :
    copy none binding root closure present (.sqlite true) verified barrier =
      .error .nestedDestination := rfl

theorem rejects_volatile_destination (prior : Option Receipt) (binding root : Nat)
    (closure present : List Nat) (verified barrier : Bool) :
    copy prior binding root closure present .volatile verified barrier =
      .error .volatileDestination := rfl

theorem unverified_or_unsynced_has_no_receipt (binding root : Nat) (closure present : List Nat)
    (verified : Bool) :
    copy none binding root closure present (.sqlite false) verified false =
      .error .unpublished := rfl

theorem complete_has_no_missing (closure present : List Nat)
    (complete : ∀ b ∈ closure, present.contains b = true) : missing closure present = [] := by
  simpa [missing] using (show ∀ b ∈ closure, b ∈ present from fun b hb => by
    simpa using complete b hb)

theorem complete_copy_no_puts (binding root : Nat) (closure present : List Nat)
    (complete : ∀ b ∈ closure, present.contains b = true) :
    copy none binding root closure present (.sqlite false) false true =
      .ok (⟨binding, root, []⟩, []) := by
  simp [copy, complete_has_no_missing closure present complete]

private def success {α : Type} (result : Except CopyError α) : Option α :=
  match result with
  | .ok value => some value
  | .error _ => none

def document (_ : Nat) : ModelCheck.Json :=
  let world := id
  let captures := [("host", Source.scan 1, true), ("host", .scan 1, false),
    ("asserted", .asserted 1, true), ("immutable", .immutable 1, true),
    ("captured-scan", .scan 1, true)]
  let complete := success (copy none 1 1 [2, 1] [1, 2] (.sqlite false) false true)
  let saved := (success (copy none 1 1 [2, 1] [] (.sqlite false) false true)).map Prod.fst
  let retry := success (copy saved 1 2 [3, 2] [1, 2] (.sqlite true) true false)
  .obj [
    ("capture", .arr (captures.map fun (name, source, strict) =>
      .arr [.str name, .bool strict, .bool (capture world strict source).isSome])),
    ("hash_puts", .num (hashOnly 1 [1]).2.2.length),
    ("complete_puts", .num ((complete.map (fun r => r.2.length)).getD 999)),
    ("replay_same_receipt", .bool ((retry.map Prod.fst) == saved)),
    ("replay_puts", .num ((retry.map (fun r => r.2.length)).getD 999)),
    ("changed_binding_succeeds", .bool (success (copy saved 2 1 [2, 1] [1, 2] (.sqlite false) true true)).isSome),
    ("unverified_replay_succeeds", .bool (success (copy saved 1 2 [3, 2] [1] (.sqlite false) false true)).isSome),
    ("first_outside_succeeds", .bool saved.isSome),
    ("first_nested_succeeds", .bool (success (copy none 1 1 [2, 1] [] (.sqlite true) false true)).isSome),
    ("volatile_succeeds", .bool (success (copy none 1 1 [2, 1] [] .volatile false true)).isSome)]

end TreeApi
