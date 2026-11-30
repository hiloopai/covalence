/-!
# Ordered release from an admitted batch

`xs` gives the logical payload named at each request position. Equality here
abstracts a sound per-block check (exact version, extent, CID and typed shape),
not a hash implementation. Workers complete independently; only a reader poll
can expose a payload. Expiry is monotone and refers to service yield, not
delivery of bytes already in a socket.
-/

namespace OrderedRead

inductive Stop where | eof | corrupt | expired deriving DecidableEq
inductive Event (α : Type) where | arrive (i : Nat) (bytes : α) | expire | poll

structure State (xs : List α) where
  /-- Pending, failed, or the actual checked payload for this slot. -/
  ready : (i : Nat) → Option (Except Unit { b : α // xs[i]? = some b }) := fun _ => none
  visible : List α := []
  expired : Bool := false
  stop : Option Stop := none

variable {xs : List α} [DecidableEq α]

/-- Exactly one completion per slot. A failed check occupies its own slot;
it does not retroactively invalidate an earlier position. -/
def arrive (s : State xs) (slot : Nat) (bytes : α) : State xs :=
  { s with ready := fun i =>
      if i = slot && i < xs.length && (s.ready i).isNone then
        some (if h : xs[i]? = some bytes then .ok ⟨bytes, h⟩ else .error ())
      else s.ready i }

/-- Observe the next slot, giving an ordered worker error precedence over
the final deadline check. -/
def poll (s : State xs) : State xs :=
  if s.visible.length = xs.length then { s with stop := some .eof }
  else match s.ready s.visible.length with
    | none => s
    | some (.error ()) => { s with stop := some .corrupt }
    | some (.ok b) => if s.expired then { s with stop := some .expired }
                       else { s with visible := s.visible ++ [b.val] }

/-- Apply one worker, deadline or reader event. A terminal stream stays closed. -/
def step (s : State xs) (e : Event α) : State xs :=
  if s.stop.isSome then s else match e with
    | .arrive i b => arrive s i b
    | .expire => { s with expired := true }
    | .poll => poll s

omit [DecidableEq α] in
private theorem poll_prefix (s : State xs) (h : s.visible <+: xs) :
    (poll s).visible <+: xs := by
  unfold poll
  split <;> try exact h
  split <;> try exact h
  split <;> try exact h
  rename_i b _ _
  exact List.prefix_iff_eq_take.mpr (by
    simp only [List.length_append, List.length_cons, List.length_nil, Nat.zero_add]
    rw [List.take_add_one]
    rw [← List.prefix_iff_eq_take.mp h, congrArg Option.toList b.property]
    rfl)

/-- For every batch length and interleaving of arrivals, polls and expiry,
the entire reader-visible history is a prefix of the requested payloads. -/
theorem verified_prefix (events : List (Event α)) (s : State xs) (h : s.visible <+: xs) :
    (events.foldl step s).visible <+: xs := by
  induction events generalizing s with
  | nil => exact h
  | cons e es ih =>
    apply ih
    unfold step
    split <;> try exact h
    cases e <;> first | exact h | exact poll_prefix s h

/-- After the first terminal observation, no suffix can release another block. -/
theorem terminal_closed (s : State xs) (h : s.stop.isSome) (events : List (Event α)) :
    events.foldl step s = s := by
  induction events with
  | nil => rfl
  | cons e es ih => simpa [List.foldl, step, h] using ih

/-- Observing a failed check in request order closes the stream at exactly
the prefix already released, regardless of later worker completions. -/
theorem corrupt_closes (s : State xs) (live : s.stop = none) (next : s.visible.length < xs.length)
    (bad : s.ready s.visible.length = some (.error ())) (events : List (Event α)) :
    (Event.poll :: events).foldl step s = { s with stop := some .corrupt } := by
  simp only [List.foldl_cons, step, live, Option.isSome_none, Bool.false_eq_true, ↓reduceIte,
    poll, Nat.ne_of_lt next, bad]
  exact terminal_closed _ rfl _

/-- Once the original deadline passes, even an already verified slot cannot
extend the visible prefix on any subsequent poll. -/
theorem expired_closed (s : State xs) (h : s.expired = true) (events : List (Event α)) :
    (events.foldl step s).visible = s.visible := by
  induction events generalizing s with
  | nil => rfl
  | cons e es ih =>
    have same : (step s e).expired = true ∧ (step s e).visible = s.visible := by
      unfold step
      split <;> try exact ⟨h, rfl⟩
      cases e with
      | arrive => exact ⟨h, rfl⟩
      | expire => exact ⟨rfl, rfl⟩
      | poll =>
        change (poll s).expired = true ∧ (poll s).visible = s.visible
        unfold poll
        split <;> first | exact ⟨h, rfl⟩ | split <;> simp [h]
    exact (ih _ same.1).trans same.2

end OrderedRead
