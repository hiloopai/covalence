import Lean

/-! Integration tests for the axiom audit, using isolated Lean packages without downloads. -/

open Lean System

namespace TestLint

def write (root : FilePath) (name contents : String) : IO Unit := do
  let path := root / name
  if let some parent := path.parent then IO.FS.createDirAll parent
  IO.FS.writeFile path contents

def package (repo root : FilePath) (dependency : String := "") : IO Unit := do
  IO.FS.createDirAll (root / "Silmaril")
  write root "lean-toolchain" (← IO.FS.readFile (repo / "lean-toolchain"))
  write root "scripts/axioms.json" (← IO.FS.readFile (repo / "scripts/axioms.json"))
  write root "lakefile.toml" (r#"
name = "lint_fixture"
defaultTargets = ["Silmaril"]

[leanOptions]
warningAsError = true

[[lean_lib]]
name = "Silmaril"
globs = ["Silmaril.*"]
"# ++ dependency)

def audit (binary root : FilePath) (label : String) (rejected : Array String := #[]) :
    IO String := do
  let result ← IO.Process.output {
    cmd := (← IO.getEnv "LAKE").getD "lake"
    args := #["env", binary.toString]
    cwd := some root
  }
  let output := result.stdout ++ result.stderr
  let missing := rejected.filter (!output.contains ·)
  if rejected.isEmpty then
    unless result.exitCode == 0 do
      throw <| IO.userError s!"{label}: expected success; exit={result.exitCode}\n{output}"
  else if result.exitCode == 0 || !missing.isEmpty then
    throw <| IO.userError s!"{label}: expected rejection; exit={result.exitCode}, \
      missing={missing}\n{output}"
  IO.println s!"PASS: {label}"
  (← IO.getStdout).flush
  return output

def allowance (name reason : String) : Json :=
  Json.mkObj [("name", toJson name), ("reason", toJson reason)]

def fixtures (repo binary temporary : FilePath) : IO Unit := do
  let root := temporary / "local"
  package repo root
  write root "Silmaril.lean" "module\npublic import Silmaril.Basic\n"
  let clean := "module\npublic import Lean\n\n\
    namespace Silmaril\n\
    public theorem clean : True := .intro\n\
    public theorem native : (List.range 10).length = 10 := by native_decide\n\
    public axiom customAssumption : True\n\
    public theorem usesCustomAssumption : True := customAssumption\n\
    end Silmaril\n"
  write root "Silmaril/Basic.lean" clean
  write root "Silmaril/Orphan.lean"
    "module\npublic theorem Silmaril.orphan : True := .intro\n"
  let output ← audit binary root "native and custom axioms require explicit review" #[
    "Silmaril.native: unapproved axiom ",
    "Silmaril.usesCustomAssumption: unapproved axiom Silmaril.customAssumption"
  ]
  let some native := (output.splitOn "\n").findSome? (fun line =>
      (line.dropPrefix? "Silmaril.native: unapproved axiom ").map (·.trimAscii.toString))
    | throw <| IO.userError s!"Could not identify the native proof's exact axiom:\n{output}"
  let policy := root / "scripts/axioms.json"
  let json ← IO.ofExcept <| Json.parse (← IO.FS.readFile policy)
  let allowed := (← IO.ofExcept json.getArr?) ++ #[
    allowance native "Review this fixture's native_decide computation.",
    allowance "Silmaril.customAssumption" "Explicit assumption for this fixture."
  ]
  IO.FS.writeFile policy (Json.arr allowed).pretty
  discard <| audit binary root
    "clean proofs and individually reviewed native/custom axioms are accepted"

  IO.FS.writeFile policy (Json.arr (allowed.push
    (allowance "sorryAx" "An attempted bypass must be rejected."))).pretty
  discard <| audit binary root "sorryAx cannot be approved even in a clean package"
    #["sorryAx cannot be allowed"]
  IO.FS.writeFile policy (Json.arr allowed).pretty

  for mod in #["Basic", "Orphan"] do
    let artifact := root / s!".lake/build/lib/lean/Silmaril/{mod}.olean"
    unless ← artifact.pathExists do
      throw <| IO.userError s!"Stale-artifact fixture was not built: {artifact}"
  -- Keep the successful artifacts while changing their sources. Rebuilding must expose every
  -- hole despite warning suppression, privacy, missing root imports, and foreign namespaces.
  write root "Silmaril/Basic.lean" (clean ++ "\n\
    set_option warn.sorry false\n\
    public theorem Silmaril.directHole : True := by sorry\n\
    public theorem Silmaril.injectedHole : True := sorryAx True false\n\
    private theorem Silmaril.privateHole : True := by sorry\n\
    public theorem Nat.outsideNamespaceHole : True := by sorry\n")
  write root "Silmaril/Orphan.lean" "module\nset_option warn.sorry false\n\
    public theorem Silmaril.orphanHole : True := by sorry\n"
  discard <| audit binary root
    "stale artifacts rebuild; suppressed, private, orphan, and foreign-namespace holes fail"
    (#["Silmaril.directHole", "Silmaril.injectedHole", "Silmaril.privateHole", "Silmaril.orphanHole",
      "Nat.outsideNamespaceHole"].map (fun name => s!"{name}: depends on sorryAx"))

  let root := temporary / "transitive"
  package repo root r#"
[[require]]
name = "audit_helper"
path = "helper"
"#
  write root "helper/lakefile.toml" r#"
name = "audit_helper"
[[lean_lib]]
name = "FixtureHelper"
"#
  write root "helper/FixtureHelper.lean" "module\nset_option warn.sorry false\n\
    public theorem FixtureHelper.hole : True := by sorry\n\
    public theorem FixtureHelper.indirect : True := FixtureHelper.hole\n"
  write root "Silmaril.lean" "module\npublic import FixtureHelper\n\
    public theorem Silmaril.transitiveHole : True := FixtureHelper.indirect\n"
  discard <| audit binary root "sorry dependencies through another package are rejected"
    #["Silmaril.transitiveHole: depends on sorryAx"]

end TestLint

def main : IO Unit := do
  let repo ← IO.currentDir
  let binary := repo / ".lake/build/bin/lint"
  unless ← binary.pathExists do
    throw <| IO.userError "Build the audit executable first: lake build lint"
  IO.FS.withTempDir (TestLint.fixtures repo binary)
