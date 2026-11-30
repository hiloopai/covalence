import ModelCheck

/-! Admission boundaries for `wikipedia.main-slot/v1`. Starts after JSON tokenization,
timestamp field extraction, and bzip2 member decoding. Does not model the parsers. -/
namespace HistoryInput

/-- Distinguish a natural-number token from a value Python might compare equal to it. -/
inductive Token where
  | nat (n : Nat) | str (s : String) | other (json : String)
  deriving DecidableEq

def count : Token → Option Nat
  | .nat n => some n
  | _ => none

theorem typed_replay (wire : Token) (n : Nat) : count wire = some n ↔ wire = .nat n := by
  cases wire <;> simp [count]

/-- Manifest leaves after walking its declared objects in canonical key order. -/
abbrev Path := List String

inductive Leaf where
  | text (s : String) | count (n : Nat)

def encode : Leaf → Token
  | .text s => .str s
  | .count n => .nat n

/-- Compare the field path and the JSON type and value at each leaf. Object shape
is checked separately: in particular, flattening alone cannot detect empty objects. -/
def replay : List (Path × Leaf) → List (Path × Token) → Bool
  | [], [] => true
  | (p,v) :: vs, (q,w) :: ws => p == q && encode v == w && replay vs ws
  | _, _ => false

theorem envelope_replay (expected : List (Path × Leaf)) (wire : List (Path × Token)) :
    replay expected wire = true ↔ wire = expected.map (fun (p,v) => (p, encode v)) := by
  induction expected generalizing wire with
  | nil => cases wire <;> simp [replay]
  | cons e es ih =>
    obtain ⟨p,v⟩ := e
    cases wire with
    | nil => simp [replay]
    | cons w ws =>
      obtain ⟨q,t⟩ := w
      simp [replay, ih]
      exact fun _ => ⟨fun ⟨a,b⟩ => ⟨a.symm,b.symm⟩, fun ⟨a,b⟩ => ⟨a.symm,b.symm⟩⟩

def days (y m : Nat) : Nat :=
  if m = 2 then if y % 4 = 0 && (y % 100 != 0 || y % 400 = 0) then 29 else 28
  else if [4, 6, 9, 11].contains m then 30 else 31

structure Stamp where
  y : Nat
  m : Nat
  d : Nat
  h : Nat
  min : Nat
  sec : Nat

def utc (t : Stamp) : Bool :=
  1 ≤ t.y && t.y ≤ 9999 && 1 ≤ t.m && t.m ≤ 12 && 1 ≤ t.d && t.d ≤ days t.y t.m &&
    t.h < 24 && t.min < 60 && t.sec < 60

theorem utc_bounds (t : Stamp) (ok : utc t = true) :
    1 ≤ t.y ∧ t.y ≤ 9999 ∧ 1 ≤ t.m ∧ t.m ≤ 12 ∧ 1 ≤ t.d ∧ t.d ≤ days t.y t.m ∧
    t.h < 24 ∧ t.min < 60 ∧ t.sec < 60 := by
  simpa [utc, and_assoc] using ok

/-- Observations from the bzip2 decoder, including the disposition of the final bytes. -/
inductive Member where
  | complete | truncated | junk
  deriving DecidableEq

def finish (seen : Bool) : List Member → Bool
  | [] => seen
  | .complete :: xs => finish true xs
  | _ :: _ => false

theorem finish_iff (seen : Bool) (xs : List Member) :
    finish seen xs = true ↔ (seen = true ∨ xs ≠ []) ∧ ∀ x ∈ xs, x = .complete := by
  induction xs generalizing seen with
  | nil => simp [finish]
  | cons x xs ih => cases x <;> simp [finish, ih]

private def tokens : List Token :=
  [.nat 1, .nat 0, .other "true", .other "false", .other "1.0", .other "1e0",
   .other "-1", .str "1", .other "null", .other "[]", .other "{}"]

private def stamps : List Stamp :=
  [⟨2000,2,29,23,59,59⟩, ⟨1900,2,29,0,0,0⟩, ⟨2024,2,29,0,0,0⟩, ⟨2026,2,29,0,0,0⟩,
   ⟨2026,4,31,0,0,0⟩, ⟨0,1,1,0,0,0⟩, ⟨1,1,1,0,0,0⟩, ⟨9999,12,31,23,59,59⟩,
   ⟨2026,13,1,0,0,0⟩, ⟨2026,0,1,0,0,0⟩, ⟨2026,1,0,0,0,0⟩, ⟨2026,1,1,24,0,0⟩,
   ⟨2026,1,1,0,60,0⟩, ⟨2026,1,1,0,0,60⟩, ⟨2026,99,99,99,99,99⟩]

private def members : List (List Member) :=
  [[], [.complete], [.complete, .complete], [.complete, .junk], [.complete, .truncated],
   [.truncated], [.junk, .complete]]

def document (_ : Nat) : ModelCheck.Json := .obj [
  ("pages", .arr (tokens.map fun t => .arr [
    .str (match t with | .nat n => toString n | .str s => (ModelCheck.Json.str s).compact
                       | .other s => s), .bool (count t).isSome])),
  ("utc", .arr (stamps.map fun t => .arr [
    .arr ([t.y,t.m,t.d,t.h,t.min,t.sec].map .num), .bool (utc t)])),
  ("members", .arr (members.map fun xs => .arr [
    .arr (xs.map fun x => .str (match x with
      | .complete => "complete" | .truncated => "truncated" | .junk => "junk")),
    .bool (finish false xs)]))]

end HistoryInput
