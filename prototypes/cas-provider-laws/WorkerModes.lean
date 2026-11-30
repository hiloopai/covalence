import FsDeltaLaws
import ModelCheck

/-! The x3 profile's pointwise tree observations. The empty path represents
the root directory's own metadata. Numeric principals belong to the mount;
the immutable record contains only its payload and nine permission bits. -/
namespace WorkerModes

abbrev Mode := Fin 512
structure Record where
  payload : Nat
  mode : Mode
  deriving DecidableEq

abbrev Tree := FsDelta.PathView (List Nat) Record
structure Workspace where
  owner : Nat
  entries : Tree

def snapshot (ws : Workspace) : Tree := ws.entries
def restore (uid : Nat) (tree : Tree) : Workspace := ⟨uid, tree⟩

/-- Restoring on a host with a different UID leaves even the root's mode unchanged. -/
theorem restore_modes (ws : Workspace) (uid : Nat) (path : List Nat) :
    ((restore uid (snapshot ws)).entries path).map Record.mode = (ws.entries path).map Record.mode := rfl

/-- A metadata-only change at a path requires a put even when its payload is unchanged. -/
theorem mode_only_put (before after : Tree) (path : List Nat) (data : Nat) (a b : Mode)
    (old : before path = some ⟨data, a⟩) (new : after path = some ⟨data, b⟩) (hne : a ≠ b) :
    FsDelta.between before after path = some (some ⟨data, b⟩) := by
  simp [FsDelta.between, FsDelta.recordChange, old, new, Ne.symm hne]

theorem restore_delta (before after : Tree) (uid : Nat) :
    (restore uid (FsDelta.materialize before (FsDelta.between before after))).entries = after := by
  rw [FsDelta.reconstruct]; rfl

/-- [requested, umask, effective, chmod, delta needed] cases for the Rust snapshot oracle. -/
def document (_ : Nat) : ModelCheck.Json :=
  .arr ([(438, 63, 416), (438, 18, 420), (511, 23, 1), (384, 0, 0), (365, 0, 256)].map fun (req, mask, chmod) =>
    let created := req &&& (511 ^^^ mask)
    .arr [.num req, .num mask, .num created, .num chmod, .bool (created != chmod)])

end WorkerModes
