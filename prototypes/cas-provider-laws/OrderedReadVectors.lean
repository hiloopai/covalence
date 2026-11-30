import OrderedRead
import ModelCheck

namespace OrderedRead.Vectors
open ModelCheck (Json)

private def index : Option Nat → Json := fun i => (i.map Json.num).getD .null

/-- Run both workers to completion before draining the reader; optionally
expire before poll 0, 1, or the final EOF poll. Bytes are distinct slot labels. -/
private def vector (order : List Nat) (bad cut : Option Nat) : Json := Id.run do
  let arrivals := order.map fun i => Event.arrive i (if bad == some i then 99 else i)
  let polls := (List.range 3).flatMap fun i =>
    if cut == some i then [.expire, .poll] else [.poll]
  let s := (arrivals ++ polls).foldl step ({} : State [0, 1])
  let stop := match s.stop with
    | some .corrupt => "corrupt" | some .expired => "expired" | some .eof => "eof"
    | none => "pending"
  return .obj [("arrival", .arr (order.map .num)), ("corrupt", index bad), ("expire", index cut),
    ("visible", .arr (s.visible.map .num)), ("stop", .str stop)]

/-- All 2! arrivals × 3 corruption choices × 4 deadline choices. -/
def document (_ : Nat) : Json := .arr <| [[0, 1], [1, 0]].flatMap fun order =>
  [none, some 0, some 1].flatMap fun bad =>
    [none, some 0, some 1, some 2].map (vector order bad)

end OrderedRead.Vectors
