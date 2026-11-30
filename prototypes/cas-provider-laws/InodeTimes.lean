import ModelCheck

/-!
# Local workspace inode times

One inode incarnation, observed after serial journal transactions. Source
entries begin at epoch. A failed edit does not publish tentative attributes.
Automatic nanosecond timestamps are independent of the content-addressed tree.
With zero kernel attribute TTL, a new stat does not use an earlier observation.
-/

namespace CasInodeTimes

structure Times where
  mtime : Nat := 0
  ctime : Nat := 0
  deriving Inhabited, Repr

inductive Op where
  | create | write | truncate | chmod | sameModeDirChmod | sameOwnerChown | rename | unlink | parentEdit
  | emptyWrite | sameNameRename | unsupportedLink | failedEdit | stat

inductive Effect where
  | data | metadata | none

def Op.effect : Op → Effect
  | .create | .write | .truncate | .parentEdit => .data
  | .chmod | .sameModeDirChmod | .sameOwnerChown | .rename | .unlink => .metadata
  | .emptyWrite | .sameNameRename | .unsupportedLink | .failedEdit | .stat => .none

def maxNs : Nat := 9223372036854775807

def next (floor wall : Nat) : Option Nat :=
  if floor < maxNs then some (max (floor + 1) (min wall maxNs)) else none

def step (s : Times) (op : Op) (wall : Nat) : Option Times :=
  match op.effect with
  | .data => (next (max s.mtime s.ctime) wall).map fun ns => ⟨ns, ns⟩
  | .metadata => (next s.ctime wall).map fun ns => ⟨s.mtime, ns⟩
  | .none => some s

/-- Only a successful journal transaction changes the attributes. -/
def commit (s : Times) (op : Op) (wall : Nat) : Times := (step s op wall).getD s

/-- A still-valid kernel cache could hide a committed edit. The mount sets this TTL to zero. -/
def observe (current cached : Times) (cacheLive : Bool) : Times :=
  if cacheLive then cached else current

private theorem next_strict {floor wall ns : Nat} (h : next floor wall = some ns) : floor < ns := by
  unfold next at h
  split at h
  · injection h with heq
    rw [← heq]
    exact Nat.lt_of_lt_of_le (Nat.lt_succ_self _) (Nat.le_max_left ..)
  · contradiction

theorem data_strict (s : Times) (op : Op) (h : op.effect = .data) (wall : Nat)
    (out : Times) (ok : step s op wall = some out) :
    s.mtime < out.mtime ∧ s.ctime < out.ctime := by
  rw [step, h] at ok
  cases hn : next (max s.mtime s.ctime) wall with
  | none => simp [hn] at ok
  | some ns =>
    simp only [hn, Option.map_some, Option.some.injEq] at ok
    subst out
    exact ⟨Nat.lt_of_le_of_lt (Nat.le_max_left ..) (next_strict hn),
      Nat.lt_of_le_of_lt (Nat.le_max_right ..) (next_strict hn)⟩

theorem metadata_only (s : Times) (op : Op) (h : op.effect = .metadata) (wall : Nat)
    (out : Times) (ok : step s op wall = some out) :
    out.mtime = s.mtime ∧ s.ctime < out.ctime := by
  rw [step, h] at ok
  cases hn : next s.ctime wall with
  | none => simp [hn] at ok
  | some ns =>
    simp only [hn, Option.map_some, Option.some.injEq] at ok
    subst out
    exact ⟨rfl, next_strict hn⟩

theorem refused_or_noop (s : Times) (op : Op) (wall : Nat)
    (h : step s op wall = none ∨ op.effect = .none) : commit s op wall = s := by
  rcases h with h | h
  · simp [commit, h]
  · simp [commit, step, h]

theorem per_inode_monotone (s : Times) (op : Op) (wall : Nat) :
    s.mtime ≤ (commit s op wall).mtime ∧ s.ctime ≤ (commit s op wall).ctime := by
  cases h : step s op wall with
  | none => simp [commit, h]
  | some out =>
    simp only [commit, h, Option.getD_some]
    cases he : op.effect with
    | data => exact (data_strict s op he wall out h).imp Nat.le_of_lt Nat.le_of_lt
    | metadata =>
      obtain ⟨hm, hc⟩ := metadata_only s op he wall out h
      exact ⟨Nat.le_of_eq hm.symm, Nat.le_of_lt hc⟩
    | none => simp_all [step]

theorem stat_after_write (s cached : Times) (wall : Nat) (out : Times)
    (ok : step s .write wall = some out) :
    observe (commit s .write wall) cached false = out ∧ s.mtime < out.mtime := by
  exact ⟨by simp [observe, commit, ok], (data_strict s .write rfl wall out ok).1⟩

namespace Vectors

open ModelCheck (Json)

private def opName : Op → String
  | .create => "create" | .write => "write" | .truncate => "truncate"
  | .chmod => "chmod" | .sameModeDirChmod => "same-mode-dir-chmod" | .sameOwnerChown => "same-owner-chown"
  | .rename => "rename" | .unlink => "unlink"
  | .parentEdit => "parent-edit" | .emptyWrite => "empty-write" | .sameNameRename => "same-name-rename"
  | .unsupportedLink => "unsupported-link" | .failedEdit => "failed-edit" | .stat => "stat"

private def trace (state : Times) : List (Op × Nat) → List Json
  | [] => []
  | (op, wall) :: rest =>
    let result := step state op wall
    let current := result.getD state
    let seen := observe current state false
    .obj [("op", .str (opName op)), ("wall", .num wall), ("ok", .bool result.isSome),
      ("mtime", .num seen.mtime), ("ctime", .num seen.ctime)] :: trace current rest

def document (_ : Nat) : Json := .arr (trace {} [
  (.stat, 100), (.create, 100), (.write, 100), (.stat, 100), (.emptyWrite, 110),
  (.truncate, 77), (.chmod, 90), (.sameModeDirChmod, 90), (.sameOwnerChown, 90),
  (.rename, 111), (.parentEdit, 110),
  (.unsupportedLink, 161), (.failedEdit, 170), (.sameNameRename, 210), (.unlink, 190),
  (.write, maxNs), (.write, 70), (.stat, 90)])

end Vectors

/- x2 models time as signed unbounded nanoseconds internally, restricted to the
   same range as the wire's signed i64 seconds and normalized fraction. -/
namespace Portable

def minTime : Int := (-9223372036854775808) * 1000000000
def maxTime : Int := 9223372036854775807 * 1000000000 + 999999999

structure Attr where
  atime : Int := 0
  mtime : Int := 0
  ctime : Int := 0
  deriving DecidableEq

inductive SetTime where
  | omit | now | explicit (value : Int)
  deriving DecidableEq

def resolve (old wall : Int) : SetTime → Int
  | .omit => old
  | .now => wall
  | .explicit x => x

def assign (s : Attr) (a m : SetTime) (wall : Int) : Option Attr :=
  if a = .omit ∧ m = .omit then some s else
  let access := resolve s.atime wall a
  let modified := resolve s.mtime wall m
  if minTime ≤ access ∧ access ≤ maxTime ∧ minTime ≤ modified ∧ modified ≤ maxTime ∧
      minTime ≤ wall ∧ wall ≤ maxTime then
    some ⟨access, modified, wall⟩
  else none

theorem omit_both (s : Attr) (wall : Int) : assign s .omit .omit wall = some s := by
  simp [assign]

theorem omit_atime (s out : Attr) (m : SetTime) (wall : Int) (h : assign s .omit m wall = some out) :
    out.atime = s.atime := by
  by_cases omitted : m = .omit
  · subst m
    simp only [omit_both, Option.some.injEq] at h
    subst out
    rfl
  · by_cases valid : minTime ≤ s.atime ∧ s.atime ≤ maxTime ∧
          minTime ≤ resolve s.mtime wall m ∧ resolve s.mtime wall m ≤ maxTime ∧
          minTime ≤ wall ∧ wall ≤ maxTime
    · have h' : (⟨s.atime, resolve s.mtime wall m, wall⟩ : Attr) = out := by
        simpa [assign, omitted, show resolve s.atime wall .omit = s.atime from rfl, valid] using h
      subst out
      rfl
    · simp [assign, omitted, show resolve s.atime wall .omit = s.atime from rfl, valid] at h

theorem accepted_assignment_uses_wall_ctime (s out : Attr) (a m : SetTime) (wall : Int)
    (edit : ¬(a = .omit ∧ m = .omit)) (h : assign s a m wall = some out) : out.ctime = wall := by
  simp only [assign, ite_eq_right edit] at h
  split at h
  · cases h
    rfl
  · contradiction

def write (s : Attr) (wall : Int) : Attr :=
  { s with mtime := wall, ctime := wall }

theorem write_ignores_explicit_future_mtime (s : Attr) (wall future : Int) :
    (write { s with mtime := future } wall).mtime = (write s wall).mtime := rfl

theorem write_ignores_restored_future_ctime (s : Attr) (wall future : Int) :
    write { s with ctime := future } wall = write s wall := rfl

/- A cut commits metadata as well as the projected source. An overlay replaces
   the exact metadata only when it differs; actual CID binding and closure
   transfer are exercised against the encoded objects in Rust. -/
def overlay (basis result : Attr) : Option Attr := if basis = result then none else some result

theorem both_bases_restore (origin prev result : Attr) :
    (overlay origin result).getD origin = result ∧ (overlay prev result).getD prev = result := by
  constructor <;> unfold overlay <;> split <;> simp_all

def document (_ : Nat) : ModelCheck.Json :=
  let rows := [(100, .omit, .omit), (100, .now, .omit), (100, .omit, .now), (100, .now, .now),
    (100, .explicit (minTime + 17), .explicit maxTime), (100, .explicit (-1999999901), .explicit 4294967296000000017),
    (maxTime, .now, .omit)]
  .arr (rows.map fun (c, a, m) =>
    let t := (assign ⟨40, 50, c⟩ a m 99).getD ⟨0, 0, 0⟩
    .arr [.str (toString t.atime), .str (toString t.mtime), .str (toString t.ctime)])

end Portable
end CasInodeTimes
