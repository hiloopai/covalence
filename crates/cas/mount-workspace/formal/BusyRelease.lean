namespace BusyRelease

/-- The live registration owns the child service, its writer lease and any delivery right. -/
structure Registration where
  child : Nat
  lease : Nat
  ticket : Bool
  deriving DecidableEq

structure State where
  live : Option Registration
  -- A restart acknowledgement is not a mount capability.
  busyChild : Option Nat
  deriving DecidableEq

inductive Reply where | ok | busy | again | missing
  deriving DecidableEq

/-- Consuming the durable acknowledgement is separate from detaching the mount. -/
def finish (id : Nat) (canClear : Bool) : State × Reply :=
  if canClear then (⟨none, none⟩, .ok) else (⟨none, some id⟩, .again)

/-- One authorized parent and slot. Journal contention can occur before or after unmount. -/
def release (s : State) (id : Nat) (held canPrepare canClear : Bool) : State × Reply :=
  match s.live with
  | some reg => if reg.child != id then (s, .missing)
                else if s.busyChild != some id && !canPrepare then (s, .again)
                else if held || reg.ticket then ({s with busyChild := some id}, .busy)
                else finish id canClear
  | none => if s.busyChild == some id then finish id canClear else (s, .missing)

theorem busy_preserves_registration (s : State) (id : Nat) (held prep clear : Bool)
    (h : (release s id held prep clear).2 = .busy) :
    (release s id held prep clear).1.live = s.live ∧ s.live.isSome ∧
    (release s id held prep clear).1.busyChild = some id := by
  grind [release, finish]

theorem failed_prepare_keeps_live (r : Registration) (held clear : Bool) :
    release ⟨some r, none⟩ r.child held false clear = (⟨some r, none⟩, .again) := by
  simp [release]

theorem failed_clear_keeps_ack (id lease : Nat) (note : Option Nat) :
    release ⟨some ⟨id, lease, false⟩, note⟩ id false true false = (⟨none, some id⟩, .again) := by
  simp [release, finish]

theorem retry_after_close (id lease : Nat) (note : Option Nat) :
    let s := (release ⟨some ⟨id, lease, false⟩, note⟩ id true true true).1
    release s id false true true = (⟨none, none⟩, .ok) := by simp [release, finish]

def restart (s : State) : State := {s with live := none}

theorem retry_after_restart (s : State) (id : Nat) (h : s.busyChild = some id) :
    release (restart s) id false true true = (⟨none, none⟩, .ok) := by simp [restart, release, finish, h]

def trace : List String := Id.run do
  let mut s : State := ⟨some ⟨41, 7, true⟩, none⟩
  let mut rows := []
  for (held, ticket, prep, clear) in [(true,true,false,false), (false,false,false,false),
      (true,true,true,true), (false,true,false,false), (true,false,true,true),
      (false,false,false,false), (false,false,false,false), (false,false,true,true),
      (false,false,true,true)] do
    s := {s with live := s.live.map fun r => {r with ticket}}
    let (next, reply) := release s 41 held prep clear
    let code := match reply with | .busy => "EBUSY" | .ok => "OK" | .missing => "ENOENT" | .again => "EAGAIN"
    rows := rows ++ [s!"{held}\t{ticket}\t{prep}\t{clear}\t{code}\t{next.live.isSome}\t{next.busyChild.isSome}"]
    s := next
  return rows

end BusyRelease

def main : IO Unit := BusyRelease.trace.forM IO.println
