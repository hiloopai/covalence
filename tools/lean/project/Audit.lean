import Lake.CLI.Main

/-!
The Lean half of `sil audit` (see `docs/Audit.md`): everything the report needs
that only the elaborated environment knows.

Two questions are asked of it. *Which declarations exist?* — the Rust half
subtracts that set from the qualified names the docs mention, so a renamed
declaration leaves a dangling reference behind. And *which declarations are the
same declaration twice?* — a structural key over `Expr`, so a copy that differs
only in universe-parameter names, binder names or `mdata` still collides with
its original.

The key is a 64-bit structural hash rather than a printed term: a `def` whose
value is a megabyte of elaborated syntax would otherwise cost a megabyte of
string per declaration, and the pair (type, value) gives 128 bits, under which
a collision among a few hundred thousand declarations is not worth guarding
against. Sharing in the `Expr` DAG is memoised per declaration; without that, a
term with heavy sharing is traversed exponentially often.
-/

open Lean Lake

/-- Every module of the `Silmaril` library, from the Lake workspace. -/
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

/-- A universe parameter hashes as its index in the declaration's
`levelParams`, so renaming `u` to `v` does not change the key. -/
def levelKey (params : List Name) : Level → UInt64
  | .zero => 11
  | .succ l => mixHash 12 (levelKey params l)
  | .max a b => mixHash 13 (mixHash (levelKey params a) (levelKey params b))
  | .imax a b => mixHash 14 (mixHash (levelKey params a) (levelKey params b))
  | .param n =>
    match params.findIdx? (· == n) with
    | some i => mixHash 15 (UInt64.ofNat i)
    | none => mixHash 16 n.hash
  | .mvar m => mixHash 17 m.name.hash

/-- Explicit, implicit, strict-implicit and instance binders stay distinct: two
declarations that differ in how an argument is passed differ to a caller. -/
def binderKey : BinderInfo → UInt64
  | .default => 21
  | .implicit => 22
  | .strictImplicit => 23
  | .instImplicit => 24

def literalKey : Literal → UInt64
  | .natVal n => mixHash 31 (hash n)
  | .strVal s => mixHash 32 s.hash

/-- Memoised on the `Expr` DAG; valid only for one declaration's `levelParams`. -/
abbrev KeyM := StateM (Std.HashMap Expr UInt64)

/-- A structural key for `e`: constructor shape, constants, de Bruijn indices,
literals and binder info, with binder names and `mdata` dropped and universe
parameters normalised to their index. -/
partial def exprKey (params : List Name) (e : Expr) : KeyM UInt64 := do
  if let some key := (← get)[e]? then
    return key
  let key ← match e with
    | .bvar i => pure (mixHash 1 (UInt64.ofNat i))
    | .fvar id => pure (mixHash 2 id.name.hash)
    | .mvar id => pure (mixHash 3 id.name.hash)
    | .sort l => pure (mixHash 4 (levelKey params l))
    | .const n us =>
      pure (mixHash 5 (mixHash n.hash (us.foldl (fun h l => mixHash h (levelKey params l)) 6)))
    | .lit l => pure (mixHash 7 (literalKey l))
    | .app f a => pure (mixHash 8 (mixHash (← exprKey params f) (← exprKey params a)))
    | .lam _ t b bi =>
      pure (mixHash (mixHash 9 (binderKey bi)) (mixHash (← exprKey params t) (← exprKey params b)))
    | .forallE _ t b bi =>
      pure (mixHash (mixHash 10 (binderKey bi)) (mixHash (← exprKey params t) (← exprKey params b)))
    | .letE _ t v b _ =>
      pure (mixHash 18 (mixHash (← exprKey params t)
        (mixHash (← exprKey params v) (← exprKey params b))))
    | .proj s i b => pure (mixHash 19 (mixHash s.hash (mixHash (hash i) (← exprKey params b))))
    -- Metadata is elaborator bookkeeping, not part of the declaration.
    | .mdata _ b => exprKey params b
  modify (·.insert e key)
  return key

/-- A term's structural key and its size: the number of *distinct* subterms,
which is exactly the memo table's size once the key is computed. Size is what
lets the report drop `def haltIdx : Nat := 0` and the hundreds of other
declarations that agree only because they are both the literal zero. -/
def keyOf (params : List Name) (e : Expr) : UInt64 × Nat :=
  let (key, cache) := (exprKey params e).run {}
  (key, cache.size)

/-- One declaration, reduced to what the duplicate search compares. -/
structure Entry where
  name : Name
  /-- Theorems are compared by statement only; see `docs/Audit.md`. -/
  isTheorem : Bool
  type : UInt64 × Nat
  value : Option (UInt64 × Nat)

/-- Generated, not written: constructors, recursors and their `casesOn`/`recOn`
companions, `noConfusion`, structure projections, and the equation and
injectivity lemmas. Two inductives of the same shape would otherwise report one
duplicate per field, and `PrefixFDOp.casesOn` versus `PrefixFDOp.recOn` — the
same term under two names by construction — would head the table.
`Name.isInternalDetail` catches none of these. -/
def generatedSuffixes : List String :=
  ["injEq", "inj", "sizeOf_spec", "eq_def", "noConfusionType", "ofNat", "toCtorIdx"]

def generated (env : Environment) (name : Name) (info : ConstantInfo) : Bool :=
  (info matches .ctorInfo _ | .recInfo _)
    || isAuxRecursor env name
    || isNoConfusion env name
    || env.isProjectionFn name
    || generatedSuffixes.contains name.getString!

/-- Names in declaration order, for a stable report. -/
def sortedNames (names : Array Name) : Array Name := names.qsort Name.lt

def namesJson (names : Array Name) : Json := Json.arr ((sortedNames names).map (Json.str ·.toString))

/-- Names that agree on something, with the size of the term they agree on so
that the Rust half can drop the trivial agreements. -/
structure Group where
  names : Array Name
  size : Nat

def Group.json (g : Group) : Json :=
  Json.mkObj [("names", namesJson g.names), ("size", Json.num g.size)]

def groupsJson (gs : Array Group) : Json := Json.arr (gs.map Group.json)

/-- Largest group first, then alphabetical, so the report is stable. -/
def byDescendingSize (gs : Array Group) : Array Group :=
  gs.qsort fun a b =>
    if a.names.size == b.names.size then Name.lt a.names[0]! b.names[0]!
    else a.names.size > b.names.size

/-- Groups of two or more names that share `key`. -/
def groups (entries : Array (UInt64 × Nat × Name)) : Array Group :=
  let byKey := entries.foldl (init := ({} : Std.HashMap UInt64 (Nat × Array Name)))
    fun acc (key, size, name) =>
      let (_, names) := acc.getD key (size, #[])
      acc.insert key (size, names.push name)
  byDescendingSize <| byKey.toArray.filterMap fun (_, size, names) =>
    if names.size > 1 then some { names := sortedNames names, size } else none

unsafe def main (args : List String) : IO UInt32 := do
  let modules ← libraryModules
  initSearchPath (← findSysroot)
  enableInitializersExecution
  let env ← importModules (modules.map fun module => { module }) {}
    (trustLevel := 1024) (loadExts := true) (level := .private)
  let owned : NameSet := modules.foldl (·.insert ·) {}
  let isOwned (name : Name) : Bool :=
    match env.getModuleIdxFor? name with
    | some idx => owned.contains env.header.modules[idx]!.module
    | none => false

  -- `constants` holds all of Mathlib too; fold rather than materialise it.
  let (declarations, entries) :=
    env.constants.fold (init := ((#[] : Array Name), (#[] : Array Entry)))
      fun (declarations, entries) name info =>
        if name.isInternalDetail || !isOwned name then
          (declarations, entries)
        else if generated env name info then
          (declarations.push name, entries)
        else
          (declarations.push name, entries.push {
            name
            isTheorem := info matches .thmInfo _
            type := keyOf info.levelParams info.type
            value := info.value?.map (keyOf info.levelParams)
          })

  -- (a) The same type *and* the same value: one of the two is dead weight.
  -- Theorems are excluded; proof irrelevance makes identical proof terms both
  -- common and uninteresting, and their statements are handled by (b).
  let sameDefinition := groups <| entries.filterMap fun e =>
    e.value.bind fun (value, size) =>
      if e.isTheorem then none else some (mixHash e.type.1 value, size, e.name)
  -- (b) The same statement under two names: genuinely duplicated proof work,
  -- whatever the proof terms look like.
  let sameStatement := groups <| entries.filterMap fun e =>
    if e.isTheorem then some (e.type.1, e.type.2, e.name) else none
  -- (c) An accidental fork: one base name, two namespaces, the same type and
  -- different definitions. Base name alone is not a signal — `size`, `eval`
  -- and `toString` recur in every namespace — so the type must agree too.
  let forked := entries.foldl (init := ({} : Std.HashMap UInt64 (Nat × Array (UInt64 × Name))))
    fun acc e =>
      match e.value with
      | none => acc
      | some (value, _) =>
        let key := mixHash (Name.hash (.mkSimple e.name.getString!)) e.type.1
        let (_, items) := acc.getD key (e.type.2, #[])
        acc.insert key (e.type.2, items.push (value, e.name))
  let forkedNames := byDescendingSize <| forked.toArray.filterMap fun (_, size, items) =>
    let values := items.foldl (fun (s : Std.HashSet UInt64) (v, _) => s.insert v) {}
    if values.size > 1 then some { names := sortedNames (items.map (·.2)), size } else none

  let report := Json.mkObj [
    ("version", Json.num 1),
    ("modules", namesJson modules),
    ("declarations", namesJson declarations),
    ("same_definition", groupsJson sameDefinition),
    ("same_statement", groupsJson sameStatement),
    ("forked_names", groupsJson forkedNames)
  ]
  match args with
  | path :: _ => IO.FS.writeFile path report.compress
  | [] => IO.println report.compress
  return 0
