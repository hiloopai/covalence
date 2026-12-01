import Lake.Toml
import Lean.Data.Json

/- Align Lean and Mathlib with a CSLib revision, then refresh, build, and audit. -/

open Lean

namespace UpdateDeps

private def fetch (url : String) : IO String := do
  let result ← IO.Process.output {
    cmd := "curl"
    args := #["--fail", "--silent", "--show-error", "--location", "--max-time", "30",
      "--user-agent", "silmaril-update-deps", url]
  }
  if result.exitCode != 0 then
    throw <| IO.userError s!"Failed to fetch {url}: {result.stderr.trimAscii}"
  return result.stdout

private def isCommit (s : String) : Bool :=
  s.length == 40 && s.toList.all Char.isHexDigit

private def checkedCommit (s : String) : IO String := do
  unless isCommit s do
    throw <| IO.userError s!"Expected a full Git commit SHA, received: {s}"
  return s.toLower

private def urlEncode (s : String) : String :=
  s.toUTF8.foldl (init := "") fun out byte =>
    let n := byte.toNat
    let c := Char.ofNat n
    if c.isAlphanum || c == '-' || c == '_' || c == '.' || c == '~' then
      out.push c
    else
      let hex := fun n => Char.ofNat (if n < 10 then '0'.toNat + n else 'A'.toNat + n - 10)
      ((out.push '%').push (hex (n / 16))).push (hex (n % 16))

private def jsonString (json : Json) (key : String) : IO String :=
  IO.ofExcept <| json.getObjValAs? String key

private def resolve (revision : String) : IO (String × String × String) := do
  let cslib ← if isCommit revision then checkedCommit revision else do
    let response ← fetch s!"https://api.github.com/repos/leanprover/cslib/commits/{urlEncode revision}"
    checkedCommit (← jsonString (← IO.ofExcept <| Json.parse response) "sha")
  let source := s!"https://raw.githubusercontent.com/leanprover/cslib/{cslib}"
  let toolchain := (← fetch s!"{source}/lean-toolchain").trimAscii.copy
  if toolchain.isEmpty || toolchain.contains '\n' || toolchain.contains '\r' then
    throw <| IO.userError "Expected one Lean toolchain in CSLib's lean-toolchain"
  let manifest ← IO.ofExcept <| Json.parse (← fetch s!"{source}/lake-manifest.json")
  let packages ← IO.ofExcept <| manifest.getObjValAs? (Array Json) "packages"
  let pins := packages.filter fun p => (p.getObjValAs? String "name").toOption == some "mathlib"
  unless pins.size == 1 do
    throw <| IO.userError "Expected exactly one Mathlib dependency in CSLib's manifest"
  let mathlib ← checkedCommit (← jsonString pins[0]! "rev")
  let mathlibToolchain ← fetch
    s!"https://raw.githubusercontent.com/leanprover-community/mathlib4/{mathlib}/lean-toolchain"
  unless toolchain == mathlibToolchain.trimAscii.copy do
    throw <| IO.userError "CSLib and its pinned Mathlib use different Lean toolchains"
  return (cslib, mathlib, toolchain)

private def updatePins (original cslib mathlib : String) : IO String := do
  let table ← match ← (Lake.Toml.loadToml (Parser.mkInputContext original "lakefile.toml")).toBaseIO with
    | .ok table => pure table
    | .error messages =>
      let details ← messages.toList.mapM (·.toString)
      throw <| IO.userError (String.intercalate "\n" details)
  let some (.array _ dependencies) := table.find? `require
    | throw <| IO.userError "Expected [[require]] dependencies in lakefile.toml"
  let mut updated := original
  for (name, revision) in #[("cslib", cslib), ("mathlib", mathlib)] do
    let matchedDeps := dependencies.filter fun
      | .table _ dep => match dep.find? `name with
        | some (.string _ value) => value == name
        | _ => false
      | _ => false
    unless matchedDeps.size == 1 do
      throw <| IO.userError s!"Expected exactly one {name} dependency in lakefile.toml"
    let .table _ dep := matchedDeps[0]!
      | throw <| IO.userError s!"Expected a table for {name}"
    let some (.string _ oldRevision) := dep.find? `rev
      | throw <| IO.userError s!"Expected an explicit {name} revision in lakefile.toml"
    let oldPin := s!"rev = \"{oldRevision}\""
    unless (updated.splitOn oldPin).length == 2 do
      throw <| IO.userError s!"Expected one explicit {name} revision in lakefile.toml"
    updated := updated.replace oldPin s!"rev = \"{revision}\""
  return updated

private def runLake (toolchain : String) (args : Array String) : IO UInt32 := do
  -- `lake env` supplied paths for the old toolchain; let Elan select the new one.
  let env := #["ELAN_TOOLCHAIN", "LAKE", "LAKE_HOME", "LAKE_CACHE_DIR", "LAKE_OVERRIDE_LEAN",
    "LEAN", "LEAN_SYSROOT", "LEAN_GITHASH", "LEAN_AR", "LEAN_CC", "LEAN_PATH", "LEAN_SRC_PATH",
    "LD_LIBRARY_PATH", "DYLD_LIBRARY_PATH"]
    |>.map (fun key => (key, none))
  let child ← IO.Process.spawn {
    cmd := (← IO.getEnv "ELAN").getD "elan"
    args := #["run", "--install", toolchain, "lake"] ++ args
    env
  }
  child.wait

private def update (revision : String) : IO UInt32 := do
  let (cslib, mathlib, toolchain) ← resolve revision
  let updated ← updatePins (← IO.FS.readFile "lakefile.toml") cslib mathlib
  -- Resolve and validate all upstream metadata and local pins before writing.
  IO.FS.writeFile "lakefile.toml" updated
  IO.FS.writeFile "lean-toolchain" (toolchain ++ "\n")
  IO.println s!"Lean: {toolchain}\nMathlib: {mathlib}\nCSLib: {cslib}"
  (← IO.getStdout).flush
  -- Keep the toolchain already validated against CSLib and its Mathlib pin.
  for args in #[#["--keep-toolchain", "update"], #["exe", "cache", "get"],
      #["build", "--wfail"], #["lint"]] do
    let code ← runLake toolchain args
    if code != 0 then return code
  return 0

def main (args : List String) : IO UInt32 := do
  if args == ["--help"] || args == ["-h"] then
    IO.println "Usage: lake env lean --run scripts/UpdateDeps.lean [CSLIB_REVISION]\n\nAlign Lean and Mathlib with a CSLib commit, tag, or branch (default: main),\nthen run lake --keep-toolchain update, cache get, build --wfail, and lint.\nRequires curl and Elan."
    return 0
  let revision ← match args with
    | [] => pure "main"
    | [revision] =>
      if revision.isEmpty || revision.startsWith "-" then
        IO.eprintln "Expected a CSLib commit, tag, or branch. Use --help for usage."
        return 2
      pure revision
    | _ =>
      IO.eprintln "Expected at most one CSLib revision. Use --help for usage."
      return 2
  try update revision catch error =>
    IO.eprintln s!"Dependency update failed: {error}"
    return 1

end UpdateDeps

def main := UpdateDeps.main
