/-
Cross-check for the Rust `.olean` reader (`tests/crosscheck.rs`).

`lean --run Dump.lean M₁ M₂ …` imports the modules (all levels, `import all`)
and prints one line per constant of each Mᵢ, in Lean's own decoding:

  module <TAB> name <TAB> kind <TAB> type-constants <TAB> value-constants

Constant lists are `Expr.getUsedConstants`, sorted and comma-separated; the
value of a recursor is its rules' right-hand sides. Names are printed with
`toString (escape := false)`. The Rust reader must print exactly the same.

`lean --run Dump.lean --sizes M₁ …` prints sizes instead:

  module <TAB> name <TAB> type objects, tree size, depth <TAB> value objects, tree size, depth

Objects are `Expr.numObjs` (distinct objects, the DAG size), the tree size is
`Expr.sizeWithoutSharing` computed with a memo by pointer, and the depth is
the longest path in nodes. A recursor's value is the sum (objects, tree) or
maximum (depth) over its rules.
-/
import Lean
open Lean

def kindOf : ConstantInfo → String
  | .axiomInfo _ => "axiom"
  | .defnInfo _ => "def"
  | .thmInfo _ => "theorem"
  | .opaqueInfo _ => "opaque"
  | .quotInfo _ => "quot"
  | .inductInfo _ => "inductive"
  | .ctorInfo _ => "ctor"
  | .recInfo _ => "recursor"

def valueConsts : ConstantInfo → Array Name
  | .defnInfo v => v.value.getUsedConstants
  | .thmInfo v => v.value.getUsedConstants
  | .opaqueInfo v => v.value.getUsedConstants
  | .recInfo v => v.rules.foldl (fun acc r => acc ++ r.rhs.getUsedConstants) #[]
  | _ => #[]

def render (ns : Array Name) : String :=
  let ss := (ns.map (·.toString (escape := false))).toList.eraseDups.toArray.qsort (· < ·)
  ",".intercalate ss.toList

abbrev Shape := StateM (Std.HashMap USize (Nat × Nat))

/-- Tree size and depth, memoised by object address (as the reader does). -/
unsafe def shape (e : Expr) : Shape (Nat × Nat) := do
  let k := ptrAddrUnsafe e
  if let some r := (← get)[k]? then return r
  let cs : List Expr := match e with
    | .forallE _ d b _ | .lam _ d b _ => [d, b]
    | .mdata _ b | .proj _ _ b => [b]
    | .letE _ t v b _ => [t, v, b]
    | .app f a => [f, a]
    | _ => []
  let mut tree := 1
  let mut depth := 0
  for c in cs do
    let (t, d) ← shape c
    tree := tree + t
    depth := max depth d
  let r := (tree, depth + 1)
  modify (·.insert k r)
  return r

unsafe def sizes (es : List Expr) : IO String := do
  let mut objs := 0
  let mut tree := 0
  let mut depth := 0
  for e in es do
    objs := objs + (← e.numObjs)
    let ((t, d), _) := (shape e).run {}
    tree := tree + t
    depth := max depth d
  return s!"{objs},{tree},{depth}"

def valueExprs : ConstantInfo → List Expr
  | .defnInfo v => [v.value]
  | .thmInfo v => [v.value]
  | .opaqueInfo v => [v.value]
  | .recInfo v => v.rules.map (·.rhs)
  | _ => []

unsafe def dumpSizes (env : Environment) (mods : List Name) : IO Unit := do
  for m in mods do
    let some idx := env.getModuleIdx? m | throw <| IO.userError s!"module {m} not loaded"
    let data := env.header.moduleData[idx.toNat]!
    for c in data.constants do
      IO.println s!"{m}\t{c.name.toString (escape := false)}\t{← sizes [c.type]}\t{← sizes (valueExprs c)}"

unsafe def main (args : List String) : IO Unit := do
  initSearchPath (← findSysroot)
  let (sizesMode, args) := match args with
    | "--sizes" :: rest => (true, rest)
    | _ => (false, args)
  let mods := args.map String.toName
  let env ← importModules (mods.map fun m => { module := m, importAll := true }).toArray {}
    (trustLevel := 1024) (loadExts := false)
  if sizesMode then
    dumpSizes env mods
    return
  for m in mods do
    let some idx := env.getModuleIdx? m | throw <| IO.userError s!"module {m} not loaded"
    let data := env.header.moduleData[idx.toNat]!
    for c in data.constants do
      IO.println s!"{m}\t{c.name.toString (escape := false)}\t{kindOf c}\t{render c.type.getUsedConstants}\t{render (valueConsts c)}"
