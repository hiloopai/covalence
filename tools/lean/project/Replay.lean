import Lean

/-!
Kernel-replays exactly the modules listed in a file, one name per line.

`leanchecker M` replays every module whose name has `M` as a prefix, so naming
a rebuilt umbrella module such as `Silmaril` would replay the whole library.
`sil replay --changed` uses this script instead to replay only the modules a
change touched. The replay itself is `LeanChecker.replayFromImports` from the
toolchain's `src/lean/LeanChecker.lean`, except that modules declaring no
constants are skipped without importing their dependencies.

Usage: `lake env lean --run scripts/Replay.lean <module-list>`
-/

open Lean

unsafe def replayFromImports (module : Name) : IO Unit := do
  let mFile ← findOLean module
  unless (← mFile.pathExists) do
    throw <| IO.userError s!"object file '{mFile}' of module {module} does not exist"
  -- Load all module data parts (exported, server, private)
  let mut fnames := #[mFile]
  let sFile := OLeanLevel.server.adjustFileName mFile
  if (← sFile.pathExists) then
    fnames := fnames.push sFile
    let pFile := OLeanLevel.private.adjustFileName mFile
    if (← pFile.pathExists) then
      fnames := fnames.push pFile
  let parts ← readModuleDataParts fnames
  if h : parts.size = 0 then throw <| IO.userError "failed to read module data" else
  let (mod, _) := parts[0]
  -- Replaying nothing cannot fail, and importing an umbrella module's
  -- closure (the whole library, for `Silmaril`) is most of the cost.
  if parts[parts.size-1].1.constNames.isEmpty then
    return
  let (_, s) ← importModulesCore mod.imports |>.run
  let env ← finalizeImport s mod.imports {} 0 false false (isModule := true)
  let mut newConstants := {}
  -- Collect constants from last ("most private") part, which subsumes all prior ones
  for name in parts[parts.size-1].1.constNames, ci in parts[parts.size-1].1.constants do
    newConstants := newConstants.insert name ci
  discard <| env.toKernelEnv.replay newConstants
  env.freeRegions

unsafe def main (args : List String) : IO UInt32 := do
  let [list] := args
    | IO.eprintln "usage: lean --run scripts/Replay.lean <module-list>"; return 2
  initSearchPath (← findSysroot)
  let modules := (← IO.FS.lines list).filter (!·.isEmpty)
  let mut names := #[]
  for module in modules do
    let name := module.toName
    if name.isAnonymous then
      IO.eprintln s!"replay: not a module name: {module}"
      return 1
    names := names.push name
  -- As in leanchecker: one task per module on Lean's thread pool, so
  -- LEAN_NUM_THREADS bounds how many modules replay (and hold memory) at once.
  let mut tasks := #[]
  for name in names do
    tasks := tasks.push (name, ← IO.asTask (replayFromImports name))
  for (name, task) in tasks, i in [1:tasks.size + 1] do
    match task.get with
    | .ok () => IO.println s!"replay: [{i}/{tasks.size}] {name}"
    | .error e =>
      IO.eprintln s!"leanchecker found a problem in {name}"
      throw e
  return 0
