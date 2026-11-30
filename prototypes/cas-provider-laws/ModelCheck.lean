import Std.Data.HashSet

/-!
# Bounded search and JSON output for the executable models

A breadth-first search over the transitions of an executable state machine,
and a small JSON printer with stable output. The search finds a shortest trace
whose last transition violates a property. It is used in two ways:

* on a *mutant* (the protocol with one safeguard switched off) it produces a
  counterexample trace, which becomes a test vector;
* on the reference protocol it reports how many states it visited without
  finding a violation. That is bounded coverage, not a proof.

Nothing here is used by a theorem.
-/

namespace ModelCheck

/-- A JSON value. Object keys keep the order they are given in. -/
inductive Json where
  /-- `null`. -/
  | null
  /-- `true` or `false`. -/
  | bool (value : Bool)
  /-- A natural number. -/
  | num (value : Nat)
  /-- A string. -/
  | str (value : String)
  /-- An array. -/
  | arr (items : List Json)
  /-- An object. -/
  | obj (fields : List (String × Json))

/-- Escape a string for JSON output. -/
def escape (s : String) : String :=
  s.foldl (init := "") fun acc ch =>
    if ch = '"' then acc ++ "\\\""
    else if ch = '\\' then acc ++ "\\\\"
    else if ch = '\n' then acc ++ "\\n"
    else if ch = '\t' then acc ++ "\\t"
    else if ch.toNat < 32 then acc ++ "\\u" ++ String.ofList (Nat.toDigits 16 (ch.toNat + 0x10000)).tail!
    else acc.push ch

/-- Render on one line. -/
partial def Json.compact : Json → String
  | .null => "null"
  | .bool b => if b then "true" else "false"
  | .num n => toString n
  | .str s => "\"" ++ escape s ++ "\""
  | .arr xs => "[" ++ ", ".intercalate (xs.map Json.compact) ++ "]"
  | .obj kvs =>
    "{" ++ ", ".intercalate (kvs.map fun (k, v) => "\"" ++ escape k ++ "\": " ++ v.compact) ++ "}"

/-- Render with two-space indentation. A value that fits in `width` columns
stays on one line. -/
partial def Json.pretty (j : Json) (indent : Nat := 0) (width : Nat := 100) : String :=
  let flat := j.compact
  if indent + flat.length ≤ width then flat
  else
    let pad := "".pushn ' ' (indent + 2)
    let close := "".pushn ' ' indent
    match j with
    | .arr xs =>
      "[\n" ++ ",\n".intercalate (xs.map fun x => pad ++ x.pretty (indent + 2) width) ++ "\n" ++
        close ++ "]"
    | .obj kvs =>
      "{\n" ++
        ",\n".intercalate (kvs.map fun (k, v) =>
          pad ++ "\"" ++ escape k ++ "\": " ++ v.pretty (indent + 2) width) ++
        "\n" ++ close ++ "}"
    | _ => flat

/-- Result of a bounded search. -/
structure Found (L : Type) where
  /-- A shortest violating trace, if one exists within the bound. -/
  trace : Option (List L)
  /-- Number of distinct states visited. -/
  states : Nat
  /-- Depth reached: the length of the trace, or the number of levels searched. -/
  depth : Nat
  /-- True when every state reachable with this alphabet was visited. -/
  exhausted : Bool

/-- Breadth-first search for a shortest trace whose last transition is `bad`.

`alphabet` lists the labels tried in every state, in order, so the result is
deterministic. Transitions whose answer satisfies `skip` are ignored. States
are deduplicated by equality. -/
def search {S L O : Type} [BEq S] [Hashable S] (init : S) (step : S → L → S × O)
    (alphabet : List L) (skip : O → Bool) (bad : S → L → S → O → Bool) (maxDepth : Nat) :
    Found L := Id.run do
  let mut visited : Std.HashSet S := {}
  visited := visited.insert init
  let mut frontier : Array (S × List L) := #[(init, [])]
  let mut states := 1
  for d in [0:maxDepth] do
    let mut next : Array (S × List L) := #[]
    for (s, path) in frontier do
      for l in alphabet do
        let (s', out) := step s l
        if skip out then continue
        if bad s l s' out then
          return { trace := some (l :: path).reverse, states, depth := d + 1, exhausted := false }
        if !visited.contains s' then
          visited := visited.insert s'
          next := next.push (s', l :: path)
          states := states + 1
    if next.isEmpty then
      return { trace := none, states, depth := d, exhausted := true }
    frontier := next
  return { trace := none, states, depth := maxDepth, exhausted := false }

end ModelCheck
