import Lake.CLI.Main
import Lean.Util.CollectAxioms

/-!
Audit every declaration defined in the Silmaril library against an explicit axiom policy.
Module ownership includes private declarations and extensions of upstream namespaces.

`lake lint -- <module-list>` audits only the modules listed in the file, one name per line;
`sil check --pr` passes the modules its replay ledger does not cover.
-/

open Lean Lake

structure AllowedAxiom where
  name : String
  reason : String
  deriving FromJson

def readAllowedAxioms : IO (Array String) := do
  let json ← IO.ofExcept <| Json.parse (← IO.FS.readFile "scripts/axioms.json")
  let entries : Array AllowedAxiom ← IO.ofExcept <| fromJson? json
  let mut names := #[]
  for entry in entries do
    if entry.name == "sorryAx" then
      throw <| IO.userError "sorryAx cannot be allowed"
    if entry.name.trimAscii.isEmpty || entry.reason.trimAscii.isEmpty then
      throw <| IO.userError "each allowed axiom needs a name and a reason"
    if names.contains entry.name then
      throw <| IO.userError s!"duplicate allowed axiom: {entry.name}"
    names := names.push entry.name
  return names

def libraryModules : IO (Array Name) := do
  let (elanInstall?, leanInstall?, lakeInstall?) ← findInstall?
  let config ← MonadError.runEIO <| mkLoadConfig { elanInstall?, leanInstall?, lakeInstall? }
  let some workspace ← loadWorkspace config |>.toBaseIO
    | throw <| IO.userError "could not load the Lake workspace"
  let some library := workspace.root.findLeanLib? `Silmaril
    | throw <| IO.userError "could not find the Silmaril library"
  let modules := (← library.getModuleArray).map Lake.Module.name
  if modules.isEmpty then
    throw <| IO.userError "no Silmaril modules found"
  return modules

def checkDeclarations (modules : Array Name) (allowed : Array String) : CoreM Bool := do
  let env ← getEnv
  let owned := modules.foldl (·.insert ·) NameSet.empty
  let declarations := env.constants.fold (init := #[]) fun names name _ =>
    match env.getModuleIdxFor? name with
    | some idx =>
      if owned.contains env.header.modules[idx]!.module then names.push name else names
    | none => names
  let mut failed := false
  let mut used : NameSet := {}
  for name in declarations.qsort Name.lt do
    for axiomName in ← collectAxioms name do
      used := used.insert axiomName
      if axiomName == ``sorryAx then
        IO.eprintln s!"{name}: depends on sorryAx"
        failed := true
      else if !allowed.contains axiomName.toString then
        IO.eprintln s!"{name}: unapproved axiom {axiomName}"
        failed := true
  IO.println s!"Audited {declarations.size} declarations in {modules.size} Silmaril modules."
  IO.println s!"Axioms used: {used.toArray.qsort Name.lt}"
  return failed

unsafe def main (args : List String) : IO UInt32 := do
  let allowed ← readAllowedAxioms
  let modules ← match args with
    | [] => libraryModules
    | [list] => pure <| (← IO.FS.lines list).filter (!·.isEmpty) |>.map String.toName
    | _ => throw <| IO.userError "usage: lake lint [-- <module-list>]"
  -- Always refresh artifacts: linting must not accept a stale successful build.
  let build ← IO.Process.spawn {
    cmd := (← IO.getEnv "LAKE").getD "lake"
    args := #["build", "Silmaril"]
  }
  let status ← build.wait
  if status != 0 then return status
  initSearchPath (← findSysroot)
  enableInitializersExecution
  let env ← importModules (modules.map fun module => { module }) {}
    (trustLevel := 1024) (loadExts := true) (level := .private)
  let (failed, _) ← (checkDeclarations modules allowed).toIO
    { fileName := "<lint>", fileMap := default } { env }
  return if failed then 1 else 0
