import ObjectIndex

/-! Group commit on one shared numbering head (`SharedHead` in the object index).

Writers reserve numbers in arrival order against the published head plus the
queue of unpublished reservations. A group commit publishes the oldest
reservations as one generation. A failed group or a crash drops every
unpublished reservation. The laws show that this refines publishing one
attachment at a time in reservation order:

* a reserved number is the number the sequential lineage assigns, and
  interleaved reservations and group commits never change it;
* a reservation alone changes no published binding, so nothing is
  acknowledged before its group publishes;
* published bindings survive reservations, group commits and aborts;
* after an abort a new object takes the next number after the published
  counter, and a published object keeps its number;
* pending reservations win against an outside successor, which also needs
  the current generation.

These laws assume a well-formed head, whose counter is its member count.
`Stored` below drops that assumption: it models the stored counter, number
and object rows of a reopened head, which may disagree, and proves that no
acknowledged number is ever rebound. Storage, locks and threads are
implementation obligations; `ArenaPublication` covers request receipts. -/
namespace ArenaGroupCommit
open ScopedObjectIndex

/-- One reservation: an arena and an object. -/
abbrev Request := Owner × ScopedObjectIndex.Id

/-- Attach requests one at a time, in order. -/
def attachAll : State → List Request → Option State
  | s, [] => some s
  | s, (a, id) :: rest =>
    match attach s a id with
    | some (t, _) => attachAll t rest
    | none => none

/-- The published head, its generation and the unpublished reservations. -/
structure Queue where
  durable : State
  generation : Nat
  pending : List Request

/-- The head after every pending reservation is published. -/
def speculative (q : Queue) : Option State := attachAll q.durable q.pending

/-- Keep an object's published or reserved number, or append the next one. -/
def reserve (q : Queue) (a : Owner) (id : ScopedObjectIndex.Id) : Option (Queue × Slot) :=
  match speculative q with
  | none => none
  | some spec =>
    match attach spec a id with
    | none => none
    | some (_, n) =>
      if (slotFor spec a id).isSome then some (q, n)
      else some ({ q with pending := q.pending ++ [(a, id)] }, n)

/-- Publish the oldest `k` reservations as one generation. -/
def commit (q : Queue) (k : Nat) : Option Queue :=
  (attachAll q.durable (q.pending.take k)).map
    fun next => ⟨next, q.generation + 1, q.pending.drop k⟩

/-- A failed group or a crash keeps only the published head. -/
def abort (q : Queue) : Queue := { q with pending := [] }

/-- A number is acknowledged only when the published head binds it. -/
def acked (q : Queue) (a : Owner) (n : Slot) (id : ScopedObjectIndex.Id) : Prop :=
  identify q.durable a n = some id

/-- An outside successor applies at the expected generation with nothing pending. -/
def publish (q : Queue) (expected : Nat) (next : State) : Queue × Bool :=
  if expected = q.generation ∧ q.pending = [] then (⟨next, q.generation + 1, []⟩, true)
  else (q, false)

theorem attachAll_append (s : State) (xs ys : List Request) :
    attachAll s (xs ++ ys) = (attachAll s xs).bind (attachAll · ys) := by
  induction xs generalizing s with
  | nil => rfl
  | cons r rest ih =>
    obtain ⟨a, id⟩ := r
    cases h : attach s a id with
    | none => simp [attachAll, h]
    | some p =>
      obtain ⟨t, n⟩ := p
      simp [attachAll, h, ih]

theorem attachAll_preserves {s t : State} {xs : List Request} {b : Owner} {m : Slot}
    {x : ScopedObjectIndex.Id} (ok : attachAll s xs = some t)
    (bound : identify s b m = some x) : identify t b m = some x := by
  induction xs generalizing s with
  | nil =>
    simp [attachAll] at ok
    subst ok
    exact bound
  | cons r rest ih =>
    obtain ⟨a, id⟩ := r
    cases h : attach s a id with
    | none => simp [attachAll, h] at ok
    | some p =>
      obtain ⟨u, n⟩ := p
      simp [attachAll, h] at ok
      exact ih ok (attach_preserves_number h bound)

theorem attach_bound {s t : State} {a : Owner} {id : ScopedObjectIndex.Id} {n m : Slot}
    (made : attach s a id = some (t, n)) (bound : slotFor s a id = some m) :
    t = s ∧ n = m := by
  cases ho : s.objects id with
  | none => simp [attach_of_absent ho] at made
  | some _ =>
    rw [attach_of_bound ho bound] at made
    simp at made
    obtain ⟨rfl, rfl⟩ := made
    exact ⟨rfl, rfl⟩

theorem attach_present {s t : State} {a : Owner} {id : ScopedObjectIndex.Id} {n : Slot}
    (made : attach s a id = some (t, n)) : ∃ c, s.objects id = some c := by
  cases ho : s.objects id with
  | none => simp [attach_of_absent ho] at made
  | some c => exact ⟨c, rfl⟩

theorem attach_objects {s t : State} {a : Owner} {id : ScopedObjectIndex.Id} {n : Slot}
    (made : attach s a id = some (t, n)) : t.objects = s.objects := by
  obtain ⟨c, ho⟩ := attach_present made
  cases hi : slotFor s a id with
  | some m =>
    obtain ⟨rfl, -⟩ := attach_bound made hi
    rfl
  | none =>
    rw [attach_of_fresh ho hi] at made
    simp at made
    obtain ⟨rfl, -⟩ := made
    rfl

theorem idxOf?_append_fresh {l : List ScopedObjectIndex.Id} {id : ScopedObjectIndex.Id}
    (absent : id ∉ l) : (l ++ [id]).idxOf? id = some l.length := by
  rw [List.idxOf?_eq_some_iff]
  refine ⟨by simp, by simp, ?_⟩
  intro j hj hit
  rw [List.getElem_append_left hj] at hit
  exact absent (hit ▸ List.getElem_mem hj)

/-- The returned number is the object's reverse alias in the successor. -/
theorem attach_slot {s t : State} {a : Owner} {id : ScopedObjectIndex.Id} {n : Slot}
    (made : attach s a id = some (t, n)) : slotFor t a id = some n := by
  obtain ⟨c, ho⟩ := attach_present made
  cases hi : slotFor s a id with
  | some m =>
    obtain ⟨rfl, rfl⟩ := attach_bound made hi
    exact hi
  | none =>
    rw [attach_of_fresh ho hi] at made
    simp at made
    obtain ⟨rfl, rfl⟩ := made
    have absent : id ∉ s.members a := by simpa [slotFor] using hi
    simp [slotFor, idxOf?_append_fresh absent]

/-- Publishing the oldest reservations leaves every queued number unchanged. -/
theorem commit_keeps_speculative {q q' : Queue} {k : Nat} (ok : commit q k = some q') :
    speculative q' = speculative q := by
  unfold commit at ok
  cases h : attachAll q.durable (q.pending.take k) with
  | none => simp [h] at ok
  | some next =>
    simp [h] at ok
    subst ok
    show attachAll next (q.pending.drop k) = attachAll q.durable q.pending
    conv => rhs; rw [← List.take_append_drop k q.pending]
    rw [attachAll_append, h]
    rfl

/-- A reservation extends the speculative head by exactly one attachment. -/
theorem reserve_extends {q q' : Queue} {a : Owner} {id : ScopedObjectIndex.Id} {n : Slot}
    (ok : reserve q a id = some (q', n)) :
    ∃ t t', speculative q = some t ∧ attach t a id = some (t', n) ∧
      speculative q' = some t' := by
  unfold reserve at ok
  cases hs : speculative q with
  | none => simp [hs] at ok
  | some spec =>
    cases ht : attach spec a id with
    | none => simp [hs, ht] at ok
    | some p =>
      obtain ⟨t', m⟩ := p
      by_cases bound : (slotFor spec a id).isSome
      · simp [hs, ht, bound] at ok
        obtain ⟨rfl, rfl⟩ := ok
        obtain ⟨m', hm⟩ := Option.isSome_iff_exists.mp bound
        obtain ⟨same, -⟩ := attach_bound ht hm
        subst same
        exact ⟨_, _, rfl, ht, hs⟩
      · simp [hs, ht, bound] at ok
        obtain ⟨rfl, rfl⟩ := ok
        refine ⟨spec, t', rfl, ht, ?_⟩
        have hs' : attachAll q.durable q.pending = some spec := hs
        show attachAll q.durable (q.pending ++ [(a, id)]) = some t'
        rw [attachAll_append, hs']
        simp [attachAll, ht]

/-- The reserved number binds the object, both ways, once the queue publishes. -/
theorem reserve_identifies {q q' : Queue} {a : Owner} {id : ScopedObjectIndex.Id} {n : Slot}
    (ok : reserve q a id = some (q', n)) :
    ∃ t, speculative q' = some t ∧ slotFor t a id = some n ∧ identify t a n = some id := by
  obtain ⟨_, t', -, made, hs'⟩ := reserve_extends ok
  exact ⟨t', hs', attach_slot made, attach_identifies made⟩

/-- A reservation changes no published binding or generation. -/
theorem reserve_publishes_nothing {q q' : Queue} {a : Owner} {id : ScopedObjectIndex.Id}
    {n : Slot} (ok : reserve q a id = some (q', n)) :
    q'.durable = q.durable ∧ q'.generation = q.generation := by
  unfold reserve at ok
  cases hs : speculative q with
  | none => simp [hs] at ok
  | some spec =>
    cases ht : attach spec a id with
    | none => simp [hs, ht] at ok
    | some p =>
      by_cases bound : (slotFor spec a id).isSome
      · simp [hs, ht, bound] at ok
        obtain ⟨rfl, -⟩ := ok
        exact ⟨rfl, rfl⟩
      · simp [hs, ht, bound] at ok
        obtain ⟨rfl, -⟩ := ok
        exact ⟨rfl, rfl⟩

/-- No acknowledgment before publication: reserving acknowledges nothing new. -/
theorem reserve_keeps_ack {q q' : Queue} {a b : Owner} {id x : ScopedObjectIndex.Id}
    {n m : Slot} (ok : reserve q a id = some (q', n)) : acked q' b m x ↔ acked q b m x := by
  simp [acked, (reserve_publishes_nothing ok).1]

theorem abort_keeps_ack (q : Queue) (b : Owner) (m : Slot) (x : ScopedObjectIndex.Id) :
    acked (abort q) b m x ↔ acked q b m x := Iff.rfl

theorem commit_keeps_ack {q q' : Queue} {k : Nat} {b : Owner} {m : Slot}
    {x : ScopedObjectIndex.Id} (ok : commit q k = some q') (bound : acked q b m x) :
    acked q' b m x := by
  unfold commit at ok
  cases h : attachAll q.durable (q.pending.take k) with
  | none => simp [h] at ok
  | some next =>
    simp [h] at ok
    subst ok
    exact attachAll_preserves h bound

/-- A second reservation of the same object returns the first number and queues nothing. -/
theorem first_writer_wins {q q₁ : Queue} {a : Owner} {id : ScopedObjectIndex.Id} {n : Slot}
    (ok : reserve q a id = some (q₁, n)) : reserve q₁ a id = some (q₁, n) := by
  obtain ⟨_, t', -, made, hs⟩ := reserve_extends ok
  obtain ⟨c, hc⟩ := attach_present made
  have ho : t'.objects id = some c := by rw [attach_objects made]; exact hc
  have slot := attach_slot made
  have again : attach t' a id = some (t', n) := attach_of_bound ho slot
  simp [reserve, hs, again, slot]

/-- A new object's number is the next one after every published and queued number. -/
theorem reserve_next {q q' : Queue} {a : Owner} {id : ScopedObjectIndex.Id} {n : Slot}
    {t : State} (ok : reserve q a id = some (q', n)) (hs : speculative q = some t)
    (fresh : slotFor t a id = none) : n.number = (t.members a).length + 1 := by
  obtain ⟨t₀, _, hs₀, made, -⟩ := reserve_extends ok
  rw [hs] at hs₀
  cases hs₀
  obtain ⟨c, ho⟩ := attach_present made
  rw [attach_of_fresh ho fresh] at made
  simp at made
  obtain ⟨-, rfl⟩ := made
  rfl

/-- After a failed group or a crash, numbering restarts right after the published counter. -/
theorem abort_renumbers {q q' : Queue} {a : Owner} {id : ScopedObjectIndex.Id} {n : Slot}
    (ok : reserve (abort q) a id = some (q', n)) (fresh : slotFor q.durable a id = none) :
    n.number = (q.durable.members a).length + 1 :=
  reserve_next ok rfl fresh

/-- After a crash, an acknowledged object keeps its number. -/
theorem recovered_number {q : Queue} {a : Owner} {id : ScopedObjectIndex.Id} {n : Slot}
    {c : Cid} (bound : slotFor q.durable a id = some n) (present : q.durable.objects id = some c) :
    reserve (abort q) a id = some (abort q, n) := by
  have made : attach q.durable a id = some (q.durable, n) := attach_of_bound present bound
  have hs : speculative (abort q) = some q.durable := rfl
  simp [reserve, hs, made, bound]

/-- Interleaved reservations and group commits. -/
inductive Step : Queue → Queue → Prop
  | reserve {q q' : Queue} {a : Owner} {id : ScopedObjectIndex.Id} {n : Slot} :
      reserve q a id = some (q', n) → Step q q'
  | commit {q q' : Queue} {k : Nat} : commit q k = some q' → Step q q'

/-- Any number of steps from a fixed queue. -/
inductive Steps (q : Queue) : Queue → Prop
  | refl : Steps q q
  | tail {r q' : Queue} : Steps q r → Step r q' → Steps q q'

theorem step_keeps_reserved {q q' : Queue} {t : State} {b : Owner} {m : Slot}
    {x : ScopedObjectIndex.Id} (step : Step q q') (hs : speculative q = some t)
    (bound : identify t b m = some x) :
    ∃ t', speculative q' = some t' ∧ identify t' b m = some x := by
  cases step with
  | commit ok => exact ⟨t, (commit_keeps_speculative ok).trans hs, bound⟩
  | reserve ok =>
    obtain ⟨t₀, t', hs₀, made, hs'⟩ := reserve_extends ok
    rw [hs] at hs₀
    cases hs₀
    exact ⟨t', hs', attach_preserves_number made bound⟩

theorem steps_keep_reserved {q q' : Queue} {t : State} {b : Owner} {m : Slot}
    {x : ScopedObjectIndex.Id} (path : Steps q q') (hs : speculative q = some t)
    (bound : identify t b m = some x) :
    ∃ t', speculative q' = some t' ∧ identify t' b m = some x := by
  induction path with
  | refl => exact ⟨t, hs, bound⟩
  | tail _ step ih =>
    obtain ⟨t', hs', bound'⟩ := ih
    exact step_keeps_reserved step hs' bound'

/-- Refinement: a reserved number keeps its object through any interleaving and
is acknowledged once the queue drains. -/
theorem reserved_number_published {q q₁ q₂ : Queue} {a : Owner} {id : ScopedObjectIndex.Id}
    {n : Slot} (ok : reserve q a id = some (q₁, n)) (path : Steps q₁ q₂)
    (drained : q₂.pending = []) : acked q₂ a n id := by
  obtain ⟨t, ht, -, hid⟩ := reserve_identifies ok
  obtain ⟨t', hs', bound⟩ := steps_keep_reserved path ht hid
  have published : speculative q₂ = some q₂.durable := by
    simp [speculative, drained, attachAll]
  rw [published] at hs'
  cases hs'
  exact bound

/-- Pending reservations win against an outside successor. -/
theorem publish_waits_for_pending (q : Queue) (expected : Nat) (next : State)
    (busy : q.pending ≠ []) : publish q expected next = (q, false) := by
  simp [publish, busy]

/-- An outside successor built on an older generation is refused. -/
theorem publish_stale (q : Queue) (expected : Nat) (next : State)
    (stale : expected ≠ q.generation) : publish q expected next = (q, false) := by
  simp [publish, stale]

private def num (slot : Slot) : ModelCheck.Json := .num slot.number

private def pair (slot : Slot) (generation : Nat) : ModelCheck.Json :=
  .arr [num slot, .num generation]

/-- The scripted interleaving that `tests/shared_head.rs` replays. -/
def document (_ : Nat) : ModelCheck.Json := _root_.Id.run do
  let base := (List.range 8).foldl (fun s i => put s (i + 1) (101 + i)) empty
  let q : Queue := ⟨base, 0, []⟩
  -- One writer alone publishes a group of one.
  let some (q, first) := reserve q 11 1 | return .null
  let some q := commit q 1 | return .null
  let firstGeneration := q.generation
  -- A pending reservation is invisible, wins against an outside successor,
  -- and a second writer of the same object joins it.
  let some (q, owner) := reserve q 11 2 | return .null
  let visible := slotFor q.durable 11 2
  let outside := (publish q q.generation base).2
  let some (q, joined) := reserve q 11 2 | return .null
  let some (q, third) := reserve q 11 3 | return .null
  let some q := commit q 1 | return .null
  let ownerGeneration := q.generation
  let some q := commit q 1 | return .null
  let thirdGeneration := q.generation
  -- A failed group publishes nothing; the next object takes the freed number.
  let some (q, failed) := reserve q 11 4 | return .null
  let q := abort q
  let failedGeneration := q.generation
  let some (q, renumbered) := reserve q 11 5 | return .null
  let some q := commit q 1 | return .null
  let renumberedGeneration := q.generation
  let some (q, after) := reserve q 11 4 | return .null
  let some q := commit q 1 | return .null
  let afterGeneration := q.generation
  -- Two outside successors: the first publisher wins, the loser replays.
  let some (left, detachedLeft) := attach q.durable 11 6 | return .null
  let some (right, detachedRight) := attach q.durable 11 7 | return .null
  let expected := q.generation
  let (q, won) := publish q expected left
  let (q, lost) := publish q expected right
  let some (q, replayed) := reserve q 11 7 | return .null
  let some q := commit q 1 | return .null
  let replayedGeneration := q.generation
  -- A crash loses an unpublished reservation and keeps published numbers.
  let some (q, unpublished) := reserve q 11 8 | return .null
  let q := abort q
  let some (q, recovered) := reserve q 11 2 | return .null
  let some (q, fresh) := reserve q 11 8 | return .null
  let some q := commit q 1 | return .null
  let numbers := (List.range 8).map fun i =>
    ((identify q.durable 11 ⟨i⟩).map ModelCheck.Json.num).getD .null
  return .obj [
    ("first", pair first firstGeneration),
    ("pending_visible", (visible.map num).getD .null),
    ("outside_while_pending", .bool outside),
    ("owner", pair owner ownerGeneration),
    ("joined", pair joined ownerGeneration),
    ("third", pair third thirdGeneration),
    ("failed", num failed),
    ("failed_generation", .num failedGeneration),
    ("renumbered", pair renumbered renumberedGeneration),
    ("after", pair after afterGeneration),
    ("detached", .arr [num detachedLeft, num detachedRight]),
    ("won", .bool won),
    ("lost", .bool lost),
    ("replayed", pair replayed replayedGeneration),
    ("unpublished", num unpublished),
    ("recovered", num recovered),
    ("fresh", pair fresh q.generation),
    ("identities", .arr numbers)]


/-! ## Stored rows of a reopened head

The model above keeps an arena as its member list, so the counter is the
list's length and nothing can be bound above it. The stored names map
has separate counter, number and object rows, and `ObjectIndex::open` reads them without checking that they agree. On
an opened head with counter 1 and a reciprocal binding at 3, `SharedHead`
acknowledged 3; a group then numbered 2 and 3, checked only 2 (`validFirst`)
and replaced 3. `reserved_number_published` could not see this: its `commit`
replays sequential `attach`, which always appends after the members.

This section models the stored rows and the queue as `SharedHead` runs it:
numbers are fixed at reservation, and `bind_all` (`bindAll`) checks them
against the published head before it writes them with insert-or-replace
edits. Every head is allowed, however its rows disagree. The laws:

* `acked_never_rebound`: from any stored head, through any interleaving of
  reservations, group commits, aborts and outside successors that keep the
  head's bindings, an acknowledged number keeps its object. This holds with
  and without the counter check.
* `reserve_refuses_behind`: with the counter check, an arena whose counter is
  below a bound number reserves nothing for a new object.
* `consistent_unbound_above`, `bindAll_keeps_consistent`: in an arena that
  passes the check, every number above the counter is free, and groups keep
  it so; the group's own check is then defence in depth.
* `encode_consistent`, `consistent_first_free`: heads of the member-list model
  always pass the check, and on such heads checking the first number is as good
  as checking all of them, so the first model could not tell the two apart.
* `first_number_check_rebinds`, `group_check_refuses`,
  `counter_check_refuses`: a counter below a previously bound number, checked by evaluation.

Object existence is checked as in the model above and omitted here. -/
namespace Stored

/-- The value of the newest row with key `k`, as a map lookup reads it. -/
def target : List (Nat × Nat) → Nat → Option Nat
  | [], _ => none
  | (m, x) :: rest, k => if m = k then some x else target rest k

/-- One arena's stored rows, newest first. Nothing ties them together. -/
structure Rows where
  /-- The counter row: the highest number allocated, or zero. -/
  counter : Nat
  /-- Number rows: a number and the object it names. -/
  numbers : List (Nat × Nat)
  /-- Object rows: an object and its number. -/
  slots : List (Nat × Nat)

/-- Number `n` names object `x`, and `x`'s object row names `n`. -/
def Bound (r : Rows) (n x : Nat) : Prop :=
  target r.numbers n = some x ∧ target r.slots x = some n

/-- What `slot_for` reports for an object. -/
inductive Found where
  | unbound
  | bound (n : Nat)
  | invalid
  deriving DecidableEq, Repr

/-- `slot_for`: an object's number, checked both ways. -/
def slotFor (r : Rows) (x : Nat) : Found :=
  match target r.slots x with
  | none => .unbound
  | some n => if target r.numbers n = some x then .bound n else .invalid

/-- The counter check: no number above the counter is bound. -/
def consistent (r : Rows) : Bool := r.numbers.all fun row => decide (row.1 ≤ r.counter)

/-- A stored head: the rows of every arena. -/
abbrev Head := Owner → Rows

/-- A reservation: arena, object and the number fixed for it. -/
abbrev Row := Owner × Nat × Nat

/-- Write one binding and move the counter, with insert-or-replace edits. -/
def insert (h : Head) : Row → Head
  | (a, x, n) => fun b =>
    if b = a then { counter := n, numbers := (n, x) :: (h a).numbers, slots := (x, n) :: (h a).slots }
    else h b

/-- `bind_all`'s checks against the published head `base`: each arena's
numbers continue its counter, and every destination is unbound. -/
def valid (base : Head) : (Owner → Nat) → List Row → Bool
  | _, [] => true
  | last, (a, _, n) :: rest =>
    n == last a + 1 && (target (base a).numbers n).isNone &&
      valid base (fun b => if b = a then n else last b) rest

/-- The weakened check looks up only the first number in each arena. -/
def validFirst (base : Head) : (Owner → Nat) → (Owner → Bool) → List Row → Bool
  | _, _, [] => true
  | last, seen, (a, _, n) :: rest =>
    n == last a + 1 && (seen a || (target (base a).numbers n).isNone) &&
      validFirst base (fun b => if b = a then n else last b) (fun b => b = a || seen b) rest

/-- One group: check against the published head, then bind every row. -/
def bindAll (base : Head) (rows : List Row) : Option Head :=
  if valid base (fun a => (base a).counter) rows then some (rows.foldl insert base) else none

/-- The group commit with the first-number check only. -/
def bindAllFirst (base : Head) (rows : List Row) : Option Head :=
  if validFirst base (fun a => (base a).counter) (fun _ => false) rows then
    some (rows.foldl insert base)
  else none

/-- The published head, its generation and the reservations in order. -/
structure Queue where
  durable : Head
  generation : Nat
  pending : List Row

/-- The highest number reserved in arena `a`, else the published counter `c`. -/
def lastIn (a : Owner) : List Row → Nat → Nat
  | [], c => c
  | (b, _, n) :: rest, c => lastIn a rest (if b = a then n else c)

/-- The number already reserved for an object, if any. -/
def joined (a : Owner) (x : Nat) : List Row → Option Nat
  | [] => none
  | (b, y, n) :: rest => if b = a ∧ y = x then some n else joined a x rest

/-- `SharedHead::attach` up to the reservation: an existing number, a joined
reservation, or the next number. With `check`, an arena whose counter is
below a bound number is refused first. -/
def reserve (check : Bool) (q : Queue) (a : Owner) (x : Nat) : Option (Queue × Nat) :=
  match slotFor (q.durable a) x with
  | .invalid => none
  | .bound n => some (q, n)
  | .unbound =>
    if check && !consistent (q.durable a) then none
    else
      match joined a x q.pending with
      | some n => some (q, n)
      | none =>
        let n := lastIn a q.pending (q.durable a).counter + 1
        some ({ q with pending := q.pending ++ [(a, x, n)] }, n)

/-- Publish the oldest `k` reservations as one group, if `bindAll` accepts them. -/
def commit (q : Queue) (k : Nat) : Option Queue :=
  (bindAll q.durable (q.pending.take k)).map fun next =>
    ⟨next, q.generation + 1, q.pending.drop k⟩

/-- A failed group or a crash keeps only the published head. -/
def abort (q : Queue) : Queue := { q with pending := [] }

/-- An outside successor applies at the expected generation with nothing pending. -/
def publish (q : Queue) (expected : Nat) (next : Head) : Queue × Bool :=
  if expected = q.generation ∧ q.pending = [] then (⟨next, q.generation + 1, []⟩, true)
  else (q, false)

/-- A number is acknowledged when the published head binds it both ways. -/
def acked (q : Queue) (a : Owner) (n x : Nat) : Prop := Bound (q.durable a) n x

/-- The caller's obligation for `publish`: the successor keeps every binding. -/
def Keeps (h next : Head) : Prop := ∀ a n x, Bound (h a) n x → Bound (next a) n x

/-- Steps of the shared head, with or without the counter check. -/
inductive Step (check : Bool) : Queue → Queue → Prop
  | reserve {q q' : Queue} {a : Owner} {x n : Nat} :
      reserve check q a x = some (q', n) → Step check q q'
  | commit {q q' : Queue} {k : Nat} : commit q k = some q' → Step check q q'
  | abort {q : Queue} : Step check q (abort q)
  | publish {q : Queue} {expected : Nat} {next : Head} :
      Keeps q.durable next → (publish q expected next).2 = true →
      Step check q (publish q expected next).1

/-- Any number of steps from a fixed queue. -/
inductive Steps (check : Bool) (q : Queue) : Queue → Prop
  | refl : Steps check q q
  | tail {r q' : Queue} : Steps check q r → Step check r q' → Steps check q q'

/-- Each reserved object is unnumbered when the rows before it are bound. -/
def FreshIn : Head → List Row → Prop
  | _, [] => True
  | h, (a, x, n) :: rest => target (h a).slots x = none ∧ FreshIn (insert h (a, x, n)) rest

theorem insert_keeps {h : Head} {a b : Owner} {y m n x : Nat} (bound : Bound (h b) n x)
    (other : a = b → m ≠ n ∧ y ≠ x) : Bound (insert h (a, y, m) b) n x := by
  by_cases hb : b = a
  · subst hb
    obtain ⟨hm, hy⟩ := other rfl
    unfold Bound at bound ⊢
    simp [insert, target, hm, hy, bound.1, bound.2]
  · simpa [insert, hb] using bound

theorem fold_keeps {rows : List Row} {h : Head} {b : Owner} {n x : Nat}
    (free : ∀ r ∈ rows, r.1 = b → r.2.2 ≠ n) (fresh : FreshIn h rows)
    (bound : Bound (h b) n x) : Bound ((rows.foldl insert h) b) n x := by
  induction rows generalizing h with
  | nil => exact bound
  | cons r rest ih =>
    obtain ⟨a, y, m⟩ := r
    obtain ⟨unnumbered, fresh⟩ := fresh
    apply ih (fun r hr => free r (List.mem_cons_of_mem _ hr)) fresh
    refine insert_keeps bound fun hab => ⟨free _ (List.mem_cons_self ..) hab, ?_⟩
    subst hab
    intro hyx
    subst hyx
    have slot := bound.2
    rw [unnumbered] at slot
    nomatch slot

theorem valid_free {base : Head} {last : Owner → Nat} {rows : List Row}
    (ok : valid base last rows = true) : ∀ r ∈ rows, target (base r.1).numbers r.2.2 = none := by
  induction rows generalizing last with
  | nil => simp
  | cons r rest ih =>
    obtain ⟨a, y, m⟩ := r
    simp only [valid, Bool.and_eq_true, Option.isNone_iff_eq_none] at ok
    intro s hs
    cases List.mem_cons.mp hs with
    | inl h => subst h; exact ok.1.2
    | inr h => exact ih ok.2 s h

/-- A group binds only numbers that the published head leaves free, so it keeps
every binding of that head whose object it does not renumber. -/
theorem bindAll_keeps {base next : Head} {rows : List Row} {b : Owner} {n x : Nat}
    (ok : bindAll base rows = some next) (fresh : FreshIn base rows)
    (bound : Bound (base b) n x) : Bound (next b) n x := by
  unfold bindAll at ok
  split at ok
  · rename_i hv
    cases ok
    refine fold_keeps (fun r hr hrb => ?_) fresh bound
    have := valid_free hv r hr
    rw [hrb] at this
    intro hn
    rw [hn, bound.1] at this
    nomatch this
  · nomatch ok

theorem freshIn_append {h : Head} {xs ys : List Row} :
    FreshIn h (xs ++ ys) ↔ FreshIn h xs ∧ FreshIn (xs.foldl insert h) ys := by
  induction xs generalizing h with
  | nil => simp [FreshIn]
  | cons r rest ih =>
    obtain ⟨a, y, m⟩ := r
    simp [FreshIn, ih, and_assoc]

theorem fold_slots {rows : List Row} {h : Head} {a : Owner} {x : Nat}
    (none_here : ∀ r ∈ rows, ¬ (r.1 = a ∧ r.2.1 = x)) :
    target ((rows.foldl insert h) a).slots x = target (h a).slots x := by
  induction rows generalizing h with
  | nil => rfl
  | cons r rest ih =>
    obtain ⟨b, y, m⟩ := r
    rw [List.foldl_cons, ih (fun r hr => none_here r (List.mem_cons_of_mem _ hr))]
    have := none_here _ (List.mem_cons_self ..)
    by_cases hab : a = b
    · subst hab
      have hy : y ≠ x := fun hy => this ⟨rfl, hy⟩
      simp [insert, target, hy]
    · simp [insert, hab]

theorem joined_none {a : Owner} {x : Nat} {rows : List Row} (h : joined a x rows = none) :
    ∀ r ∈ rows, ¬ (r.1 = a ∧ r.2.1 = x) := by
  induction rows with
  | nil => simp
  | cons r rest ih =>
    obtain ⟨b, y, m⟩ := r
    simp only [joined] at h
    split at h
    · nomatch h
    · rename_i hne
      intro s hs
      cases List.mem_cons.mp hs with
      | inl e => subst e; exact hne
      | inr e => exact ih h s e

theorem reserve_durable {check : Bool} {q q' : Queue} {a : Owner} {x n : Nat}
    (ok : reserve check q a x = some (q', n)) : q'.durable = q.durable := by
  unfold reserve at ok
  split at ok
  · nomatch ok
  · cases ok; rfl
  · split at ok
    · nomatch ok
    · split at ok
      · cases ok; rfl
      · cases ok; rfl

theorem reserve_keeps_fresh {check : Bool} {q q' : Queue} {a : Owner} {x n : Nat}
    (fresh : FreshIn q.durable q.pending) (ok : reserve check q a x = some (q', n)) :
    FreshIn q'.durable q'.pending := by
  unfold reserve at ok
  split at ok
  · nomatch ok
  · cases ok; exact fresh
  · rename_i unbound
    split at ok
    · nomatch ok
    · split at ok
      · cases ok; exact fresh
      · rename_i none_joined
        cases ok
        refine freshIn_append.mpr ⟨fresh, ?_, trivial⟩
        rw [fold_slots (joined_none none_joined)]
        unfold slotFor at unbound
        split at unbound
        · assumption
        · split at unbound <;> nomatch unbound

theorem commit_keeps_fresh {q q' : Queue} {k : Nat} (fresh : FreshIn q.durable q.pending)
    (ok : commit q k = some q') : FreshIn q'.durable q'.pending := by
  unfold commit at ok
  cases hb : bindAll q.durable (q.pending.take k) with
  | none => simp [hb] at ok
  | some next =>
    simp only [hb, Option.map_some] at ok
    cases ok
    unfold bindAll at hb
    split at hb
    · cases hb
      rw [← List.take_append_drop k q.pending] at fresh
      exact (freshIn_append.mp fresh).2
    · nomatch hb

/-- A group commit keeps every acknowledged number. -/
theorem commit_keeps_ack {q q' : Queue} {k : Nat} {b : Owner} {n x : Nat}
    (fresh : FreshIn q.durable q.pending) (ok : commit q k = some q')
    (h : acked q b n x) : acked q' b n x := by
  unfold commit at ok
  cases hb : bindAll q.durable (q.pending.take k) with
  | none => simp [hb] at ok
  | some next =>
    simp only [hb, Option.map_some] at ok
    cases ok
    rw [← List.take_append_drop k q.pending] at fresh
    exact bindAll_keeps hb (freshIn_append.mp fresh).1 h

theorem step_keeps {check : Bool} {q q' : Queue} (step : Step check q q')
    (fresh : FreshIn q.durable q.pending) :
    FreshIn q'.durable q'.pending ∧ ∀ b n x, acked q b n x → acked q' b n x := by
  cases step with
  | reserve ok =>
    exact ⟨reserve_keeps_fresh fresh ok, fun b n x h => by
      unfold acked; rw [reserve_durable ok]; exact h⟩
  | commit ok => exact ⟨commit_keeps_fresh fresh ok, fun _ _ _ => commit_keeps_ack fresh ok⟩
  | abort => exact ⟨trivial, fun _ _ _ h => h⟩
  | publish keeps won =>
    rename_i expected next
    unfold publish at won ⊢
    by_cases hc : expected = q.generation ∧ q.pending = []
    · simp only [hc, and_self, ↓reduceIte]
      exact ⟨trivial, fun b n x h => keeps b n x h⟩
    · simp only [hc, ↓reduceIte] at won
      nomatch won

/-- No acknowledged number is ever rebound. From any stored head with nothing
pending, consistent or not, and with or without the counter check, a number
the published head binds keeps its object through every later step. -/
theorem acked_never_rebound {check : Bool} {q₀ q₁ q₂ : Queue} {b : Owner} {n x : Nat}
    (reopened : q₀.pending = []) (before : Steps check q₀ q₁) (after : Steps check q₁ q₂)
    (h : acked q₁ b n x) : acked q₂ b n x := by
  have reach : ∀ {q}, Steps check q₀ q → FreshIn q.durable q.pending := by
    intro q path
    induction path with
    | refl => rw [reopened]; trivial
    | tail _ step ih => exact (step_keeps step ih).1
  induction after with
  | refl => exact h
  | tail path step ih =>
    exact (step_keeps step (reach (Steps.trans before path))).2 _ _ _ ih
where
  /-- Two step sequences one after the other. -/
  Steps.trans {check : Bool} {a b c : Queue} : Steps check a b → Steps check b c → Steps check a c := by
    intro left right
    induction right with
    | refl => exact left
    | tail _ step ih => exact Steps.tail ih step

/-- With the counter check, an arena whose counter is below a bound number
reserves nothing for an unnumbered object. -/
theorem reserve_refuses_behind {q : Queue} {a : Owner} {x : Nat}
    (behind : consistent (q.durable a) = false) (unbound : slotFor (q.durable a) x = .unbound) :
    reserve true q a x = none := by
  simp [reserve, unbound, behind]

/-- In an arena that passes the check, every number above the counter is free. -/
theorem consistent_unbound_above {r : Rows} {m : Nat} (ok : consistent r = true)
    (above : r.counter < m) : target r.numbers m = none := by
  unfold consistent at ok
  generalize r.numbers = rows at ok ⊢
  induction rows with
  | nil => rfl
  | cons row rest ih =>
    obtain ⟨k, y⟩ := row
    simp only [List.all_cons, Bool.and_eq_true, decide_eq_true_eq] at ok
    have hne : ¬ k = m := by omega
    simp only [target, hne, ↓reduceIte]
    exact ih ok.2

/-- On a consistent arena the first number is free exactly when all are, so
the first-number check and the full check agree there. -/
theorem consistent_first_free {r : Rows} (ok : consistent r = true) (k : Nat) :
    ∀ m, r.counter + 1 ≤ m → m ≤ r.counter + 1 + k → target r.numbers m = none :=
  fun _ lo _ => consistent_unbound_above ok (by omega)

theorem insert_consistent {h : Head} {a b : Owner} {x n : Nat} (ok : consistent (h b) = true)
    (grows : a = b → (h a).counter ≤ n) : consistent (insert h (a, x, n) b) = true := by
  by_cases hb : b = a
  · subst hb
    have le := grows rfl
    unfold consistent at ok ⊢
    rw [List.all_eq_true] at ok
    simp only [insert, ite_true, List.all_cons, Nat.le_refl, decide_true, Bool.true_and,
      List.all_eq_true, decide_eq_true_eq]
    intro row hr
    have := ok row hr
    simp only [decide_eq_true_eq] at this
    omega
  · simpa [insert, hb] using ok

theorem valid_grows {base : Head} {last : Owner → Nat} {rows : List Row} {h : Head}
    (ok : valid base last rows = true) (below : ∀ b, (h b).counter ≤ last b)
    (consistent_h : ∀ b, consistent (h b) = true) :
    ∀ b, consistent ((rows.foldl insert h) b) = true := by
  induction rows generalizing last h with
  | nil => exact consistent_h
  | cons r rest ih =>
    obtain ⟨a, y, m⟩ := r
    simp only [valid, Bool.and_eq_true, beq_iff_eq] at ok
    rw [List.foldl_cons]
    refine ih ok.2 (fun b => ?_) (fun b => insert_consistent (consistent_h b) ?_)
    · by_cases hb : b = a
      · subst hb; simp [insert]
      · simpa [insert, hb] using below b
    · intro hab; subst hab; have := below a; omega

/-- A group keeps every consistent arena consistent. -/
theorem bindAll_keeps_consistent {base next : Head} {rows : List Row}
    (ok : bindAll base rows = some next) (consistent_base : ∀ b, consistent (base b) = true) :
    ∀ b, consistent (next b) = true := by
  unfold bindAll at ok
  split at ok
  · rename_i hv
    cases ok
    exact valid_grows hv (fun _ => Nat.le_refl _) consistent_base
  · nomatch ok

/-- Number rows `k+1, k+2, …` for a member list, as `attach` writes them. -/
def numbered : List Nat → Nat → List (Nat × Nat)
  | [], _ => []
  | x :: xs, k => (k + 1, x) :: numbered xs (k + 1)

/-- The stored rows of a member-list arena: counter = number of members. -/
def encode (s : State) (a : Owner) : Rows :=
  let xs := s.members a
  { counter := xs.length, numbers := numbered xs 0, slots := (numbered xs 0).map fun r => (r.2, r.1) }

theorem numbered_le (xs : List Nat) (k : Nat) : ∀ r ∈ numbered xs k, r.1 ≤ k + xs.length := by
  induction xs generalizing k with
  | nil => simp [numbered]
  | cons x rest ih =>
    intro r hr
    simp only [numbered, List.mem_cons] at hr
    cases hr with
    | inl h => subst h; simp only [List.length_cons]; omega
    | inr h => have := ih (k + 1) r h; simp only [List.length_cons]; omega

/-- Every head of the member-list model passes the counter check: the first
model assumed what `SharedHead` must now check. -/
theorem encode_consistent (s : State) (a : Owner) : consistent (encode s a) = true := by
  unfold consistent encode
  simp only [List.all_eq_true, decide_eq_true_eq]
  intro r hr
  have := numbered_le (s.members a) 0 r hr
  omega

/-- A reopened arena 2 with an inconsistent counter: counter 1, number 1 names object 0 and
number 3 names object 2, both ways; number 2 is free. -/
def reopened : Head := fun a =>
  if a = 2 then { counter := 1, numbers := [(1, 0), (3, 2)], slots := [(0, 1), (2, 3)] }
  else { counter := 0, numbers := [], slots := [] }

/-- The queued group: objects 20 and 21 at 2 and 3. -/
def collidingGroup : List Row := [(2, 20, 2), (2, 21, 3)]

theorem reopened_acks_three : slotFor (reopened 2) 2 = .bound 3 := by decide

/-- Checking only the first destination lets the group rebind number 3 to object 21. -/
theorem first_number_check_rebinds :
    (bindAllFirst reopened collidingGroup).map (fun h => target (h 2).numbers 3) = some (some 21) := by
  decide

/-- Checking every destination refuses the group; nothing is published. -/
theorem group_check_refuses : (bindAll reopened collidingGroup).isNone = true := by decide

/-- With the counter check, the first new object is already refused. -/
theorem counter_check_refuses : reserve true ⟨reopened, 1, []⟩ 2 20 = none := by decide

private def opt : Option Nat → ModelCheck.Json
  | some n => .num n
  | none => .null

/-- A group whose second number is already bound. Compare reserving with
the counter check, checking all group destinations, and checking only the
first destination. The Rust object-index tests replay these vectors. -/
def document (_ : Nat) : ModelCheck.Json := _root_.Id.run do
  let q : Queue := ⟨reopened, 1, []⟩
  let existing := match slotFor (q.durable 2) 2 with
    | .bound n => some n
    | _ => none
  -- With the counter check, neither new object is reserved.
  let refused := [20, 21].map fun x => (reserve true q 2 x).isNone
  -- Without it, both are reserved and the group fails as a whole.
  let some (q₁, x) := reserve false q 2 20 | return .null
  let some (q₂, y) := reserve false q₁ 2 21 | return .null
  let group := commit q₂ 2
  let after := (group.map Queue.durable).getD q₂.durable
  let first := bindAllFirst q₂.durable (q₂.pending.take 2)
  return .obj [
    ("arena", .num 2),
    ("counter", .num (reopened 2).counter),
    ("bound", .arr ((reopened 2).numbers.map fun r => .arr [.num r.1, .num r.2])),
    ("existing", .arr [.num 2, opt existing]),
    ("counter_check_refused", .arr (refused.map .bool)),
    ("group", .arr [.arr [.num 20, .num x], .arr [.num 21, .num y]]),
    ("group_published", .bool group.isSome),
    ("group_counter", .num (after 2).counter),
    ("group_number_3", opt (target (after 2).numbers 3)),
    ("first_number_check_published", .bool first.isSome),
    ("first_number_check_number_3",
      opt (first.bind fun h => target (h 2).numbers 3))]

end Stored

end ArenaGroupCommit
