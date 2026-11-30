import Lean
import OciClosure

open Lean OciClosure

def amd : Platform := ⟨1, 1, none⟩
def arm : Platform := ⟨1, 2, some 8⟩

def index (id : Nat) : Descriptor := ⟨id, 1, .index⟩
def manifest (id : Nat) : Descriptor := ⟨id, 1, .manifest⟩
def blob (id : Nat) : Descriptor := ⟨id, 1, .blob⟩

def graph (alias : Nat) : Supply :=
  let matching : Edge := ⟨manifest 2, some amd, false⟩
  let alt := if alias = 1 then [matching]
    else if alias = 2 then [⟨manifest 11, some amd, false⟩] else []
  let layer : Edge := ⟨blob 6, none, false⟩
  [ (0, ⟨index 0, [⟨index 1, none, false⟩, ⟨manifest 7, none, true⟩,
          ⟨index 10, some arm, false⟩], false, none⟩)
  , (1, ⟨index 1, [⟨manifest 3, some arm, false⟩, matching] ++ alt, false, none⟩)
  , (2, ⟨manifest 2, [⟨blob 4, none, false⟩, layer], false, none⟩)
  , (3, ⟨manifest 3, [⟨blob 5, none, false⟩, layer], false, none⟩)
  , (4, ⟨blob 4, [], false, none⟩), (5, ⟨blob 5, [], false, none⟩)
  , (6, ⟨blob 6, [], false, none⟩)
  , (7, ⟨manifest 7, [⟨blob 8, none, false⟩, ⟨blob 9, none, false⟩], true, some 2⟩)
  , (8, ⟨blob 8, [], false, none⟩), (9, ⟨blob 9, [], false, none⟩)
  , (10, ⟨index 10, [], false, none⟩)
  , (11, ⟨manifest 11, [⟨blob 4, none, false⟩, layer], false, none⟩) ]

def modeName : Mode → String
  | .selected => "selected"
  | .all => "all"
  | .artifact => "artifact"

def failureName : Failure → String
  | .missing => "missing"
  | .digest => "digest"
  | .size => "size"
  | .media => "media"
  | .subject => "subject"
  | .ambiguous => "ambiguous"
  | .platform => "platform"
  | .budget => "budget"

def sortedIds (ids : List Nat) : List Nat :=
  ids.eraseDups.mergeSort (· ≤ ·)

def vector (name : String) (mode : Mode) (missing : List Nat := [])
    (bad : Option Nat := none) (alias : Nat := 0) (arch : Nat := 1) (subject : Nat := 2) : Json :=
  let supplied := (graph alias).filterMap fun (id, entry) =>
    if id ∈ missing then none
    else some (id, if bad = some id then { entry with observed := { entry.observed with digest := 100 } } else entry)
  let platform : Platform := ⟨1, arch, none⟩
  let root := if mode = .artifact then manifest 7 else index 0
  let result := run mode platform supplied root (some subject) 32
  let out := match result with
    | .error err => Json.mkObj [("failure", toJson (failureName err))]
    | .ok state => Json.mkObj [
        ("selected", toJson (state.selected.map (·.digest))),
        ("checked", toJson (sortedIds (state.checked.map (·.requested.digest)))),
        ("referenced", toJson (sortedIds (state.referenced.map (·.digest)))),
        ("whole", toJson (canPublishWhole mode root state))]
  Json.mkObj [("name", toJson name), ("mode", toJson (modeName mode)),
    ("missing", toJson missing), ("corrupt", toJson bad), ("alias", toJson alias),
    ("arch", toJson arch), ("subject", toJson subject), ("result", out)]

def main : IO Unit := IO.println <| (toJson [
  vector "selected nested path" .selected,
  vector "all platforms and opaque attestation" .all,
  vector "normalised arm64" .selected (arch := 2),
  vector "identical matching alias" .selected (alias := 1),
  vector "identical alias with a complete graph" .all (alias := 1),
  vector "different matching manifest" .selected (alias := 2),
  vector "unselected manifest and index unavailable" .all [3, 10],
  vector "unselected config and opaque payload unavailable" .all [5, 9],
  vector "required config unavailable" .all [4],
  vector "unselected corruption aborts the whole import" .all (bad := some 5),
  vector "selected import ignores alternate corruption" .selected (bad := some 5),
  vector "standalone referrer without fetching the subject" .artifact,
  vector "incomplete standalone referrer" .artifact [9],
  vector "referrer binds a different subject" .artifact (subject := 3),
  vector "corrupt referrer is rejected before parsing the subject" .artifact (bad := some 7) (subject := 3)
]).pretty
