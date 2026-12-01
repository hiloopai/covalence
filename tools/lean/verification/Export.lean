import Silmaril.Verification.Export

/-! Export a compiled module's registered verification records as deterministic
JSON. This is an environment inspector, not an independent kernel replay. -/

open Lean

unsafe def main (args : List String) : IO UInt32 := do
  let moduleName :: selected := args
    | throw <| IO.userError "usage: Export.lean MODULE [VERIFICATION_RECORD ...]"
  initSearchPath (← findSysroot)
  enableInitializersExecution
  -- Load executable representation data as well as declaration statements.
  let env ← importModules #[{ module := moduleName.toName, isMeta := true }] {}
    (trustLevel := 1024) (loadExts := true) (level := .private)
  let (report, _) ← (Silmaril.Verification.Export.exportJson
    (selected.toArray.map String.toName)).run' {} {} |>.toIO
      { fileName := "<verification-export>", fileMap := default } { env }
  IO.println report.pretty
  return 0
