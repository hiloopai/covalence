import ObjectIndex
import RefLaws

/-! An object-index commit header and single-reference append protocol.
Content identifiers stand for checked, retained blocks. Acknowledgment models
delivery of the authority reply to the caller. The codec and durable commit
are assumptions of this model. -/
namespace ArenaPublication
open ScopedObjectIndex

structure Header where
  state : Cid
  parents : List Cid
  metadata : Nat
  deriving DecidableEq

def Header.fields (c : Header) : Cid × List Cid × Nat := (c.state, c.parents, c.metadata)
def Header.fromFields (fields : Cid × List Cid × Nat) : Header :=
  ⟨fields.1, fields.2.1, fields.2.2⟩

theorem header_roundtrip (c : Header) : Header.fromFields c.fields = c := by cases c; rfl

theorem root_has_no_parents (state metadata : Cid) : (Header.mk state [] metadata).fields.2.1 = [] := rfl

theorem distinct_parent_order (state a b metadata : Cid) (h : a ≠ b) :
    (Header.mk state [a, b] metadata).fields ≠ (Header.mk state [b, a] metadata).fields := by
  simp [Header.fields, h]

def Unique (s : State) : Prop := ∀ a, (s.members a).Nodup

theorem number_has_one_identity (s : State) (a : Owner) (n : Slot) (i j : ScopedObjectIndex.Id)
    (left : identify s a n = some i) (right : identify s a n = some j) : i = j :=
  Option.some.inj (left.symm.trans right)

theorem identity_has_one_number (s : State) (a : Owner) (n m : Slot) (id : ScopedObjectIndex.Id)
    (unique : Unique s) (first : identify s a n = some id) (second : identify s a m = some id) :
    n.number = m.number := by
  have bound : n.offset < (s.members a).length := List.getElem?_eq_some_iff.mp first |>.choose
  have equal := (unique a).eq_of_getElem?_eq bound (first.trans second.symm)
  simp [Slot.number, equal]

theorem attach_unique {s next : State} {a : Owner} {id : ScopedObjectIndex.Id} {n : Slot}
    (valid : Unique s) (made : attach s a id = some (next, n)) : Unique next :=
  attach_preserves_nodup made valid

theorem replay_keeps_identity {s next : State} {a : Owner} {id : ScopedObjectIndex.Id} {n : Slot}
    (made : attach s a id = some (next, n)) : identify next a n = some id :=
  attach_identifies made

structure Request where
  expected : Nat
  root : Cid
  slot : Slot
  deriving DecidableEq

inductive Outcome where
  | applied (generation : Nat) (root : Cid) (slot : Slot)
  | conflict (observed : Nat)
  deriving DecidableEq

structure Head where
  generation : Nat
  root : Cid
  receipts : Nat → Option (Request × Outcome)

def submit (h : Head) (rid : Nat) (r : Request) : Head × Option Outcome :=
  match h.receipts rid with
  | some (prior, result) => (h, if prior = r then some result else none)
  | none =>
    let cell := (RefLaws.Action.setRoot r.root).apply ⟨some h.root, h.generation⟩
    let next := if r.expected = h.generation then
                  {h with generation := cell.generation, root := cell.root.getD h.root} else h
    let result := if r.expected = h.generation then .applied next.generation r.root r.slot
                  else .conflict h.generation
    ({next with receipts := fun k => if k = rid then some (r, result) else h.receipts k},
      some result)

def exposed (delivered : Bool) (result : Option Outcome) : Option (Cid × Slot) :=
  match delivered, result with
  | true, some (.applied _ root slot) => some (root, slot)
  | _, _ => none

theorem no_number_without_ack (result : Option Outcome) : exposed false result = none := rfl

theorem generation_fences_new_request (h : Head) (rid : Nat) (r : Request)
    (fresh : h.receipts rid = none) (stale : r.expected ≠ h.generation) :
    (submit h rid r).1.root = h.root ∧ (submit h rid r).1.generation = h.generation ∧
    exposed true (submit h rid r).2 = none := by simp [submit, fresh, stale, exposed]

theorem retry_same_receipt (h : Head) (rid : Nat) (r : Request) (result : Outcome)
    (recorded : h.receipts rid = some (r, result)) :
    submit h rid r = (h, some result) := by simp [submit, recorded]

/-- If the candidate is an attachment on the current valid head, advancing
the ref preserves uniqueness. `lookup` is the immutable root-to-state map. -/
theorem publish_keeps_unique (lookup : Cid → State) (h : Head) (rid : Nat) (r : Request)
    (a : Owner) (id : ScopedObjectIndex.Id) (valid : Unique (lookup h.root))
    (candidate : r.expected = h.generation →
      attach (lookup h.root) a id = some (lookup r.root, r.slot)) :
    Unique (lookup (submit h rid r).1.root) := by
  unfold submit
  cases h.receipts rid with
  | some pair => obtain ⟨_, _⟩ := pair; exact valid
  | none =>
    by_cases ready : r.expected = h.generation
    · simpa [ready, RefLaws.Action.apply] using attach_unique valid (candidate ready)
    · simpa [ready] using valid

private def num (value : Option (Cid × Slot)) : ModelCheck.Json :=
  (value.map fun (_, n) => ModelCheck.Json.num n.number).getD .null

def document (_ : Nat) : ModelCheck.Json := _root_.Id.run do
  let s := put (put empty 1 101) 2 102
  let h : Head := ⟨2, 20, fun _ => none⟩
  let some (winner, first) := attach s 11 1 | return .null
  let some (_, collision) := attach s 11 2 | return .null
  let some (merged, second) := attach winner 11 2 | return .null
  let left : Request := ⟨2, 21, first⟩
  let right : Request := ⟨2, 22, collision⟩
  let (h1, applied) := submit h 1 left
  let (h2, conflict) := submit h1 2 right
  let (h3, replay) := submit h2 3 ⟨h2.generation, 23, second⟩
  let (sameHead, retry) := submit h3 1 left
  return .obj [
    ("parent_order", .arr [ .num h1.root, .num right.root ]),
    ("detached", .arr [ .num first.number, .num collision.number ]),
    ("lost_ack", num (exposed false applied)),
    ("winner", num (exposed true applied)),
    ("conflict", num (exposed true conflict)),
    ("replayed", num (exposed true replay)),
    ("retry", num (exposed true retry)),
    ("generation", .num sameHead.generation),
    ("identities", .arr ([identify merged 11 first, identify merged 11 second].map
      fun item => (item.map ModelCheck.Json.num).getD .null))]

end ArenaPublication
