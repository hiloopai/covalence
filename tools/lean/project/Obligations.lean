import Lake.CLI.Main
import Lean

/-!
The obligation queue: every `sorry` in the library, with the goal it leaves
open.

A `sorry` elaborates to `sorryAx α synthetic`, and `α` is exactly the goal that
was left open. Walking a declaration's value and recording every `sorryAx`
application, together with the binders it sits under, therefore recovers each
open goal with its hypotheses -- without re-elaborating anything, because the
proof terms are already in the `.olean`s.

Output is one JSON object per obligation on stdout; `sil obligations` formats
it. See `docs/Obligations.md`.
-/

open Lean Meta Lake

/-- One `sorry` inside a declaration. -/
structure Goal where
  /-- The open goal, pretty-printed with its hypotheses. -/
  goal : String
  /-- Whether the elaborator produced this `sorry` itself, from an error. -/
  synthetic : Bool
  deriving ToJson

/-- A declaration that is not finished. -/
structure Obligation where
  /-- The declaration that contains the `sorry`. -/
  declaration : String
  /-- The module it is declared in. -/
  module : String
  /-- The module's source file, relative to the repository root. -/
  file : String
  /-- The line of the declaration's name, 1-based. -/
  line : Nat
  /-- The column of the declaration's name, 1-based. -/
  column : Nat
  /-- `theorem`, `def`, `instance`, and so on. -/
  kind : String
  /-- The declaration's own statement, pretty-printed. -/
  statement : String
  /-- The open goals, in the order they appear in the proof term. -/
  goals : Array Goal
  /-- Library constants the statement and the open goals mention. -/
  dependencies : Array String
  deriving ToJson

/-- A `sorry` and the local context it was elaborated in. -/
private structure Occurrence where
  lctx : LocalContext
  insts : LocalInstances
  type : Expr
  synthetic : Bool

/--
Every `sorryAx` application in `e`, each paired with the local context of the
binders it sits under, so that the goal can be printed with its hypotheses.
-/
private partial def occurrences (e : Expr) (acc : Array Occurrence) :
    MetaM (Array Occurrence) := do
  match e with
  | .app .. =>
    let args := e.getAppArgs
    let mut acc := acc
    if e.getAppFn.isConstOf ``sorryAx && args.size ≥ 1 then
      -- `sorry` elaborates to `sorryAx α synthetic tag`, and since Lean 4.23
      -- `α` is `Name → goal` so that two `sorry`s are not definitionally
      -- equal. Inferring the type of the application undoes that uniformly.
      let application := mkAppN e.getAppFn args[0:min 3 args.size]
      let synthetic := args[1]? == some (mkConst ``Bool.true)
      acc := acc.push {
        lctx := ← getLCtx, insts := ← getLocalInstances
        type := ← inferType application, synthetic
      }
    for arg in args do
      acc ← occurrences arg acc
    return acc
  | .lam name ty body info =>
    let acc ← occurrences ty acc
    withLocalDecl name info ty fun x => occurrences (body.instantiate1 x) acc
  | .forallE name ty body info =>
    let acc ← occurrences ty acc
    withLocalDecl name info ty fun x => occurrences (body.instantiate1 x) acc
  | .letE name ty value body _ =>
    let acc ← occurrences ty acc
    let acc ← occurrences value acc
    withLetDecl name ty value fun x => occurrences (body.instantiate1 x) acc
  | .mdata _ body | .proj _ _ body => occurrences body acc
  | _ => return acc

/--
The project constants an expression mentions: those declared in a module whose
root is one of `roots`, which excludes Lean core, Mathlib and CSLib. Those are
the premises an agent working on the obligation actually needs.
-/
private def mentions (roots : NameSet) (e : Expr) : CoreM (Array String) := do
  let env ← getEnv
  let mut names : NameSet := {}
  for name in e.getUsedConstants do
    if let some idx := env.getModuleIdxFor? name then
      if roots.contains env.header.modules[idx]!.module.getRoot then
        names := names.insert name
  return names.toArray.qsort Name.lt |>.map toString

private def kindOf : ConstantInfo → String
  | .thmInfo _ => "theorem"
  | .defnInfo _ => "def"
  | .axiomInfo _ => "axiom"
  | .opaqueInfo _ => "opaque"
  | .quotInfo _ => "quot"
  | .inductInfo _ => "inductive"
  | .ctorInfo _ => "constructor"
  | .recInfo _ => "recursor"

/--
The source file of a module, relative to the repository root. Lake knows where
each library's modules live; the module name is only a fallback.
-/
private def sourceOf (sources : Std.HashMap Name String) (module : Name) : String :=
  sources.getD module ("/".intercalate (module.components.map toString) ++ ".lean")

private def obligationOf (roots : NameSet) (sources : Std.HashMap Name String)
    (name : Name) (info : ConstantInfo) : MetaM (Option Obligation) := do
  let some value := info.value? (allowOpaque := true) | return none
  -- A pure scan first: the library is normally `sorry`-free, and walking every
  -- proof term under `withLocalDecl` to learn that would be absurd.
  unless value.hasSorry || info.type.hasSorry do return none
  let found ← occurrences value #[]
  if found.isEmpty then return none
  let env ← getEnv
  let some idx := env.getModuleIdxFor? name | return none
  let module := env.header.modules[idx]!.module
  let ranges ← findDeclarationRanges? name
  let position := (ranges.map (·.selectionRange.pos)).getD ⟨1, 0⟩
  let mut goals := #[]
  let mut uses ← mentions roots info.type
  for occurrence in found do
    let mvar ← mkFreshExprMVarAt occurrence.lctx occurrence.insts occurrence.type
    goals := goals.push {
      goal := (← ppGoal mvar.mvarId!).pretty
      synthetic := occurrence.synthetic
    }
    uses := uses ++ (← mentions roots occurrence.type)
  return some {
    declaration := toString name
    module := toString module
    file := sourceOf sources module
    line := position.line
    column := position.column + 1
    kind := kindOf info
    statement := (← ppExpr info.type).pretty
    goals
    dependencies := uses.qsort (· < ·) |>.foldl
      (fun out name => if out.back? == some name then out else out.push name) #[]
  }

private def collect (modules : Array Name) (sources : Std.HashMap Name String) :
    MetaM (Array Obligation) := do
  let owned : NameSet := modules.foldl NameSet.insert {}
  -- The library is always a project root, so that an obligation extracted
  -- from a single module still lists the Silmaril premises it needs.
  let roots : NameSet := modules.foldl (fun set m => set.insert m.getRoot) {`Silmaril}
  let env ← getEnv
  let candidates := env.constants.fold (init := #[]) fun names name info =>
    match env.getModuleIdxFor? name with
    | some idx => if owned.contains env.header.modules[idx]!.module then
        names.push (name, info)
      else names
    | none => names
  let mut out := #[]
  for (name, info) in candidates.qsort (fun a b => Name.lt a.1 b.1) do
    if let some obligation ← obligationOf roots sources name info then
      out := out.push obligation
  return out

/--
The `Silmaril` library's modules, and where every module of the root package
has its source, as Lake sees them.
-/
def workspaceModules : IO (Array Name × Std.HashMap Name String) := do
  let (elanInstall?, leanInstall?, lakeInstall?) ← findInstall?
  let config ← MonadError.runEIO <| mkLoadConfig { elanInstall?, leanInstall?, lakeInstall? }
  let some workspace ← loadWorkspace config |>.toBaseIO
    | throw <| IO.userError "could not load the Lake workspace"
  let some library := workspace.root.findLeanLib? `Silmaril
    | throw <| IO.userError "could not find the Silmaril library"
  let modules := (← library.getModuleArray).map Lake.Module.name
  if modules.isEmpty then
    throw <| IO.userError "no Silmaril modules found"
  let root := workspace.root.dir.toString ++ "/"
  let mut sources : Std.HashMap Name String := {}
  for lib in workspace.root.leanLibs do
    for module in ← lib.getModuleArray do
      let file := module.leanFile.toString
      sources := sources.insert module.name
        (if file.startsWith root then (file.drop root.length).toString else file)
  return (modules, sources)

unsafe def main (args : List String) : IO UInt32 := do
  -- A subset keeps the import cheap when the caller already knows which
  -- modules can contain a `sorry`; the default is the whole library.
  let (library, sources) ← workspaceModules
  let modules := match args with
    | [] => library
    | names => names.toArray.map fun name => name.toName
  initSearchPath (← findSysroot)
  enableInitializersExecution
  let env ← importModules (modules.map fun module => { module }) {}
    (trustLevel := 1024) (loadExts := true) (level := .private)
  let options : Options := ({} : Options).setBool `pp.sanitizeNames true
  -- Recovering a goal can need arbitrary unfolding; there is no interactive
  -- user to protect from a slow command here.
  let (obligations, _) ← ((withOptions (maxHeartbeats.set · 0) (collect modules sources)).run'
    { } { }).toIO
    { fileName := "<obligations>", fileMap := default, options } { env }
  IO.println (toJson obligations).pretty
  return 0
