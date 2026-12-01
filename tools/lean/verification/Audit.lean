import Lean
import Lean.Util.CollectAxioms

/-! A scoped transitive axiom audit of named theorem roots. This imports no
Silmaril umbrella and never builds the library. The caller must refresh the
selected modules first. Independent kernel replay remains a separate CI check.
-/

open Lean

private def allowedAxioms (path : System.FilePath) : IO (Array String) := do
  let json ← IO.ofExcept <| Json.parse (← IO.FS.readFile path)
  let entries ← IO.ofExcept json.getArr?
  let mut names := #[]
  for entry in entries do
    let name ← IO.ofExcept <| (← IO.ofExcept (entry.getObjVal? "name")).getStr?
    let reason ← IO.ofExcept <| (← IO.ofExcept (entry.getObjVal? "reason")).getStr?
    if name == "sorryAx" || name.trimAscii.isEmpty || reason.trimAscii.isEmpty || names.contains name then
      throw <| IO.userError s!"invalid axiom allowance: {name}"
    names := names.push name
  return names

private def audit (roots : List Name) (allowed : Array String) : CoreM Json := do
  let mut records := #[]
  for name in roots do
    let .thmInfo _ ← getConstInfo name
      | throwError "{name} is not a theorem"
    let axioms := (← collectAxioms name).qsort Name.lt
    for axiomName in axioms do
      if axiomName == ``sorryAx || !allowed.contains axiomName.toString then
        throwError "{name}: unapproved axiom {axiomName}"
    records := records.push <| Json.mkObj [
      ("declaration", toJson name.toString),
      ("axioms", toJson (axioms.map Name.toString))]
  return Json.arr records

unsafe def main (args : List String) : IO UInt32 := do
  let policy :: moduleName :: first :: rest := args
    | throw <| IO.userError "usage: Audit.lean AXIOMS_JSON MODULE THEOREM [THEOREM ...]"
  let allowed ← allowedAxioms policy
  initSearchPath (← findSysroot)
  enableInitializersExecution
  let env ← importModules #[{ module := moduleName.toName }] {}
    (trustLevel := 1024) (loadExts := true) (level := .private)
  let (report, _) ← (audit ((first :: rest).map String.toName) allowed).toIO
    { fileName := "<verification-audit>", fileMap := default } { env }
  IO.println report.pretty
  return 0
