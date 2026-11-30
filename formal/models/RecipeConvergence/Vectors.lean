import Lean
import RecipeConvergence

open Lean RecipeConvergence

private def file (path payload : String) : Member :=
  { path, kind := .file payload.toUTF8.toList }

private def late : Member :=
  { (file "etc/app" "start") with uid := 1001, gid := 2001, seconds := 120, nanos := 44 }

private def dir : Member :=
  { path := "etc", kind := .directory, mode := 0o755 }

private def link : Member :=
  { path := "link", kind := .symlink "etc/app", mode := 0o777, seconds := -1, nanos := 500000000 }

private def steady : Member := file "unmodified" "steady"
private def one : List Layer := [{ put := [link, late, steady, dir] }]
private def split : List Layer :=
  [ { put := [dir, file "etc/old" "erasable", file "etc/app" "before",
              file "remove-me" "before", steady] },
    { erase := [.whiteout "remove-me", .opaque "etc"], put := [link] },
    { put := [late] } ]
private def change : List Layer := [{ put := [steady, { late with kind := .file "Start".toUTF8.toList },
                                              dir, link] }]

private def memberJson (m : Member) : Json :=
  Json.mkObj <| [
    ("path", toJson m.path), ("mode", toJson m.mode), ("uid", toJson m.uid),
    ("gid", toJson m.gid), ("seconds", toJson m.seconds), ("nanos", toJson m.nanos)
  ] ++ (match m.kind with
    | .file bytes => [("kind", toJson "file"), ("bytes", toJson (bytes.map UInt8.toNat))]
    | .directory => [("kind", toJson "directory")]
    | .symlink target => [("kind", toJson "symlink"), ("target", toJson target)])

private def eraseJson : Erasure → Json
  | .whiteout p => Json.mkObj [("kind", toJson "whiteout"), ("path", toJson p)]
  | .opaque p => Json.mkObj [("kind", toJson "opaque"), ("path", toJson p)]

private def layerJson (layer : Layer) : Json :=
  Json.mkObj [("put", toJson (layer.put.map memberJson)), ("erase", toJson (layer.erase.map eraseJson))]

private def identicalSizes (a b : Fs) : List Nat :=
  a.filterMap fun {path, kind, ..} =>
    match kind, b.find? (fun other => other.path == path) with
    | .file bytes, some {kind := .file other, ..} =>
      if bytes = other then some bytes.length else none
    | _, _ => none

private def vector (name : String) (a b : List Layer) (ca cb : OciConfig) : Json := Id.run do
  let fsA := applyLayers a
  let fsB := applyLayers b
  let tarA := encodeCanonical 100 fsA
  let tarB := encodeCanonical 100 fsB
  let sameRoot := decide (project fsA = project fsB)
  let sizes := identicalSizes fsA fsB
  let chunks := (sizes.map (fun n => (n + 1048575) / 1048576)).sum
  let launchA := (toOciConfig (descriptor 0 ca)).launch
  let launchB := (toOciConfig (descriptor 0 cb)).launch
  return Json.mkObj [
    ("name", toJson name), ("epoch", toJson 100),
    ("a", toJson (a.map layerJson)), ("b", toJson (b.map layerJson)),
    ("entrypoint_a", toJson launchA.entrypoint), ("entrypoint_b", toJson launchB.entrypoint),
    ("normalised_a", toJson (tarA.members.map memberJson)),
    ("normalised_b", toJson (tarB.members.map memberJson)),
    ("trailers", toJson tarA.zeroBlocks),
    ("rootfs_equal", toJson sameRoot), ("tar_equal", toJson (decide (tarA = tarB))),
    ("identical_files", toJson sizes.length), ("identical_file_blocks", toJson chunks),
    ("shared_blocks", toJson chunks),
    ("runnable_equal", toJson (sameRoot && decide (ca.platform = cb.platform ∧ launchA = launchB)))
  ]

def main : IO Unit :=
  IO.println <| (toJson [
    vector "self" one one firstConfig firstConfig,
    vector "layer split" one split firstConfig firstConfig,
    vector "entrypoint counterexample" one split firstConfig secondConfig,
    vector "one byte changed" one change firstConfig firstConfig
  ]).pretty
