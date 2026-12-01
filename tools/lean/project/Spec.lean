import Lake.CLI.Main
import Lean
import Silmaril.Spec.Attr
import Silmaril.Problems.Encode

/-!
Dump every locked milestone statement: its declaration, its pretty-printed
type, a canonical encoding of that type, and the axioms it rests on.

`sil spec` hashes the encoding and compares it with `specs/locked.json`. The
encoding, not the pretty-printed form, is what is pinned: pretty-printing
depends on notation, `open`s and pretty-printer options, none of which change
what a theorem says. The encoding drops binder names and `mdata` and replaces
universe parameters by their index, so renaming a bound variable or a universe
is not a statement change -- while an added hypothesis, a weakened conclusion
or a different constant is.

See `docs/Spec.md`.
-/

open Lean Lake

-- The canonical encoding is `Silmaril.Problems.Encode.encodeStatement`, shared with
-- the problems format (`docs/Problems.md`) so that both hash the same string.
open Silmaril.Problems.Encode (encodeStatement kindOf)

/-- One locked milestone, as the manifest records it. -/
structure Entry where
  /-- The spec ID from `@[milestone "…"]`, absent for a declaration the
  manifest asked about but that carries no attribute. -/
  id : Option String
  /-- The declaration that states it. -/
  declaration : String
  /-- `theorem`, `def`, …; a milestone should be a theorem. -/
  kind : String
  /-- The statement, pretty-printed, so that the manifest diff is readable. -/
  statement : String
  /-- The canonical encoding that `sil spec` hashes. -/
  encoding : String
  /-- The axioms the proof rests on, sorted. -/
  axioms : Array String
  deriving ToJson

/-- The dumped record for one declaration. -/
private def entryOf (id : Option String) (declName : Name) : MetaM Entry := do
  let env ← getEnv
  let some info := env.find? declName
    | throwError "{declName} is not in the environment"
  return {
    id
    declaration := toString declName
    kind := kindOf info
    statement := (← Lean.PrettyPrinter.ppExpr info.type).pretty
    encoding := encodeStatement info
    axioms := ((← collectAxioms declName).map toString).qsort (· < ·)
  }

/--
Every marked declaration, plus the extra declarations the caller named. The
manifest may lock a statement that carries no attribute, so that a milestone
can be pinned without editing the module it lives in.
-/
private def collect (extra : Array Name) : MetaM (Array Entry) := do
  let env ← getEnv
  let mut out := #[]
  let mut seenId : Std.HashMap String Name := {}
  let mut seenDecl : Std.HashSet Name := {}
  for (id, declName) in Silmaril.Spec.entries env do
    if let some previous := seenId[id]? then
      throwError "{id} is claimed by both {previous} and {declName}"
    seenId := seenId.insert id declName
    seenDecl := seenDecl.insert declName
    out := out.push (← entryOf (some id) declName)
  for declName in extra do
    if seenDecl.contains declName then continue
    unless env.contains declName do continue
    seenDecl := seenDecl.insert declName
    out := out.push (← entryOf none declName)
  return out

unsafe def main (args : List String) : IO UInt32 := do
  let (elanInstall?, leanInstall?, lakeInstall?) ← findInstall?
  let config ← MonadError.runEIO <| mkLoadConfig { elanInstall?, leanInstall?, lakeInstall? }
  let some workspace ← loadWorkspace config |>.toBaseIO
    | throw <| IO.userError "could not load the Lake workspace"
  let some library := workspace.root.findLeanLib? `Silmaril
    | throw <| IO.userError "could not find the Silmaril library"
  let modules := (← library.getModuleArray).map Lake.Module.name
  if modules.isEmpty then
    throw <| IO.userError "no Silmaril modules found"
  initSearchPath (← findSysroot)
  enableInitializersExecution
  let env ← importModules (modules.map fun module => { module }) {}
    (trustLevel := 1024) (loadExts := true) (level := .private)
  let extra := args.toArray.map String.toName
  let (entries, _) ← ((collect extra).run' { } { }).toIO
    { fileName := "<spec>", fileMap := default } { env }
  IO.println (toJson entries).pretty
  return 0
