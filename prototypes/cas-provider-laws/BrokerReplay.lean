import ModelCheck

/-! One tenant, parent and time-stamped fork ID issued at time zero. The first
successful fork binds its input to a fresh child. `first` denotes that identity,
not a predicted value for the broker's random seed. Times are seconds. -/
namespace BrokerReplay

structure Input where
  slot : String
  basis : String
  deriving BEq

structure State where
  floor : Nat := 0
  bound : Option Input := none

def step (s : State) (wall : Nat) (allow : Bool) (input : Input) : State × String :=
  if !allow then (s, "EACCES") else
  let now := max s.floor wall
  if now ≥ 600 then (⟨now, none⟩, "ETIMEDOUT") else
  match s.bound with
  | none => (⟨now, some input⟩, "first")
  | some prior => (⟨now, some prior⟩, if prior == input then "first" else "EALREADY")

theorem expiry_survives_rollback (s : State) (wall : Nat) (input : Input) (h : 600 ≤ s.floor) :
    (step s wall true input).2 = "ETIMEDOUT" := by
  simp [step, Nat.le_trans h (Nat.le_max_left ..)]

private def trace (s : State) : List (Nat × Bool × Input) → List ModelCheck.Json
  | [] => []
  | (wall, allow, i) :: rest =>
    let (next, reply) := step s wall allow i
    .obj [("wall", .num wall), ("allow", .bool allow), ("slot", .str i.slot),
          ("basis", .str i.basis), ("expect", .str reply)] :: trace next rest

def document (_ : Nat) : ModelCheck.Json :=
  let a := Input.mk "left" "tree"
  .arr (trace {} [(0, true, a), (1, true, a), (2, true, ⟨"right", "tree"⟩),
    (3, true, ⟨"left", "current"⟩), (4, false, a), (599, true, a),
    (600, true, a), (5, true, a)])

end BrokerReplay
