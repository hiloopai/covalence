import ModelCheck

/-! Observations after parsing and checking a part. Timestamps are ordered ticks;
identity equality stands for equality of the complete verified manifest. -/
namespace HistoryParts

/-- At the exact second of a new capture it becomes eligible; before it the
previous answer (if any) survives. Inputs are in (timestamp, record-ID) order. -/
def capture (atTime next : Nat) (prior : Option Nat) :=
  if next ≤ atTime then some next else prior

theorem capture_boundary (t : Nat) (p : Option Nat) : capture t t p = some t := by
  simp [capture]

theorem future_preserves (t n : Nat) (p : Option Nat) (h : t < n) : capture t n p = p := by
  simp [capture, Nat.not_le_of_lt h]

/-- After a base, re-presenting the same manifest is a no-op; otherwise only a
successor from the same feed with a later cut time can extend the history. -/
def admit (prev next : Nat) (identical sameFeed later isChange : Bool) : Bool :=
  identical || (sameFeed && later && isChange && next == prev + 1)

theorem replay (n : Nat) : admit n n true true false true = true := rfl

theorem no_gap (p n : Nat) (feed later change : Bool) (h : admit p n false feed later change = true) :
    n = p + 1 := by
  simp [admit] at h
  exact h.2

/-- A deleted node cannot qualify a way. Missing coordinates never stand for zero. -/
def inside (w s e n : Int) : Option (Int × Int) → Bool
  | none => false
  | some (x,y) => w ≤ x && x ≤ e && s ≤ y && y ≤ n

theorem missing_outside (w s e n : Int) : inside w s e n none = false := rfl

private def nums (xs : List Nat) := ModelCheck.Json.arr (xs.map .num)

def document (_ : Nat) : ModelCheck.Json := .obj [
  ("capture", .arr (([0,1,2,3] : List Nat).map fun t => .arr [.num t,
    match capture t 2 (capture t 1 none) with | some v => .num v | none => .null])),
  ("sequence", .arr (([(1, true, true, false), (1,false,true,true), (2,false,true,true),
      (3,false,true,true), (2,false,false,true), (2,false,true,false)] : List (Nat × Bool × Bool × Bool)).map
    fun (n,ident,feed,later) => .arr [.num n,.bool ident,.bool feed,.bool later,
      .bool (admit 1 n ident feed later true)])),
  ("bbox", .arr (([(0,0),(2,2),(2,1),(1,2),(3,1),(1,3)] : List (Nat × Nat)).map
    fun (x,y) => .arr [nums [x,y], .bool (inside 0 0 2 2 (some (x,y)))]))]

end HistoryParts
