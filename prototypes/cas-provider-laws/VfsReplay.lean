import DualCursor
import SnapshotOverlay
import MountedFork
import ModelCheck

/-! # Caller delivery is separate from both commits

A lost/reordered reply at the application boundary is not a lost journal
acknowledgement. Use DualCursor for the latter and queue the caller replies
separately. One hosted workspace and epoch, live replay records.
-/
namespace VfsReplay
open CasDualCursor

/-- A replacement sees one locked hosted head. `ready` means the scoped,
verified closure can produce an ordinary replicated receipt in that transaction. -/
inductive PendingCut where | absent | incomplete | ready

inductive Disposition where | unchanged | abandoned | finalized
  deriving DecidableEq

/-- Compare the caller's fence and cursor before deciding the fate of a cut.
The modeled authority returns the result only after it has recorded the commit. -/
def replaceWriter (fence cursor expectedFence expectedCursor : Nat) (pending : PendingCut)
    (witnessed : Bool) : Option (Nat × Nat × Disposition) :=
  if fence = expectedFence ∧ cursor = expectedCursor ∧ witnessed then
    some <| match pending with
    | .absent => (fence + 1, cursor, .unchanged)
    | .incomplete => (fence + 1, cursor, .abandoned)
    | .ready => (fence + 1, cursor + 1, .finalized)
  else none

theorem replacement_refuses_old_fence (f v retryCursor : Nat) (p : PendingCut) (ack : Bool) :
    replaceWriter (f+1) v f retryCursor p ack = none := by simp [replaceWriter]

theorem witnessed_replacement (f v : Nat) :
    replaceWriter f v f v .ready true = some (f+1, v+1, .finalized) ∧
    replaceWriter f v f v .incomplete true = some (f+1, v, .abandoned) := by
  simp [replaceWriter]

/-- Two private journals can propose different nonces. Both route to the same
hosted cell; neither a lost reply nor a new proposal changes its child. -/
theorem fresh_host_replay (p a b : MountedFork.WorkspaceId) (i : MountedFork.Input)
    (ha : a ≠ 0) (hp : a ≠ p) :
    (MountedFork.step p (MountedFork.run p .vacant
      [.request i a, .ensureChild, .saveOutcome, .crash]) (.request i b)).2 = .child a := by
  have h : ¬ (a = 0 ∨ a = p) := fun x => x.elim ha hp
  simp only [MountedFork.run, List.foldl, MountedFork.step, ite_eq_right h, ite_true]
  simp

/-- A mount has a fixed acquisition epoch. Once it sees a different head,
its local mutation gate stays closed, even across a delayed matching read. -/
def writable (live : Bool) (held observed : Nat) : Bool := live && held == observed

theorem observed_takeover_fences (held later : Nat) :
    writable (writable true held (held+1)) held later = false := by simp [writable]

/-- A retiring journal records the close request and its final revision in the
same durable transaction that advances its fence. Reopen cannot admit edits. -/
structure JournalCutoff where
  request : Nat
  fence : Nat
  revision : Nat
  deriving DecidableEq

def replayCutoff (record : Option JournalCutoff) (request : Nat) (synced : Bool) :
    Option JournalCutoff :=
  record.filter fun cut => synced && request == cut.request

theorem precommit_crash_yields_no_cutoff (r : Nat) (synced : Bool) :
    replayCutoff none r synced = none := rfl

theorem wrong_close_cannot_replay (c : JournalCutoff) (r : Nat) (h : r ≠ c.request) :
    replayCutoff (some c) r true = none := by simp [replayCutoff, h]

theorem lost_reply_replays_exact_cutoff (c : JournalCutoff) :
    replayCutoff (some c) c.request true = some c := by simp [replayCutoff]

theorem retired_fence_cannot_edit (c : JournalCutoff) :
    writable true c.fence (c.fence + 1) = false := by simp [writable]

/-- Under the child row lock, an existing intent can only retrieve the exact
generation it acquired. A fresh intent compares the observed head before bumping. -/
def bindIntent (head expected : Nat) (prior : Option Nat) (sameTimeline := true) : Option Nat :=
  match prior with
  | some f => if f = head ∧ sameTimeline then some f else none
  | none => if expected = head then some (head+1) else none

theorem lost_bind_reply (f : Nat) :
    bindIntent f f none = some (f+1) ∧ bindIntent (f+1) f (some (f+1)) = some (f+1) := by
  simp [bindIntent]

theorem retired_intent_cannot_reacquire (held head expected : Nat) (h : held ≠ head) :
    bindIntent head expected (some held) = none := by simp [bindIntent,h]

theorem promotion_retires_intent (held expected : Nat) :
    bindIntent held expected (some held) false = none := by simp [bindIntent]

/-- One live authorized reservation fixes both the child and the parent-scoped
cut key. Model the two *separate* durable writes: witnessing a receipt does
not install a child. Trees are abstract CIDs. A journal row, when present,
must agree with the receipt; a fresh checkpoint need not contain the row. -/
structure ForkEffect where
  receipt : Option Nat := none
  child : Option (MountedFork.WorkspaceId × Nat) := none
  installs : Nat := 0
  deriving DecidableEq

def commitCut (s : ForkEffect) (tree : Nat) : ForkEffect :=
  {s with receipt := s.receipt.orElse (fun _ => some tree)}

def placeCut (child : MountedFork.WorkspaceId) (journal : Option Nat) (s : ForkEffect) : ForkEffect :=
  match s.child, s.receipt with
  | none, some tree => if journal.isNone || journal == some tree then
      {s with child := some (child, tree), installs := s.installs + 1} else s
  | _, _ => s

/-- Losing the commit reply and the entire local journal still installs the
reserved child from the exact durable cut, once across any further retries. -/
theorem durable_cut_missing_journal (child : MountedFork.WorkspaceId) (tree : Nat)
    (later : List (Option Nat)) :
    let installed := placeCut child none (commitCut {} tree)
    installed = ⟨some tree, some (child, tree), 1⟩ ∧
      later.foldl (fun s row => placeCut child row s) installed = installed := by
  constructor
  · rfl
  · induction later with
    | nil => rfl
    | cons row rows ih => exact ih

theorem journal_alone_cannot_install (child : MountedFork.WorkspaceId) (row : Option Nat) :
    placeCut child row {} = {} := rfl

def forkFenceVectors (_ : Nat) : ModelCheck.Json := Id.run do
  let i : MountedFork.Input := ⟨.tree 0, 1⟩
  let s := MountedFork.run 1 .vacant [.request i 41, .ensureChild, .saveOutcome, .crash]
  let same := (MountedFork.step 1 s (.request i 99)).2 == .child 41
  let mut live := true
  let mut writes := #[]
  for epoch in [1, 2, 1] do
    live := writable live 1 epoch
    writes := writes.push (.obj [("observed", .num epoch), ("write", .bool live)])
  let acquired := bindIntent 1 1 none
  let replayed := acquired.bind fun epoch => bindIntent epoch epoch acquired
  let cut := commitCut {} 2
  let placed := placeCut 41 none cut
  let retried := placeCut 41 none placed
  return .obj [("sameChild", .bool same), ("oldWriter", .arr writes.toList),
    ("replayedFence", .num (replayed.getD 0)),
    ("missingJournal", .obj [("atLoss", .num cut.installs), ("afterRetry", .num retried.installs),
      ("originVersion", .num ((retried.child.map Prod.snd).getD 0))])]

structure Wire where
  journal : State := init
  queued : List Receipt := []
  received : List Receipt := []

inductive Event where | op (operation : Op) | drop (index : Nat) | deliver (index : Nat)

def step (w : Wire) : Event → Wire
  | .op op =>
    let (j,out) := CasDualCursor.step hostedOnly w.journal op
    let q := match out with
      | .acknowledged r | .replayed r => w.queued ++ [r]
      | _ => w.queued
    {w with journal := j, queued := q}
  | .drop n => {w with queued := w.queued.eraseIdx n}
  | .deliver n => match w.queued[n]? with
    | some r => {w with queued := w.queued.eraseIdx n, received := w.received ++ [r]}
    | none => w

def run (events : List Event) (w : Wire := {}) := events.foldl step w

/-- One fresh finalization inserts one result and increments the hosted
generation. All replay paths preserve it, including delayed caller delivery. -/
def Counts (s : State) : Prop := s.hostedCursor.generation = s.hostedResults.length ∧
  (s.hostedResults.map Prod.fst).Nodup

private theorem absent (xs : List (Nat × Receipt)) (req : Nat)
    (h : CasSnapshot.lookup xs req = none) : req ∉ xs.map Prod.fst := by
  induction xs with
  | nil => simp
  | cons kv xs ih =>
    by_cases eq : req = kv.1 <;> simp_all [CasSnapshot.lookup]

theorem counts_step (s : State) (op : Op) (h : Counts s) :
    Counts (CasDualCursor.step hostedOnly s op).1 := by
  cases op with
  | write | crash => exact h
  | freeze req mode =>
    simp only [CasDualCursor.step, freeze]; split
    · exact h
    · split <;> repeat' first | split | exact h
      cases mode <;> exact h
  | ack req =>
    simp only [CasDualCursor.step, acknowledge]; repeat' first | split | exact h
  | finalize req | retry req =>
    simp only [CasDualCursor.step, finalize]; repeat' first | split | exact h
    rename_i cut _ _ same
    simp only [Counts, Cut.next, List.length_cons, List.map_cons, List.nodup_cons] at *
    exact ⟨by simp_all, absent _ req (by assumption), h.2⟩

theorem wire_counts (w : Wire) (e : Event) (h : Counts w.journal) : Counts (step w e).journal := by
  cases e with
  | op o => exact counts_step _ _ h
  | drop => exact h
  | deliver n => simp only [step]; split <;> exact h

theorem exactly_once (events : List Event) : Counts (run events).journal := by
  suffices ∀ w : Wire, Counts w.journal → Counts (run events w).journal from this {} ⟨rfl, .nil⟩
  induction events with
  | nil => exact fun _ h => h
  | cons e es ih => exact fun w h => ih _ (wire_counts w e h)

/-- Resending a previously committed cut through the caller interface queues
the original receipt and makes no journal or authority update. -/
theorem retry_queues_original (w : Wire) (req : Nat) (r : Receipt)
    (h : CasSnapshot.lookup w.journal.hostedResults req = some r) :
    step w (.op (.retry req)) = {w with queued := w.queued ++ [r]} := by
  simp [step,CasDualCursor.retry_recorded _ _ _ _ h]

end VfsReplay

namespace VfsRestore
open FsDelta CasSnapshot
variable {P E : Type} [DecidableEq E]

/-- A decoded delta object names its basis and result as well as its edits. -/
structure Object (P E : Type) where
  basis : Nat
  result : Nat
  edits : Writes P E

/-- Resolve the receipt's labelled basis and delta CIDs independently. Only
return a replay whose computed tree hashes to the receipt's full root. -/
def restore (tree : Nat → Option (PathView P E)) (delta : Nat → Option (Object P E))
    (name : PathView P E → Nat) (full basis patch : Nat) : Option (PathView P E) := do
  let b ← tree basis
  let d ← delta patch
  let out := materialize b d.edits
  if d.basis = basis ∧ d.result = full ∧ name out = full then some out else none

/-- With verified retained blocks, the two CID pairs independently recover
the same full tree, including all fields of the profile's entry type. -/
theorem restore_both (view : Nat → PathView P E) (r : CasSnapshot.Receipt) (oc pc : Nat)
    (blocks : Nat → Option (Object P E)) (trees : Nat → Option (PathView P E)) (name : PathView P E → Nat)
    (full : trees r.cut.tree = some (view r.cut.tree)) (hn : name (view r.cut.tree) = r.cut.tree)
    (o : trees r.cut.origin = some (view r.cut.origin)) (p : trees r.cut.previous = some (view r.cut.previous))
    (od : blocks oc = some ⟨r.cut.origin,r.cut.tree,originOverlay view r⟩)
    (pd : blocks pc = some ⟨r.cut.previous,r.cut.tree,previousOverlay view r⟩) :
    restore trees blocks name r.cut.tree r.cut.origin oc = trees r.cut.tree ∧
    restore trees blocks name r.cut.tree r.cut.previous pc = trees r.cut.tree := by
  obtain ⟨ho,hp⟩ := receipt_overlays_replay view r
  simp [restore,full,hn,o,p,od,pd,ho,hp]

end VfsRestore
