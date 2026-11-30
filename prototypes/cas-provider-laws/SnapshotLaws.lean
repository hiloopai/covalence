/-!
# Snapshot cuts, receipts and the previous-snapshot cursor

One private workspace takes snapshots. Each snapshot freezes the workspace at
a *cut*, finalizes that cut at an *authority*, and gets back a *receipt*. The
authority keeps the workspace's previous-snapshot *cursor* and a *replay
table* keyed by request ID. This file models writes, the cut, finalization,
lost acknowledgements, retries, daemon restarts, host loss and an authority
rollback as explicit transitions of one deterministic state machine, and
proves the laws that the storage and filesystem packages rely on:

* a receipt identifies exactly one cut, and a cut has at most one receipt;
* the cursor version never goes backwards within an authority epoch;
* a request advances the cursor at most once, however often it is retried;
* every successful answer to a request carries the same receipt, and a retry
  after a lost acknowledgement gets that receipt back even if later snapshots
  exist;
* the `PREVIOUS` basis of a receipt is the tree of the snapshot committed just
  before it, or the workspace origin.

The same machine describes both authorities in the design. For a local
snapshot the authority is the workspace's own SQLite transaction (local
receipt, idempotency result and previous root/version in one transaction) and
the rollback transition never fires. For a hosted snapshot it is the
transaction that records the receipt, replay result and new cursor after
checking the expected cursor version.

`step` takes a `Config`. `Config.reference` is the protocol as designed; every
other configuration switches off one safeguard and is used only to generate
counterexample traces. All theorems are about `Config.reference`.

Trees, request IDs and option hashes are opaque numbers. Outside this model:
the content of trees and deltas (see `FsDeltaLaws` and `TreeLaws`), upload and
sealing of object closures, leases and retention, several workspaces or
competing writers on one cursor, and real concurrency inside one transition.
`resync` is one admissible way for a workspace to continue after an authority
rollback; the design leaves that recovery open.
-/

namespace CasSnapshot

/-! ## Data -/

/-- First value bound to a key in an association list (newest binding first). -/
def lookup {K V : Type} [DecidableEq K] : List (K × V) → K → Option V
  | [], _ => none
  | (k, v) :: rest, q => if q = k then some v else lookup rest q

/-- The frozen workspace state that one snapshot request captures.

`request` and `options` come from the caller. Everything else is recorded by
the workspace when it takes the cut and never changes afterwards. -/
structure Cut where
  /-- Caller's request ID. -/
  request : Nat
  /-- Hash of the caller's options (basis selection, durability policy). -/
  options : Nat
  /-- Authority epoch the request addresses. -/
  epoch : Nat
  /-- Position of this cut among the workspace's cuts. -/
  cutSeq : Nat
  /-- Workspace revision at the barrier: the edits this snapshot captures. -/
  revision : Nat
  /-- The complete tree at the barrier. -/
  tree : Nat
  /-- The tree first mounted in this workspace (`ORIGIN` basis). -/
  origin : Nat
  /-- The workspace's previous snapshot tree at the cut (`PREVIOUS` basis). -/
  previous : Nat
  /-- Cursor version the workspace expects the authority to hold. -/
  previousVersion : Nat
deriving DecidableEq, Repr, Hashable

/-- Last durable local transition of an unfinished cut. -/
inductive Stage where
  /-- Cut captured locally with its basis and successor layer. -/
  | captured
  /-- Immutable payloads uploaded. -/
  | uploaded
  /-- Seal issued for the closure. -/
  | sealed
deriving DecidableEq, Repr, Hashable

/-- What the authority records and returns for a finalized cut. -/
structure Receipt where
  /-- The cut this receipt finalizes: tree, both bases, revision, sequence. -/
  cut : Cut
  /-- Cursor version installed by this receipt. -/
  cursor : Nat
  /-- Commit-time data (retention claim, durability receipt). A second
  execution of the same request would produce a different stamp. -/
  stamp : Nat
deriving DecidableEq, Repr, Hashable

/-- One replay-table entry. -/
inductive Entry where
  /-- The complete request and its recorded result. -/
  | recorded (cut : Cut) (receipt : Receipt)
  /-- Tombstone left when the record expires inside the retry horizon. -/
  | expired
deriving DecidableEq, Repr, Hashable

/-- The authority's durable state for this workspace. -/
structure Hosted where
  /-- Authority epoch. It changes only when acknowledged history is rolled back. -/
  epoch : Nat
  /-- Version of the previous-snapshot cursor within the epoch. -/
  cursor : Nat
  /-- Tree of the last committed snapshot, or the origin. -/
  root : Nat
  /-- Replay table, keyed by (epoch the request addresses, request ID). -/
  replay : List ((Nat × Nat) × Entry)
  /-- Durable receipts of this history, newest first. -/
  receipts : List Receipt
  /-- Whether the workspace's principal is currently authorized. -/
  authorized : Bool
deriving DecidableEq, Repr, Hashable

/-- Whole-system state: the workspace, the authority, and bookkeeping. -/
structure State where
  /-- False once the writer host is lost. -/
  alive : Bool
  /-- The tree first mounted in this workspace. -/
  origin : Nat
  /-- Live tree. -/
  tree : Nat
  /-- Workspace revision: the number of edits applied in this history. -/
  revision : Nat
  /-- Tree that survives a power cycle. -/
  durableTree : Nat
  /-- Revision that survives a power cycle. -/
  durableRevision : Nat
  /-- Sequence number of the next cut. -/
  nextCut : Nat
  /-- Authority epoch the workspace believes is current. -/
  localEpoch : Nat
  /-- The workspace's view of the previous snapshot tree. -/
  previous : Nat
  /-- The workspace's view of the cursor version. -/
  previousVersion : Nat
  /-- The single unfinished finalization, if any. -/
  pending : Option (Cut × Stage)
  /-- Every cut this workspace has taken, newest first (the durable cut table). -/
  cuts : List Cut
  /-- Receipts the workspace has learned, by request ID. -/
  results : List (Nat × Receipt)
  /-- The authority. -/
  hosted : Hosted
  /-- Recovery points of the authority, oldest first. -/
  backups : List Hosted
  /-- Epoch source that survives a restore: greater than every epoch used. -/
  nextEpoch : Nat
  /-- Authority clock, used only to stamp receipts. -/
  clock : Nat
  /-- Cuts whose finalization request has left the workspace, oldest first. -/
  sent : List Cut
  /-- Every receipt any authority history has ever committed, newest first. -/
  committed : List Receipt
deriving DecidableEq, Repr, Hashable

/-- A fresh workspace on origin tree `0`, with an empty authority at epoch `0`. -/
def init : State where
  alive := true
  origin := 0
  tree := 0
  revision := 0
  durableTree := 0
  durableRevision := 0
  nextCut := 0
  localEpoch := 0
  previous := 0
  previousVersion := 0
  pending := none
  cuts := []
  results := []
  hosted := { epoch := 0, cursor := 0, root := 0, replay := [], receipts := [], authorized := true }
  backups := []
  nextEpoch := 1
  clock := 0
  sent := []
  committed := []

/-- How a rollback chooses the epoch of the restored authority. -/
inductive EpochPolicy where
  /-- Take an epoch never used before, from a source that survives the restore. -/
  | fresh
  /-- Add one to the epoch stored in the recovery point. -/
  | backupPlusOne
  /-- Keep the epoch stored in the recovery point. -/
  | keep
deriving DecidableEq, Repr, Hashable

/-- The safeguards of the protocol. Each field defaults to the designed behaviour. -/
structure Config where
  /-- Check current authorization before anything else, including replay. -/
  checkAuthorization : Bool := true
  /-- Consult the replay table. -/
  replayLookup : Bool := true
  /-- Consult the replay table before the epoch and cursor preconditions. -/
  replayFirst : Bool := true
  /-- A request ID is bound to the complete request, not only to the ID. -/
  bindRequest : Bool := true
  /-- A request must address the authority's current epoch. -/
  checkEpoch : Bool := true
  /-- The expected cursor version must equal the authority's cursor. -/
  checkCursor : Bool := true
  /-- A repeated request ID resumes its recorded cut instead of taking a new one. -/
  resumeCut : Bool := true
  /-- A repeated request ID with different options fails at the workspace. -/
  checkOptions : Bool := true
  /-- At most one unfinished finalization per workspace. -/
  singleFinalization : Bool := true
  /-- Taking a cut makes everything through the barrier durable. -/
  syncAtCut : Bool := true
  /-- Epoch chosen by a rollback. -/
  rollbackEpoch : EpochPolicy := .fresh
deriving DecidableEq, Repr, Hashable

/-- The protocol as designed: every safeguard on. -/
def Config.reference : Config := {}

/-- The reference configuration checks authorization. -/
@[simp] theorem Config.reference_checkAuthorization : Config.reference.checkAuthorization = true := rfl
/-- The reference configuration consults the replay table. -/
@[simp] theorem Config.reference_replayLookup : Config.reference.replayLookup = true := rfl
/-- The reference configuration consults the replay table first. -/
@[simp] theorem Config.reference_replayFirst : Config.reference.replayFirst = true := rfl
/-- The reference configuration binds a request ID to the complete request. -/
@[simp] theorem Config.reference_bindRequest : Config.reference.bindRequest = true := rfl
/-- The reference configuration checks the epoch. -/
@[simp] theorem Config.reference_checkEpoch : Config.reference.checkEpoch = true := rfl
/-- The reference configuration checks the cursor version. -/
@[simp] theorem Config.reference_checkCursor : Config.reference.checkCursor = true := rfl
/-- The reference configuration resumes the recorded cut of a repeated request. -/
@[simp] theorem Config.reference_resumeCut : Config.reference.resumeCut = true := rfl
/-- The reference configuration checks the options of a repeated request. -/
@[simp] theorem Config.reference_checkOptions : Config.reference.checkOptions = true := rfl
/-- The reference configuration permits one unfinished finalization. -/
@[simp] theorem Config.reference_singleFinalization : Config.reference.singleFinalization = true := rfl
/-- The reference configuration makes a cut durable. -/
@[simp] theorem Config.reference_syncAtCut : Config.reference.syncAtCut = true := rfl
/-- The reference configuration takes a fresh epoch on rollback. -/
@[simp] theorem Config.reference_rollbackEpoch : Config.reference.rollbackEpoch = .fresh := rfl

/-- One transition of the system. -/
inductive Label where
  /-- An edit completes: the live tree becomes `tree`. -/
  | write (tree : Nat)
  /-- `fsync`: the live tree and revision become durable on this node. -/
  | sync
  /-- The caller issues, or repeats, a snapshot request. -/
  | snapshot (request options : Nat)
  /-- Payloads of the unfinished cut are uploaded. -/
  | upload
  /-- A seal is issued for the unfinished cut. -/
  | issueSeal
  /-- The seal's claim expires and must be reacquired under the same cut. -/
  | expireSeal
  /-- The workspace sends the unfinished cut for finalization. With
  `deliver = false` the authority's answer is lost. -/
  | commit (deliver : Bool)
  /-- The `i`-th finalization request ever sent reaches the authority again. -/
  | resend (i : Nat)
  /-- The request ID of the `i`-th finalization request ever sent reaches the
  authority again with different options, after the authority has recorded it. -/
  | reuse (i : Nat) (options : Nat)
  /-- Someone looks up the recorded outcome of a request. -/
  | query (epoch request : Nat)
  /-- The daemon restarts or the node power-cycles: unsynced edits are lost. -/
  | crash
  /-- The writer host and all its local state are lost. -/
  | loseHost
  /-- After an authority rollback the workspace abandons its unfinished cut and
  continues from the authority's cursor. -/
  | resync
  /-- The principal's authorization is revoked. -/
  | revoke
  /-- The principal's authorization is granted again. -/
  | grant
  /-- A replay record becomes an expired-key tombstone. -/
  | expire (epoch request : Nat)
  /-- A replay entry is dropped after the retry horizon. -/
  | forget (epoch request : Nat)
  /-- The authority is saved as a recovery point. -/
  | checkpoint
  /-- The authority is restored from recovery point `i` under a new epoch. -/
  | rollback (i : Nat)
deriving DecidableEq, Repr, Hashable

/-- What a transition answers. -/
inductive Outcome where
  /-- The label does not apply in this state. Nothing changed. -/
  | disabled
  /-- The transition happened and has no answer. -/
  | done
  /-- The request has an unfinished cut with this sequence number. -/
  | ticket (cutSeq : Nat)
  /-- The request is finalized with this receipt. -/
  | ok (receipt : Receipt)
  /-- Another finalization is unfinished. -/
  | busy
  /-- The request ID was already used for a different request. -/
  | keyReuse
  /-- The request's cut was abandoned; it is never taken again. -/
  | abandoned
  /-- The principal is not authorized. -/
  | denied
  /-- The replay record expired. -/
  | expired
  /-- The request addresses an epoch that is not current. -/
  | staleEpoch
  /-- The expected cursor version does not match; `observed` is the current one. -/
  | conflict (observed : Nat)
  /-- No outcome is recorded for the request. -/
  | unfinished
deriving DecidableEq, Repr, Hashable

/-! ## Transitions -/

/-- The cut recorded for a request ID, if any. -/
def findCut (cuts : List Cut) (request : Nat) : Option Cut :=
  cuts.find? (fun c => c.request = request)

/-- Freeze the workspace for a new request and make it the unfinished cut. -/
def takeCut (cfg : Config) (s : State) (request options : Nat) : State × Outcome :=
  let c : Cut :=
    { request, options, epoch := s.localEpoch, cutSeq := s.nextCut, revision := s.revision,
      tree := s.tree, origin := s.origin, previous := s.previous,
      previousVersion := s.previousVersion }
  ({ s with
      nextCut := s.nextCut + 1
      pending := some (c, .captured)
      cuts := c :: s.cuts
      durableTree := if cfg.syncAtCut then s.tree else s.durableTree
      durableRevision := if cfg.syncAtCut then s.revision else s.durableRevision },
    .ticket c.cutSeq)

/-- Replay phase of finalization: the recorded answer for this request, if any. -/
def replayPhase (cfg : Config) (h : Hosted) (c : Cut) : Option Outcome :=
  if cfg.replayLookup then
    match lookup h.replay (c.epoch, c.request) with
    | some (.recorded c' r) => if cfg.bindRequest && c' != c then some .keyReuse else some (.ok r)
    | some .expired => some .expired
    | none => none
  else none

/-- Precondition phase of finalization: the refusal for this request, if any. -/
def precondition (cfg : Config) (h : Hosted) (c : Cut) : Option Outcome :=
  if cfg.checkEpoch && c.epoch != h.epoch then some .staleEpoch
  else if cfg.checkCursor && c.previousVersion != h.cursor then some (.conflict h.cursor)
  else none

/-- Commit a cut: one transaction stores the receipt, the replay record and the
new cursor. -/
def install (s : State) (c : Cut) : State × Outcome :=
  let r : Receipt := { cut := c, cursor := s.hosted.cursor + 1, stamp := s.clock }
  ({ s with
      hosted :=
        { s.hosted with
          cursor := r.cursor
          root := c.tree
          replay := ((c.epoch, c.request), .recorded c r) :: s.hosted.replay
          receipts := r :: s.hosted.receipts }
      clock := s.clock + 1
      committed := r :: s.committed },
    .ok r)

/-- The authority's finalization transaction for one cut. -/
def finalize (cfg : Config) (s : State) (c : Cut) : State × Outcome :=
  if cfg.checkAuthorization && !s.hosted.authorized then (s, .denied)
  else
    let first := if cfg.replayFirst then replayPhase cfg s.hosted c else precondition cfg s.hosted c
    let second := if cfg.replayFirst then precondition cfg s.hosted c else replayPhase cfg s.hosted c
    match first with
    | some out => (s, out)
    | none =>
      match second with
      | some out => (s, out)
      | none => install s c

/-- The workspace learns the receipt of its unfinished cut. -/
def reconcile (s : State) (c : Cut) (r : Receipt) : State :=
  { s with
    pending := none
    results := (c.request, r) :: s.results
    previous := c.tree
    previousVersion := r.cursor }

/-- Record that the finalization request for `c` has left the workspace. -/
def markSent (s : State) (c : Cut) : State :=
  { s with sent := if c ∈ s.sent then s.sent else s.sent ++ [c] }

/-- Hand the authority's answer to the workspace, unless it was lost. Only a
receipt changes the workspace: every refusal leaves the cut retryable. -/
def deliverTo (s : State) (c : Cut) (deliver : Bool) (out : Outcome) : State :=
  match deliver, out with
  | true, .ok r => reconcile s c r
  | _, _ => s

/-- Send the unfinished cut `c` for finalization and deliver or lose the answer. -/
def commitStep (cfg : Config) (s : State) (c : Cut) (deliver : Bool) : State × Outcome :=
  let res := finalize cfg (markSent s c) c
  (deliverTo res.1 c deliver res.2, res.2)

/-- Epoch of the authority restored from recovery point `b`. -/
def restoredEpoch (cfg : Config) (s : State) (b : Hosted) : Nat :=
  match cfg.rollbackEpoch with
  | .fresh => s.nextEpoch
  | .backupPlusOne => b.epoch + 1
  | .keep => b.epoch

/-- The transition function: the next state and the answer. -/
def step (cfg : Config) (s : State) : Label → State × Outcome
  | .write t =>
    if s.alive then ({ s with tree := t, revision := s.revision + 1 }, .done) else (s, .disabled)
  | .sync =>
    if s.alive then ({ s with durableTree := s.tree, durableRevision := s.revision }, .done)
    else (s, .disabled)
  | .snapshot q o =>
    if !s.alive then (s, .disabled)
    else
      match findCut s.cuts q with
      | some c =>
        if cfg.resumeCut then
          if cfg.checkOptions && c.options != o then (s, .keyReuse)
          else
            match lookup s.results q with
            | some r => (s, .ok r)
            | none =>
              match s.pending with
              | some (c', _) => if c' = c then (s, .ticket c.cutSeq) else (s, .abandoned)
              | none => (s, .abandoned)
        else takeCut cfg s q o
      | none =>
        if cfg.singleFinalization && s.pending.isSome then (s, .busy) else takeCut cfg s q o
  | .upload =>
    match s.alive, s.pending with
    | true, some (c, .captured) => ({ s with pending := some (c, .uploaded) }, .done)
    | _, _ => (s, .disabled)
  | .issueSeal =>
    match s.alive, s.pending with
    | true, some (c, .uploaded) => ({ s with pending := some (c, .sealed) }, .done)
    | _, _ => (s, .disabled)
  | .expireSeal =>
    match s.alive, s.pending with
    | true, some (c, .sealed) => ({ s with pending := some (c, .uploaded) }, .done)
    | _, _ => (s, .disabled)
  | .commit deliver =>
    match s.alive, s.pending with
    | true, some (c, .sealed) => commitStep cfg s c deliver
    | _, _ => (s, .disabled)
  | .resend i =>
    match s.sent[i]? with
    | some c => finalize cfg s c
    | none => (s, .disabled)
  | .reuse i o =>
    match s.sent[i]? with
    | some c =>
      if c.options != o && (lookup s.hosted.replay (c.epoch, c.request)).isSome then
        finalize cfg s { c with options := o }
      else (s, .disabled)
    | none => (s, .disabled)
  | .query e q =>
    if cfg.checkAuthorization && !s.hosted.authorized then (s, .denied)
    else
      match lookup s.hosted.replay (e, q) with
      | some (.recorded _ r) => (s, .ok r)
      | some .expired => (s, .expired)
      | none => (s, .unfinished)
  | .crash =>
    if s.alive then ({ s with tree := s.durableTree, revision := s.durableRevision }, .done)
    else (s, .disabled)
  | .loseHost => if s.alive then ({ s with alive := false }, .done) else (s, .disabled)
  | .resync =>
    if s.alive && s.hosted.authorized && s.localEpoch != s.hosted.epoch then
      ({ s with
          localEpoch := s.hosted.epoch
          previous := s.hosted.root
          previousVersion := s.hosted.cursor
          pending := none },
        .done)
    else (s, .disabled)
  | .revoke =>
    if s.hosted.authorized then ({ s with hosted := { s.hosted with authorized := false } }, .done)
    else (s, .disabled)
  | .grant =>
    if s.hosted.authorized then (s, .disabled)
    else ({ s with hosted := { s.hosted with authorized := true } }, .done)
  | .expire e q =>
    match lookup s.hosted.replay (e, q) with
    | some (.recorded _ _) =>
      ({ s with hosted := { s.hosted with replay := ((e, q), .expired) :: s.hosted.replay } }, .done)
    | _ => (s, .disabled)
  | .forget e q =>
    match lookup s.hosted.replay (e, q) with
    | some _ =>
      ({ s with
          hosted := { s.hosted with replay := s.hosted.replay.filter (fun kv => kv.1 != (e, q)) } },
        .done)
    | none => (s, .disabled)
  | .checkpoint => ({ s with backups := s.backups ++ [s.hosted] }, .done)
  | .rollback i =>
    match s.backups[i]? with
    | some b =>
      ({ s with
          hosted := { b with epoch := restoredEpoch cfg s b }
          nextEpoch := s.nextEpoch + 1 },
        .done)
    | none => (s, .disabled)

/-- The state after a sequence of transitions. -/
def run (cfg : Config) (s : State) (ls : List Label) : State :=
  ls.foldl (fun s l => (step cfg s l).1) s

/-- States the reference protocol can reach from `init`. -/
def Reachable (s : State) : Prop := ∃ ls, run .reference init ls = s


/-! ## The reference protocol in flag-free form -/

/-- `finalize` for the reference configuration, written without flags. -/
def finalizeRef (s : State) (c : Cut) : State × Outcome :=
  if s.hosted.authorized = false then (s, .denied)
  else
    match lookup s.hosted.replay (c.epoch, c.request) with
    | some (.recorded c' r) => if c' = c then (s, .ok r) else (s, .keyReuse)
    | some .expired => (s, .expired)
    | none =>
      if c.epoch ≠ s.hosted.epoch then (s, .staleEpoch)
      else if c.previousVersion ≠ s.hosted.cursor then (s, .conflict s.hosted.cursor)
      else install s c

/-- The reference `finalize` is `finalizeRef`. -/
theorem finalize_reference (s : State) (c : Cut) : finalize .reference s c = finalizeRef s c := by
  unfold finalize finalizeRef replayPhase precondition Config.reference
  cases hauth : s.hosted.authorized <;> simp
  cases hl : lookup s.hosted.replay (c.epoch, c.request) with
  | none =>
    simp
    by_cases he : c.epoch = s.hosted.epoch <;> by_cases hc : c.previousVersion = s.hosted.cursor <;>
      simp [he, hc]
  | some e =>
    cases e with
    | expired => simp
    | recorded c' r => by_cases hcc : c' = c <;> simp [hcc]

/-- What a reference finalization can do: nothing, or install the cut under its guards. -/
theorem finalize_cases (s : State) (c : Cut) :
    (finalize .reference s c).1 = s ∨
      (finalize .reference s c = install s c ∧
        lookup s.hosted.replay (c.epoch, c.request) = none ∧
        c.epoch = s.hosted.epoch ∧ c.previousVersion = s.hosted.cursor ∧
        s.hosted.authorized = true) := by
  rw [finalize_reference]
  unfold finalizeRef
  cases hauth : s.hosted.authorized <;> simp
  cases hl : lookup s.hosted.replay (c.epoch, c.request) with
  | none =>
    simp
    by_cases he : c.epoch = s.hosted.epoch <;> by_cases hc : c.previousVersion = s.hosted.cursor <;>
      simp [he, hc]
  | some e =>
    cases e with
    | expired => simp
    | recorded c' r => by_cases hcc : c' = c <;> simp [hcc]

/-- A reference finalization answers `ok r` only by replaying the record of this
exact request or by installing the cut now. -/
theorem finalize_ok (s : State) (c : Cut) (r : Receipt)
    (h : (finalize .reference s c).2 = .ok r) :
    (lookup s.hosted.replay (c.epoch, c.request) = some (.recorded c r) ∧
        (finalize .reference s c).1 = s ∧ s.hosted.authorized = true) ∨
      (finalize .reference s c = install s c ∧
        r = { cut := c, cursor := s.hosted.cursor + 1, stamp := s.clock } ∧
        lookup s.hosted.replay (c.epoch, c.request) = none ∧
        c.epoch = s.hosted.epoch ∧ c.previousVersion = s.hosted.cursor ∧
        s.hosted.authorized = true) := by
  rw [finalize_reference] at h ⊢
  unfold finalizeRef at h ⊢
  cases hauth : s.hosted.authorized <;> simp [hauth] at h ⊢
  cases hl : lookup s.hosted.replay (c.epoch, c.request) with
  | none =>
    simp [hl] at h ⊢
    by_cases he : c.epoch = s.hosted.epoch <;> by_cases hc : c.previousVersion = s.hosted.cursor <;>
      simp [he, hc, install] at h ⊢
    exact h.symm
  | some e =>
    cases e with
    | expired => simp [hl] at h
    | recorded c' r' =>
      by_cases hcc : c' = c <;> simp [hl, hcc] at h ⊢
      exact h

/-! ## Small facts about lists -/

/-- A successful lookup returns a pair that is in the list. -/
theorem lookup_mem {K V : Type} [DecidableEq K] {l : List (K × V)} {k : K} {v : V}
    (h : lookup l k = some v) : (k, v) ∈ l := by
  induction l with
  | nil => simp [lookup] at h
  | cons hd tl ih =>
    obtain ⟨k', v'⟩ := hd
    by_cases e : k = k'
    · subst e
      simp [lookup] at h
      subst h
      exact List.mem_cons_self
    · simp [lookup, e] at h
      exact List.mem_cons_of_mem _ (ih h)

/-- No cut is recorded for a request ID that `findCut` does not find. -/
theorem findCut_none {cuts : List Cut} {q : Nat} (h : findCut cuts q = none) :
    ∀ c ∈ cuts, c.request ≠ q := by
  intro c hc e
  have := List.find?_eq_none.mp h c hc
  simp [e] at this

/-- The cut `findCut` returns is recorded and has the request ID asked for. -/
theorem findCut_some {cuts : List Cut} {q : Nat} {c : Cut} (h : findCut cuts q = some c) :
    c ∈ cuts ∧ c.request = q := by
  refine ⟨List.mem_of_find?_eq_some h, ?_⟩
  have := List.find?_some h
  simpa using this

/-- Two members with the same image under `f` are equal when the images have no duplicates. -/
theorem eq_of_nodup_map {α β : Type} {f : α → β} {l : List α} (h : (l.map f).Nodup) {a b : α}
    (ha : a ∈ l) (hb : b ∈ l) (e : f a = f b) : a = b := by
  induction l with
  | nil => cases ha
  | cons x xs ih =>
    rw [List.map_cons, List.nodup_cons] at h
    rcases List.mem_cons.mp ha with rfl | ha' <;> rcases List.mem_cons.mp hb with rfl | hb'
    · rfl
    · exact absurd (e ▸ List.mem_map_of_mem hb') h.1
    · exact absurd (e ▸ List.mem_map_of_mem ha') h.1
    · exact ih h.2 ha' hb'

/-! ## The invariant -/

/-- Facts that hold in every reachable state of the reference protocol. -/
structure Inv (s : State) : Prop where
  /-- Recorded cuts have sequence numbers below the next one. -/
  cutSeq_lt : ∀ c ∈ s.cuts, c.cutSeq < s.nextCut
  /-- A sequence number names one cut. -/
  cutSeq_unique : ∀ c₁ ∈ s.cuts, ∀ c₂ ∈ s.cuts, c₁.cutSeq = c₂.cutSeq → c₁ = c₂
  /-- A request ID names one cut. -/
  request_unique : ∀ c₁ ∈ s.cuts, ∀ c₂ ∈ s.cuts, c₁.request = c₂.request → c₁ = c₂
  /-- The unfinished cut is recorded. -/
  pending_mem : ∀ c st, s.pending = some (c, st) → c ∈ s.cuts
  /-- Every finalization request ever sent is for a recorded cut. -/
  sent_mem : ∀ c ∈ s.sent, c ∈ s.cuts
  /-- Every committed receipt finalizes a recorded cut. -/
  committed_cut : ∀ r ∈ s.committed, r.cut ∈ s.cuts
  /-- A receipt installs the cursor version after the one its cut expected. -/
  committed_cursor : ∀ r ∈ s.committed, r.cursor = r.cut.previousVersion + 1
  /-- No request ID was committed twice. -/
  committed_nodup : (s.committed.map (fun r => r.cut.request)).Nodup
  /-- A cut committed in the current epoch expected a cursor version that has passed. -/
  committed_past :
    ∀ r ∈ s.committed, r.cut.epoch = s.hosted.epoch → r.cut.previousVersion < s.hosted.cursor
  /-- The epoch source is ahead of the authority's epoch. -/
  epoch_fresh : s.hosted.epoch < s.nextEpoch
  /-- No cut addresses an epoch the workspace has not seen. -/
  cut_epoch : ∀ c ∈ s.cuts, c.epoch ≤ s.localEpoch
  /-- The workspace never believes in an epoch the authority has not reached. -/
  local_epoch : s.localEpoch ≤ s.hosted.epoch
  /-- Every replay record, in the authority and in every recovery point, holds a
  committed receipt for the request it is keyed by. -/
  replay_sound :
    ∀ h, h = s.hosted ∨ h ∈ s.backups → ∀ k c r, (k, Entry.recorded c r) ∈ h.replay →
      r ∈ s.committed ∧ r.cut = c ∧ k = (c.epoch, c.request)
  /-- Every receipt the workspace has learned is a committed receipt for that request. -/
  results_sound : ∀ q r, (q, r) ∈ s.results → r ∈ s.committed ∧ r.cut.request = q

/-- The initial state satisfies the invariant. -/
theorem inv_init : Inv init := by
  constructor <;> simp [init]

/-- A change that leaves cuts, commits and the authority alone preserves the invariant. -/
theorem inv_frame {s s' : State} (h : Inv s)
    (hcuts : s'.cuts = s.cuts) (hnext : s'.nextCut = s.nextCut) (hsent : s'.sent = s.sent)
    (hcomm : s'.committed = s.committed) (hhost : s'.hosted = s.hosted)
    (hback : s'.backups = s.backups) (hne : s'.nextEpoch = s.nextEpoch)
    (hle : s'.localEpoch = s.localEpoch) (hres : s'.results = s.results)
    (hpend : ∀ c st, s'.pending = some (c, st) → c ∈ s.cuts) : Inv s' := by
  constructor
  · simpa [hcuts, hnext] using h.cutSeq_lt
  · simpa [hcuts] using h.cutSeq_unique
  · simpa [hcuts] using h.request_unique
  · simpa [hcuts] using hpend
  · simpa [hcuts, hsent] using h.sent_mem
  · simpa [hcuts, hcomm] using h.committed_cut
  · simpa [hcomm] using h.committed_cursor
  · simpa [hcomm] using h.committed_nodup
  · simpa [hcomm, hhost] using h.committed_past
  · simpa [hhost, hne] using h.epoch_fresh
  · simpa [hcuts, hle] using h.cut_epoch
  · simpa [hle, hhost] using h.local_epoch
  · simpa [hhost, hback, hcomm] using h.replay_sound
  · simpa [hres, hcomm] using h.results_sound

/-- Taking a cut for a request ID with no recorded cut preserves the invariant. -/
theorem inv_takeCut {s : State} (h : Inv s) {q o : Nat} (hq : findCut s.cuts q = none) :
    Inv (takeCut .reference s q o).1 := by
  have hne := findCut_none hq
  constructor
  · intro c hc
    simp only [takeCut, List.mem_cons] at hc ⊢
    rcases hc with rfl | hc
    · simp
    · have := h.cutSeq_lt c hc
      omega
  · intro c₁ h₁ c₂ h₂ e
    simp only [takeCut, List.mem_cons] at h₁ h₂
    rcases h₁ with rfl | h₁ <;> rcases h₂ with rfl | h₂
    · rfl
    · have := h.cutSeq_lt c₂ h₂
      simp at e
      omega
    · have := h.cutSeq_lt c₁ h₁
      simp at e
      omega
    · exact h.cutSeq_unique c₁ h₁ c₂ h₂ e
  · intro c₁ h₁ c₂ h₂ e
    simp only [takeCut, List.mem_cons] at h₁ h₂
    rcases h₁ with rfl | h₁ <;> rcases h₂ with rfl | h₂
    · rfl
    · exact absurd e.symm (hne c₂ h₂)
    · exact absurd e (hne c₁ h₁)
    · exact h.request_unique c₁ h₁ c₂ h₂ e
  · intro c st hp
    simp only [takeCut, Option.some.injEq, Prod.mk.injEq] at hp
    simp [takeCut, hp.1.symm]
  · intro c hc
    simp only [takeCut] at hc ⊢
    exact List.mem_cons_of_mem _ (h.sent_mem c hc)
  · intro r hr
    simp only [takeCut] at hr ⊢
    exact List.mem_cons_of_mem _ (h.committed_cut r hr)
  · exact h.committed_cursor
  · exact h.committed_nodup
  · exact h.committed_past
  · exact h.epoch_fresh
  · intro c hc
    simp only [takeCut, List.mem_cons] at hc ⊢
    rcases hc with rfl | hc
    · simp
    · exact h.cut_epoch c hc
  · exact h.local_epoch
  · exact h.replay_sound
  · exact h.results_sound
/-- Committing a recorded cut under its epoch and cursor guards preserves the invariant. -/
theorem inv_install {s : State} (h : Inv s) {c : Cut} (hc : c ∈ s.cuts)
    (he : c.epoch = s.hosted.epoch) (hv : c.previousVersion = s.hosted.cursor) :
    Inv (install s c).1 := by
  constructor
  · exact h.cutSeq_lt
  · exact h.cutSeq_unique
  · exact h.request_unique
  · exact h.pending_mem
  · exact h.sent_mem
  · intro r hr
    simp only [install, List.mem_cons] at hr ⊢
    rcases hr with rfl | hr
    · exact hc
    · exact h.committed_cut r hr
  · intro r hr
    simp only [install, List.mem_cons] at hr ⊢
    rcases hr with rfl | hr
    · simp [hv]
    · exact h.committed_cursor r hr
  · show ((({ cut := c, cursor := s.hosted.cursor + 1, stamp := s.clock } : Receipt) ::
      s.committed).map (fun r => r.cut.request)).Nodup
    rw [List.map_cons, List.nodup_cons]
    refine ⟨?_, h.committed_nodup⟩
    intro hmem
    obtain ⟨r', hr', e⟩ := List.mem_map.mp hmem
    have hcut : r'.cut = c := h.request_unique _ (h.committed_cut r' hr') c hc e
    have := h.committed_past r' hr' (by rw [hcut]; exact he)
    rw [hcut] at this
    omega
  · intro r hr hre
    simp only [install, List.mem_cons] at hr hre ⊢
    rcases hr with rfl | hr
    · simp only
      omega
    · have := h.committed_past r hr hre
      omega
  · exact h.epoch_fresh
  · exact h.cut_epoch
  · exact h.local_epoch
  · intro h' hh k c' r' hmem
    simp only [install] at hh hmem ⊢
    rcases hh with rfl | hb
    · simp only [List.mem_cons] at hmem
      rcases hmem with heq | hmem
      · simp only [Prod.mk.injEq, Entry.recorded.injEq] at heq
        obtain ⟨rfl, rfl, rfl⟩ := heq
        simp
      · obtain ⟨a, b, d⟩ := h.replay_sound s.hosted (Or.inl rfl) k c' r' hmem
        exact ⟨List.mem_cons_of_mem _ a, b, d⟩
    · obtain ⟨a, b, d⟩ := h.replay_sound h' (Or.inr hb) k c' r' hmem
      exact ⟨List.mem_cons_of_mem _ a, b, d⟩
  · intro q r hr
    obtain ⟨a, b⟩ := h.results_sound q r hr
    exact ⟨List.mem_cons_of_mem _ a, b⟩

/-- Marking a recorded cut as sent preserves the invariant. -/
theorem inv_markSent {s : State} (h : Inv s) {c : Cut} (hc : c ∈ s.cuts) : Inv (markSent s c) := by
  constructor
  · exact h.cutSeq_lt
  · exact h.cutSeq_unique
  · exact h.request_unique
  · exact h.pending_mem
  · intro c' hc'
    simp only [markSent] at hc' ⊢
    split at hc'
    · exact h.sent_mem c' hc'
    · rcases List.mem_append.mp hc' with h₁ | h₁
      · exact h.sent_mem c' h₁
      · simp only [List.mem_singleton] at h₁
        exact h₁ ▸ hc
  · exact h.committed_cut
  · exact h.committed_cursor
  · exact h.committed_nodup
  · exact h.committed_past
  · exact h.epoch_fresh
  · exact h.cut_epoch
  · exact h.local_epoch
  · exact h.replay_sound
  · exact h.results_sound

/-- A receipt answered by a reference finalization is committed and finalizes the cut sent. -/
theorem finalize_ok_committed {s : State} (h : Inv s) {c : Cut} {r : Receipt}
    (hok : (finalize .reference s c).2 = .ok r) :
    r ∈ (finalize .reference s c).1.committed ∧ r.cut = c := by
  rcases finalize_ok s c r hok with ⟨hl, e, _⟩ | ⟨e, hr, _⟩
  · obtain ⟨a, b, _⟩ := h.replay_sound s.hosted (Or.inl rfl) _ c r (lookup_mem hl)
    rw [e]
    exact ⟨a, b⟩
  · rw [e, hr]
    simp [install]

/-- The workspace learning a committed receipt of its unfinished cut preserves the invariant. -/
theorem inv_reconcile {s : State} (h : Inv s) {c : Cut} {r : Receipt} (hr : r ∈ s.committed)
    (hcut : r.cut = c) : Inv (reconcile s c r) := by
  constructor
  · exact h.cutSeq_lt
  · exact h.cutSeq_unique
  · exact h.request_unique
  · intro c' st hp
    simp [reconcile] at hp
  · exact h.sent_mem
  · exact h.committed_cut
  · exact h.committed_cursor
  · exact h.committed_nodup
  · exact h.committed_past
  · exact h.epoch_fresh
  · exact h.cut_epoch
  · exact h.local_epoch
  · exact h.replay_sound
  · intro q r' hmem
    simp only [reconcile, List.mem_cons, Prod.mk.injEq] at hmem
    rcases hmem with ⟨rfl, rfl⟩ | hmem
    · exact ⟨hr, by rw [hcut]⟩
    · exact h.results_sound q r' hmem

/-- Replacing the replay table by one whose records were already present preserves the invariant. -/
theorem inv_replay {s : State} (h : Inv s) (replay : List ((Nat × Nat) × Entry))
    (hsub : ∀ k c r, (k, Entry.recorded c r) ∈ replay → (k, Entry.recorded c r) ∈ s.hosted.replay) :
    Inv { s with hosted := { s.hosted with replay := replay } } := by
  constructor
  · exact h.cutSeq_lt
  · exact h.cutSeq_unique
  · exact h.request_unique
  · exact h.pending_mem
  · exact h.sent_mem
  · exact h.committed_cut
  · exact h.committed_cursor
  · exact h.committed_nodup
  · exact h.committed_past
  · exact h.epoch_fresh
  · exact h.cut_epoch
  · exact h.local_epoch
  · intro h' hh k c r hmem
    rcases hh with rfl | hb
    · exact h.replay_sound s.hosted (Or.inl rfl) k c r (hsub k c r hmem)
    · exact h.replay_sound h' (Or.inr hb) k c r hmem
  · exact h.results_sound

/-- Changing the principal's authorization preserves the invariant. -/
theorem inv_authorized {s : State} (h : Inv s) (b : Bool) :
    Inv { s with hosted := { s.hosted with authorized := b } } := by
  constructor
  · exact h.cutSeq_lt
  · exact h.cutSeq_unique
  · exact h.request_unique
  · exact h.pending_mem
  · exact h.sent_mem
  · exact h.committed_cut
  · exact h.committed_cursor
  · exact h.committed_nodup
  · exact h.committed_past
  · exact h.epoch_fresh
  · exact h.cut_epoch
  · exact h.local_epoch
  · intro h' hh k c r hmem
    rcases hh with rfl | hb
    · exact h.replay_sound s.hosted (Or.inl rfl) k c r hmem
    · exact h.replay_sound h' (Or.inr hb) k c r hmem
  · exact h.results_sound

/-- Saving a recovery point preserves the invariant. -/
theorem inv_checkpoint {s : State} (h : Inv s) :
    Inv { s with backups := s.backups ++ [s.hosted] } := by
  constructor
  · exact h.cutSeq_lt
  · exact h.cutSeq_unique
  · exact h.request_unique
  · exact h.pending_mem
  · exact h.sent_mem
  · exact h.committed_cut
  · exact h.committed_cursor
  · exact h.committed_nodup
  · exact h.committed_past
  · exact h.epoch_fresh
  · exact h.cut_epoch
  · exact h.local_epoch
  · intro h' hh k c r hmem
    rcases hh with rfl | hb
    · exact h.replay_sound s.hosted (Or.inl rfl) k c r hmem
    · rcases List.mem_append.mp hb with hb | hb
      · exact h.replay_sound h' (Or.inr hb) k c r hmem
      · simp only [List.mem_singleton] at hb
        exact h.replay_sound s.hosted (Or.inl rfl) k c r (hb ▸ hmem)
  · exact h.results_sound

/-- Restoring a recovery point under a fresh epoch preserves the invariant. -/
theorem inv_rollback {s : State} (h : Inv s) {b : Hosted} (hb : b ∈ s.backups) :
    Inv { s with hosted := { b with epoch := s.nextEpoch }, nextEpoch := s.nextEpoch + 1 } := by
  have hfresh : ∀ c ∈ s.cuts, c.epoch < s.nextEpoch := fun c hc =>
    Nat.lt_of_le_of_lt (Nat.le_trans (h.cut_epoch c hc) h.local_epoch) h.epoch_fresh
  constructor
  · exact h.cutSeq_lt
  · exact h.cutSeq_unique
  · exact h.request_unique
  · exact h.pending_mem
  · exact h.sent_mem
  · exact h.committed_cut
  · exact h.committed_cursor
  · exact h.committed_nodup
  · intro r hr hre
    have := hfresh r.cut (h.committed_cut r hr)
    simp only at hre
    omega
  · show s.nextEpoch < s.nextEpoch + 1
    omega
  · exact h.cut_epoch
  · show s.localEpoch ≤ s.nextEpoch
    have := h.local_epoch
    have := h.epoch_fresh
    omega
  · intro h' hh k c r hmem
    rcases hh with rfl | hb'
    · exact h.replay_sound b (Or.inr hb) k c r hmem
    · exact h.replay_sound h' (Or.inr hb') k c r hmem
  · exact h.results_sound

/-- The workspace adopting the authority's epoch and cursor preserves the invariant. -/
theorem inv_resync {s : State} (h : Inv s) :
    Inv { s with
      localEpoch := s.hosted.epoch
      previous := s.hosted.root
      previousVersion := s.hosted.cursor
      pending := none } := by
  constructor
  · exact h.cutSeq_lt
  · exact h.cutSeq_unique
  · exact h.request_unique
  · intro c st hp
    simp at hp
  · exact h.sent_mem
  · exact h.committed_cut
  · exact h.committed_cursor
  · exact h.committed_nodup
  · exact h.committed_past
  · exact h.epoch_fresh
  · intro c hc
    exact Nat.le_trans (h.cut_epoch c hc) h.local_epoch
  · exact Nat.le_refl _
  · exact h.replay_sound
  · exact h.results_sound

/-- In the reference protocol a request ID reused with different options never
changes the state and is never answered `ok`. -/
theorem reuse_cases {s : State} (h : Inv s) (i o : Nat) :
    (step .reference s (.reuse i o)).1 = s ∧ ∀ r, (step .reference s (.reuse i o)).2 ≠ .ok r := by
  simp only [step]
  split
  · rename_i c hc
    split
    · rename_i hg
      simp only [Bool.and_eq_true, bne_iff_ne, ne_eq] at hg
      obtain ⟨hopt, hsome⟩ := hg
      have hcm : c ∈ s.cuts := h.sent_mem c (List.mem_of_getElem? hc)
      constructor
      · rcases finalize_cases s { c with options := o } with e | ⟨_, hl, _⟩
        · exact e
        · simp only at hl
          rw [hl] at hsome
          simp at hsome
      · intro r hok
        rcases finalize_ok s { c with options := o } r hok with ⟨hl, _, _⟩ | ⟨_, _, hl, _⟩
        · obtain ⟨a, b, _⟩ := h.replay_sound s.hosted (Or.inl rfl) _ _ r (lookup_mem hl)
          have hc' := h.committed_cut r a
          rw [b] at hc'
          have e := h.request_unique _ hc' c hcm rfl
          have : o = c.options := congrArg Cut.options e
          exact hopt this.symm
        · simp only at hl
          rw [hl] at hsome
          simp at hsome
    · exact ⟨rfl, by intro r hr; simp at hr⟩
  · exact ⟨rfl, by intro r hr; simp at hr⟩

/-! ## Transitions as primitive updates

Every transition of the reference protocol is a short sequence of the
primitive updates below, each under the guard that the protocol checked.
Properties are proved once per primitive update and lifted to transitions
and runs. -/

/-- One primitive update of the reference protocol, with the guard it runs under. -/
inductive Prim (s : State) : State → Prop where
  /-- An edit completes. -/
  | write (t : Nat) : Prim s { s with tree := t, revision := s.revision + 1 }
  /-- The live tree becomes durable. -/
  | sync : Prim s { s with durableTree := s.tree, durableRevision := s.revision }
  /-- Unsynced edits are lost. -/
  | crash : Prim s { s with tree := s.durableTree, revision := s.durableRevision }
  /-- The writer host is lost. -/
  | loseHost : Prim s { s with alive := false }
  /-- The unfinished cut moves to another local stage. -/
  | stage (c : Cut) (st st' : Stage) (hp : s.pending = some (c, st)) :
      Prim s { s with pending := some (c, st') }
  /-- A cut is taken for a new request ID while nothing is unfinished. -/
  | takeCut (q o : Nat) (hq : findCut s.cuts q = none) (hp : s.pending = none) :
      Prim s (takeCut .reference s q o).1
  /-- The unfinished cut's finalization request leaves the workspace. -/
  | markSent (c : Cut) (st : Stage) (hp : s.pending = some (c, st)) : Prim s (markSent s c)
  /-- The authority commits a cut that has no replay entry, under its epoch and cursor guards. -/
  | install (c : Cut) (hc : c ∈ s.cuts) (he : c.epoch = s.hosted.epoch)
      (hv : c.previousVersion = s.hosted.cursor) (ha : s.hosted.authorized = true)
      (hl : lookup s.hosted.replay (c.epoch, c.request) = none) : Prim s (install s c).1
  /-- The workspace learns the committed receipt of its unfinished cut. -/
  | reconcile (c : Cut) (st : Stage) (r : Receipt) (hp : s.pending = some (c, st))
      (hr : r ∈ s.committed) (hcut : r.cut = c) : Prim s (reconcile s c r)
  /-- The workspace abandons its unfinished cut and adopts the authority's epoch and cursor. -/
  | resync (hne : s.localEpoch ≠ s.hosted.epoch) :
      Prim s { s with
        localEpoch := s.hosted.epoch
        previous := s.hosted.root
        previousVersion := s.hosted.cursor
        pending := none }
  /-- The principal's authorization changes. -/
  | authorized (b : Bool) : Prim s { s with hosted := { s.hosted with authorized := b } }
  /-- Replay records expire or are forgotten; none is added. -/
  | replay (table : List ((Nat × Nat) × Entry))
      (hsub : ∀ k c r, (k, Entry.recorded c r) ∈ table → (k, Entry.recorded c r) ∈ s.hosted.replay) :
      Prim s { s with hosted := { s.hosted with replay := table } }
  /-- The authority is saved as a recovery point. -/
  | checkpoint : Prim s { s with backups := s.backups ++ [s.hosted] }
  /-- A recovery point is restored under a fresh epoch. -/
  | rollback (b : Hosted) (hb : b ∈ s.backups) :
      Prim s { s with hosted := { b with epoch := s.nextEpoch }, nextEpoch := s.nextEpoch + 1 }

/-- A finite sequence of primitive updates. -/
inductive Prims : State → State → Prop where
  /-- No update. -/
  | refl (s : State) : Prims s s
  /-- One more update at the end. -/
  | tail {s t u : State} (h₁ : Prims s t) (h₂ : Prim t u) : Prims s u

/-- A single primitive update is a sequence. -/
theorem Prims.single {s t : State} (h : Prim s t) : Prims s t := .tail (.refl s) h

/-- Sequences of primitive updates compose. -/
theorem Prims.trans {s t u : State} (h₁ : Prims s t) (h₂ : Prims t u) : Prims s u := by
  induction h₂ with
  | refl => exact h₁
  | tail _ p ih => exact .tail ih p

/-- Every primitive update preserves the invariant. -/
theorem inv_prim {s s' : State} (h : Inv s) (p : Prim s s') : Inv s' := by
  cases p with
  | write t => exact inv_frame h rfl rfl rfl rfl rfl rfl rfl rfl rfl h.pending_mem
  | sync => exact inv_frame h rfl rfl rfl rfl rfl rfl rfl rfl rfl h.pending_mem
  | crash => exact inv_frame h rfl rfl rfl rfl rfl rfl rfl rfl rfl h.pending_mem
  | loseHost => exact inv_frame h rfl rfl rfl rfl rfl rfl rfl rfl rfl h.pending_mem
  | stage c st st' hp =>
    exact inv_frame h rfl rfl rfl rfl rfl rfl rfl rfl rfl (fun c' st'' e => by
      simp only [Option.some.injEq, Prod.mk.injEq] at e
      exact e.1 ▸ h.pending_mem c _ hp)
  | takeCut q o hq _ => exact inv_takeCut h hq
  | markSent c st hp => exact inv_markSent h (h.pending_mem c st hp)
  | install c hc he hv _ _ => exact inv_install h hc he hv
  | reconcile c st r _ hr hcut => exact inv_reconcile h hr hcut
  | resync _ => exact inv_resync h
  | authorized b => exact inv_authorized h b
  | replay table hsub => exact inv_replay h table hsub
  | checkpoint => exact inv_checkpoint h
  | rollback b hb => exact inv_rollback h hb

/-- Every sequence of primitive updates preserves the invariant. -/
theorem inv_prims {s s' : State} (h : Inv s) (p : Prims s s') : Inv s' := by
  induction p with
  | refl => exact h
  | tail _ p ih => exact inv_prim ih p

/-- A reference finalization leaves the unfinished cut alone. -/
theorem finalize_pending (s : State) (c : Cut) :
    (finalize .reference s c).1.pending = s.pending := by
  rcases finalize_cases s c with e | ⟨e, _⟩ <;> rw [e] <;> rfl

/-- A reference finalization of a recorded cut is a sequence of primitive updates. -/
theorem finalize_prims {s : State} {c : Cut} (hc : c ∈ s.cuts) :
    Prims s (finalize .reference s c).1 := by
  rcases finalize_cases s c with e | ⟨e, hl, he, hv, ha⟩
  · rw [e]; exact .refl _
  · rw [e]; exact .single (.install c hc he hv ha hl)

/-- Sending the unfinished cut is a sequence of primitive updates. -/
theorem commitStep_prims {s : State} (h : Inv s) {c : Cut} {st : Stage}
    (hp : s.pending = some (c, st)) (deliver : Bool) :
    Prims s (commitStep .reference s c deliver).1 := by
  have hc : c ∈ s.cuts := h.pending_mem c st hp
  have h₀ : Inv (markSent s c) := inv_markSent h hc
  have p₀ : Prims s (markSent s c) := .single (.markSent c st hp)
  have p₁ : Prims (markSent s c) (finalize .reference (markSent s c) c).1 :=
    finalize_prims (s := markSent s c) hc
  have hp₁ : (finalize .reference (markSent s c) c).1.pending = some (c, st) := by
    rw [finalize_pending]; exact hp
  show Prims s (deliverTo (finalize .reference (markSent s c) c).1 c deliver
    (finalize .reference (markSent s c) c).2)
  unfold deliverTo
  split
  · rename_i r hout
    obtain ⟨a, b⟩ := finalize_ok_committed h₀ hout
    exact (p₀.trans p₁).tail (.reconcile c st r hp₁ a b)
  · exact p₀.trans p₁

/-- A snapshot request changes nothing, or takes a cut for a request ID with no
recorded cut while no finalization is unfinished. -/
theorem snapshot_cases (s : State) (q o : Nat) :
    (step .reference s (.snapshot q o)).1 = s ∨
      (findCut s.cuts q = none ∧ s.pending = none ∧ s.alive = true ∧
        step .reference s (.snapshot q o) = takeCut .reference s q o) := by
  simp only [step]
  cases ha : s.alive <;> simp
  cases hq : findCut s.cuts q with
  | some c =>
    simp
    by_cases ho : c.options = o <;> simp [ho]
    cases hr : lookup s.results q <;> simp
    cases hp : s.pending with
    | none => simp
    | some p =>
      obtain ⟨c', st⟩ := p
      by_cases hc : c' = c <;> simp [hc]
  | none =>
    simp
    cases hp : s.pending <;> simp

/-- Every transition of the reference protocol is a sequence of primitive updates. -/
theorem step_prims {s : State} (h : Inv s) (l : Label) : Prims s (step .reference s l).1 := by
  cases l with
  | write t =>
    simp only [step]
    split
    · exact .single (.write t)
    · exact .refl _
  | sync =>
    simp only [step]
    split
    · exact .single .sync
    · exact .refl _
  | snapshot q o =>
    rcases snapshot_cases s q o with e | ⟨hq, hp, _, e⟩
    · rw [e]; exact .refl _
    · rw [e]; exact .single (.takeCut q o hq hp)
  | upload =>
    simp only [step]
    split
    · rename_i c _ hp
      exact .single (.stage c _ _ hp)
    · exact .refl _
  | issueSeal =>
    simp only [step]
    split
    · rename_i c _ hp
      exact .single (.stage c _ _ hp)
    · exact .refl _
  | expireSeal =>
    simp only [step]
    split
    · rename_i c _ hp
      exact .single (.stage c _ _ hp)
    · exact .refl _
  | commit deliver =>
    simp only [step]
    split
    · rename_i c _ hp
      exact commitStep_prims h hp deliver
    · exact .refl _
  | resend i =>
    simp only [step]
    split
    · rename_i c hc
      exact finalize_prims (h.sent_mem c (List.mem_of_getElem? hc))
    · exact .refl _
  | reuse i o =>
    rw [(reuse_cases h i o).1]
    exact .refl _
  | query e q =>
    simp only [step]
    split
    · exact .refl _
    · split <;> exact .refl _
  | crash =>
    simp only [step]
    split
    · exact .single .crash
    · exact .refl _
  | loseHost =>
    simp only [step]
    split
    · exact .single .loseHost
    · exact .refl _
  | resync =>
    simp only [step]
    split
    · rename_i hg
      refine .single (.resync ?_)
      simp only [Bool.and_eq_true, bne_iff_ne, ne_eq] at hg
      exact hg.2
    · exact .refl _
  | revoke =>
    simp only [step]
    split
    · exact .single (.authorized false)
    · exact .refl _
  | grant =>
    simp only [step]
    split
    · exact .refl _
    · exact .single (.authorized true)
  | expire e q =>
    simp only [step]
    split
    · refine .single (.replay _ ?_)
      intro k c r hmem
      simp only [List.mem_cons, Prod.mk.injEq, reduceCtorEq, and_false, false_or] at hmem
      exact hmem
    · exact .refl _
  | forget e q =>
    simp only [step]
    split
    · refine .single (.replay _ ?_)
      intro k c r hmem
      exact (List.mem_filter.mp hmem).1
    · exact .refl _
  | checkpoint => exact .single .checkpoint
  | rollback i =>
    simp only [step]
    split
    · rename_i b hb
      exact .single (.rollback b (List.mem_of_getElem? hb))
    · exact .refl _

/-- Every transition of the reference protocol preserves the invariant. -/
theorem inv_step {s : State} (h : Inv s) (l : Label) : Inv (step .reference s l).1 :=
  inv_prims h (step_prims h l)

/-- Every run of the reference protocol preserves the invariant. -/
theorem inv_run {s : State} (h : Inv s) (ls : List Label) : Inv (run .reference s ls) := by
  induction ls generalizing s with
  | nil => exact h
  | cons l ls ih => exact ih (inv_step h l)

/-- Every reachable state satisfies the invariant. -/
theorem inv_reachable {s : State} (h : Reachable s) : Inv s := by
  obtain ⟨ls, rfl⟩ := h
  exact inv_run inv_init ls

/-! ## A receipt identifies exactly one cut -/

/-- A committed receipt finalizes a recorded cut, and no other recorded cut shares
its sequence number or its request ID. -/
theorem receipt_identifies_one_cut {s : State} (h : Reachable s) {r : Receipt}
    (hr : r ∈ s.committed) :
    r.cut ∈ s.cuts ∧
      ∀ c ∈ s.cuts, c.cutSeq = r.cut.cutSeq ∨ c.request = r.cut.request → c = r.cut := by
  have hi := inv_reachable h
  refine ⟨hi.committed_cut r hr, ?_⟩
  intro c hc e
  rcases e with e | e
  · exact hi.cutSeq_unique c hc _ (hi.committed_cut r hr) e
  · exact hi.request_unique c hc _ (hi.committed_cut r hr) e

/-- A request ID has at most one committed receipt. -/
theorem one_receipt_per_request {s : State} (h : Reachable s) {r₁ r₂ : Receipt}
    (h₁ : r₁ ∈ s.committed) (h₂ : r₂ ∈ s.committed) (e : r₁.cut.request = r₂.cut.request) :
    r₁ = r₂ :=
  eq_of_nodup_map (inv_reachable h).committed_nodup h₁ h₂ e

/-- A cut has at most one committed receipt. -/
theorem one_receipt_per_cut {s : State} (h : Reachable s) {r₁ r₂ : Receipt}
    (h₁ : r₁ ∈ s.committed) (h₂ : r₂ ∈ s.committed) (e : r₁.cut.cutSeq = r₂.cut.cutSeq) :
    r₁ = r₂ := by
  have hi := inv_reachable h
  have hc : r₁.cut = r₂.cut :=
    hi.cutSeq_unique _ (hi.committed_cut r₁ h₁) _ (hi.committed_cut r₂ h₂) e
  exact one_receipt_per_request h h₁ h₂ (by rw [hc])

/-! ## The cursor follows the commit log -/

/-- From `s` to `s'` the commit log only grows, the epoch does not decrease, and
while the epoch is the same the cursor has advanced by exactly the number of
receipts committed in between. -/
def Tracks (s s' : State) : Prop :=
  (∃ rs, s'.committed = rs ++ s.committed) ∧
    s.hosted.epoch ≤ s'.hosted.epoch ∧
    (s.hosted.epoch = s'.hosted.epoch →
      ∃ rs, s'.committed = rs ++ s.committed ∧ s'.hosted.cursor = s.hosted.cursor + rs.length)

/-- `Tracks` holds from a state to itself. -/
theorem Tracks.refl (s : State) : Tracks s s :=
  ⟨⟨[], rfl⟩, Nat.le_refl _, fun _ => ⟨[], rfl, rfl⟩⟩

/-- `Tracks` composes. -/
theorem Tracks.trans {s t u : State} (h₁ : Tracks s t) (h₂ : Tracks t u) : Tracks s u := by
  obtain ⟨⟨rs₁, e₁⟩, le₁, c₁⟩ := h₁
  obtain ⟨⟨rs₂, e₂⟩, le₂, c₂⟩ := h₂
  refine ⟨⟨rs₂ ++ rs₁, by rw [e₂, e₁, List.append_assoc]⟩, Nat.le_trans le₁ le₂, ?_⟩
  intro e
  have e₁' : s.hosted.epoch = t.hosted.epoch := by omega
  have e₂' : t.hosted.epoch = u.hosted.epoch := by omega
  obtain ⟨a₁, ha₁, hc₁⟩ := c₁ e₁'
  obtain ⟨a₂, ha₂, hc₂⟩ := c₂ e₂'
  refine ⟨a₂ ++ a₁, by rw [ha₂, ha₁, List.append_assoc], ?_⟩
  rw [hc₂, hc₁, List.length_append]
  omega

/-- Every primitive update tracks. -/
theorem tracks_prim {s s' : State} (h : Inv s) (p : Prim s s') : Tracks s s' := by
  cases p with
  | install c hc he hv ha hl =>
    refine ⟨⟨[_], rfl⟩, Nat.le_refl _, fun _ => ⟨[_], rfl, rfl⟩⟩
  | rollback b hb =>
    have := h.epoch_fresh
    refine ⟨⟨[], rfl⟩, Nat.le_of_lt this, ?_⟩
    intro e
    simp only at e
    omega
  | takeCut q o hq hp => exact ⟨⟨[], rfl⟩, Nat.le_refl _, fun _ => ⟨[], rfl, rfl⟩⟩
  | markSent c st hp => exact ⟨⟨[], rfl⟩, Nat.le_refl _, fun _ => ⟨[], rfl, rfl⟩⟩
  | reconcile c st r hp hr hcut => exact ⟨⟨[], rfl⟩, Nat.le_refl _, fun _ => ⟨[], rfl, rfl⟩⟩
  | _ => exact ⟨⟨[], rfl⟩, Nat.le_refl _, fun _ => ⟨[], rfl, rfl⟩⟩

/-- Every sequence of primitive updates tracks. -/
theorem tracks_prims {s s' : State} (h : Inv s) (p : Prims s s') : Tracks s s' := by
  induction p with
  | refl => exact Tracks.refl s
  | tail p₁ p₂ ih => exact ih.trans (tracks_prim (inv_prims h p₁) p₂)

/-- Every run of the reference protocol tracks. -/
theorem tracks_run {s : State} (h : Inv s) (ls : List Label) : Tracks s (run .reference s ls) := by
  induction ls generalizing s with
  | nil => exact Tracks.refl s
  | cons l ls ih =>
    exact (tracks_prims h (step_prims h l)).trans (ih (inv_step h l))

/-- The cursor version never goes backwards within an authority epoch, and the
epoch never goes backwards. -/
theorem cursor_never_goes_backwards {s : State} (h : Reachable s) (ls : List Label) :
    s.hosted.epoch ≤ (run .reference s ls).hosted.epoch ∧
      (s.hosted.epoch = (run .reference s ls).hosted.epoch →
        s.hosted.cursor ≤ (run .reference s ls).hosted.cursor) := by
  obtain ⟨_, le, c⟩ := tracks_run (inv_reachable h) ls
  refine ⟨le, fun e => ?_⟩
  obtain ⟨rs, _, hc⟩ := c e
  omega

/-- A request advances the cursor at most once. Between two states of one epoch
the cursor moves by one for each newly committed receipt, and those receipts
are for pairwise different request IDs, none of which was committed before. -/
theorem retry_cannot_advance_twice {s : State} (h : Reachable s) (ls : List Label)
    (e : s.hosted.epoch = (run .reference s ls).hosted.epoch) :
    ∃ rs : List Receipt,
      (run .reference s ls).committed = rs ++ s.committed ∧
        (run .reference s ls).hosted.cursor = s.hosted.cursor + rs.length ∧
        (rs.map (fun r => r.cut.request)).Nodup ∧
        ∀ r ∈ rs, ∀ r' ∈ s.committed, r.cut.request ≠ r'.cut.request := by
  have hi := inv_reachable h
  obtain ⟨_, _, c⟩ := tracks_run hi ls
  obtain ⟨rs, hrs, hc⟩ := c e
  have hnd := (inv_run hi ls).committed_nodup
  rw [hrs, List.map_append, List.nodup_append] at hnd
  refine ⟨rs, hrs, hc, hnd.1, ?_⟩
  intro r hr r' hr' eq
  exact hnd.2.2 _ (List.mem_map_of_mem hr) _ (List.mem_map_of_mem hr') eq

/-- The commit log never holds the same request ID twice. -/
theorem request_committed_once {s : State} (h : Reachable s) :
    (s.committed.map (fun r => r.cut.request)).Nodup :=
  (inv_reachable h).committed_nodup

/-- A receipt, once committed, stays in the commit log. -/
theorem committed_mono {s : State} (h : Inv s) (ls : List Label) {r : Receipt}
    (hr : r ∈ s.committed) : r ∈ (run .reference s ls).committed := by
  obtain ⟨⟨rs, e⟩, _⟩ := tracks_run h ls
  rw [e]
  exact List.mem_append_right _ hr

/-! ## Answers: a retry returns the original receipt -/

/-- A snapshot request is answered `ok` only from the workspace's own results,
for a recorded cut with the same options, and changes nothing. -/
theorem snapshot_ok (s : State) (q o : Nat) (r : Receipt)
    (hok : (step .reference s (.snapshot q o)).2 = .ok r) :
    ∃ c, findCut s.cuts q = some c ∧ c.options = o ∧ lookup s.results q = some r ∧
      (step .reference s (.snapshot q o)).1 = s := by
  simp only [step] at hok ⊢
  cases ha : s.alive <;> simp [ha] at hok ⊢
  cases hq : findCut s.cuts q with
  | some c =>
    simp [hq] at hok ⊢
    by_cases ho : c.options = o <;> simp [ho] at hok ⊢
    cases hr : lookup s.results q with
    | some r' =>
      simp [hr] at hok ⊢
      exact hok
    | none =>
      simp [hr] at hok
      cases hp : s.pending with
      | none => simp [hp] at hok
      | some p =>
        obtain ⟨c', st⟩ := p
        by_cases hc : c' = c <;> simp [hp, hc] at hok
  | none =>
    simp [hq] at hok
    cases hp : s.pending <;> simp [hp, takeCut] at hok

/-- Whatever answers `ok r`, the receipt `r` is in the commit log afterwards, and
it is the receipt of the request that was asked. -/
theorem ok_answer {s : State} (h : Inv s) (l : Label) (r : Receipt)
    (hok : (step .reference s l).2 = .ok r) :
    r ∈ (step .reference s l).1.committed ∧
      ((∃ q o, l = .snapshot q o ∧ r.cut.request = q ∧ r.cut.options = o) ∨
        (∃ d st, l = .commit d ∧ s.pending = some (r.cut, st)) ∨
        (∃ i, l = .resend i ∧ s.sent[i]? = some r.cut) ∨
        (∃ e q, l = .query e q ∧ r.cut.epoch = e ∧ r.cut.request = q)) := by
  cases l with
  | snapshot q o =>
    obtain ⟨c, hq, ho, hr, e⟩ := snapshot_ok s q o r hok
    obtain ⟨hc, hreq⟩ := findCut_some hq
    obtain ⟨hmem, hrq⟩ := h.results_sound q r (lookup_mem hr)
    have hcut : r.cut = c := h.request_unique _ (h.committed_cut r hmem) c hc (by rw [hrq, hreq])
    rw [e]
    exact ⟨hmem, .inl ⟨q, o, rfl, hrq, by rw [hcut]; exact ho⟩⟩
  | commit deliver =>
    simp only [step] at hok ⊢
    split at hok
    · rename_i c _ hp
      have hc : c ∈ s.cuts := h.pending_mem c _ hp
      have h₀ : Inv (markSent s c) := inv_markSent h hc
      have hok' : (finalize .reference (markSent s c) c).2 = .ok r := hok
      obtain ⟨a, b⟩ := finalize_ok_committed h₀ hok'
      refine ⟨?_, .inr (.inl ⟨deliver, _, rfl, by rw [b]; exact hp⟩)⟩
      show r ∈ (deliverTo (finalize .reference (markSent s c) c).1 c deliver
        (finalize .reference (markSent s c) c).2).committed
      unfold deliverTo
      split <;> exact a
    · simp at hok
  | resend i =>
    simp only [step] at hok ⊢
    split at hok
    · rename_i c hc
      obtain ⟨a, b⟩ := finalize_ok_committed h hok
      exact ⟨a, .inr (.inr (.inl ⟨i, rfl, by rw [b]; exact hc⟩))⟩
    · simp at hok
  | query e q =>
    simp only [step] at hok ⊢
    cases ha : s.hosted.authorized <;> simp [ha] at hok ⊢
    cases hl : lookup s.hosted.replay (e, q) with
    | none => simp [hl] at hok
    | some en =>
      cases en with
      | expired => simp [hl] at hok
      | recorded c' r' =>
        simp [hl] at hok ⊢
        subst hok
        obtain ⟨a, b, d⟩ := h.replay_sound s.hosted (Or.inl rfl) _ c' r' (lookup_mem hl)
        simp only [Prod.mk.injEq] at d
        exact ⟨a, by rw [b]; exact d.1, by rw [b]; exact d.2⟩
  | reuse i o => exact absurd hok ((reuse_cases h i o).2 r)
  | write t => simp only [step] at hok; split at hok <;> simp at hok
  | sync => simp only [step] at hok; split at hok <;> simp at hok
  | upload => simp only [step] at hok; split at hok <;> simp at hok
  | issueSeal => simp only [step] at hok; split at hok <;> simp at hok
  | expireSeal => simp only [step] at hok; split at hok <;> simp at hok
  | crash => simp only [step] at hok; split at hok <;> simp at hok
  | loseHost => simp only [step] at hok; split at hok <;> simp at hok
  | resync => simp only [step] at hok; split at hok <;> simp at hok
  | revoke => simp only [step] at hok; split at hok <;> simp at hok
  | grant => simp only [step] at hok; split at hok <;> simp at hok
  | expire e q => simp only [step] at hok; split at hok <;> simp at hok
  | forget e q => simp only [step] at hok; split at hok <;> simp at hok
  | checkpoint => simp [step] at hok
  | rollback i => simp only [step] at hok; split at hok <;> simp at hok

/-- Along any run of the reference protocol, two successful answers for the
same request ID carry the same receipt: a retry gets the original receipt or a
refusal, never a different receipt. -/
theorem same_receipt_for_same_request (ls₁ ls₂ : List Label) (l₁ l₂ : Label) (r₁ r₂ : Receipt)
    (h₁ : (step .reference (run .reference init ls₁) l₁).2 = .ok r₁)
    (h₂ : (step .reference (run .reference init (ls₁ ++ l₁ :: ls₂)) l₂).2 = .ok r₂)
    (e : r₁.cut.request = r₂.cut.request) : r₁ = r₂ := by
  have hA : Inv (run .reference init ls₁) := inv_run inv_init ls₁
  have hsplit : run .reference init (ls₁ ++ l₁ :: ls₂) =
      run .reference (step .reference (run .reference init ls₁) l₁).1 ls₂ := by
    simp [run, List.foldl_append]
  have hB : Inv (run .reference init (ls₁ ++ l₁ :: ls₂)) := inv_run inv_init _
  have m₁ := (ok_answer hA l₁ r₁ h₁).1
  have m₂ := (ok_answer hB l₂ r₂ h₂).1
  have m₁' : r₁ ∈ (run .reference init (ls₁ ++ l₁ :: ls₂)).committed := by
    rw [hsplit]
    exact committed_mono (inv_step hA l₁) ls₂ m₁
  have m₁'' : r₁ ∈ (step .reference (run .reference init (ls₁ ++ l₁ :: ls₂)) l₂).1.committed := by
    have := committed_mono hB [l₂] m₁'
    simpa [run] using this
  exact eq_of_nodup_map (inv_step hB l₂).committed_nodup m₁'' m₂ e

/-- After a reference finalization answers `ok r`, the replay table holds the
complete request with that receipt. -/
theorem finalize_ok_recorded (s : State) (c : Cut) (r : Receipt)
    (hok : (finalize .reference s c).2 = .ok r) :
    lookup (finalize .reference s c).1.hosted.replay (c.epoch, c.request) =
      some (.recorded c r) := by
  rcases finalize_ok s c r hok with ⟨hl, e, _⟩ | ⟨e, hr, _⟩
  · rw [e]; exact hl
  · rw [e, hr]
    simp [install, lookup]

/-- A recorded request, retried while authorized, gets its receipt back and
changes nothing, whatever the cursor is by then. -/
theorem retry_replays (s : State) (c : Cut) (r : Receipt)
    (hl : lookup s.hosted.replay (c.epoch, c.request) = some (.recorded c r))
    (ha : s.hosted.authorized = true) : finalize .reference s c = (s, .ok r) := by
  rw [finalize_reference]
  simp [finalizeRef, ha, hl]

/-- Looking up a key is unaffected by removing every binding of another key. -/
theorem lookup_filter_ne {V : Type} (l : List ((Nat × Nat) × V)) (k k' : Nat × Nat) (hne : k ≠ k') :
    lookup (l.filter (fun kv => kv.1 != k')) k = lookup l k := by
  induction l with
  | nil => rfl
  | cons hd tl ih =>
    obtain ⟨a, v⟩ := hd
    by_cases e : a = k'
    · subst e
      simp [List.filter, lookup, hne, ih]
    · have : (a != k') = true := by simpa using e
      simp [List.filter, this, lookup, ih]

/-- A replay record survives every transition except expiry or forgetting of
its own key, and rollback. -/
theorem replay_record_persists (s : State) (l : Label) (k : Nat × Nat) (c : Cut) (r : Receipt)
    (hl : lookup s.hosted.replay k = some (.recorded c r))
    (hexp : l ≠ .expire k.1 k.2) (hfor : l ≠ .forget k.1 k.2) (hroll : ∀ i, l ≠ .rollback i) :
    lookup (step .reference s l).1.hosted.replay k = some (.recorded c r) := by
  have hfin : ∀ c', lookup (finalize .reference s c').1.hosted.replay k = some (.recorded c r) := by
    intro c'
    rcases finalize_cases s c' with e | ⟨e, hnone, _⟩
    · rw [e]; exact hl
    · rw [e]
      have hne : k ≠ (c'.epoch, c'.request) := by
        intro hk
        rw [hk, hnone] at hl
        cases hl
      simp [install, lookup, hne, hl]
  cases l with
  | commit deliver =>
    simp only [step]
    split
    · rename_i c' _ hp
      show lookup (deliverTo (finalize .reference (markSent s c') c').1 c' deliver
        (finalize .reference (markSent s c') c').2).hosted.replay k = _
      have h₁ : lookup (finalize .reference (markSent s c') c').1.hosted.replay k =
          some (.recorded c r) := by
        rcases finalize_cases (markSent s c') c' with e | ⟨e, hnone, _⟩
        · rw [e]; exact hl
        · rw [e]
          have hne : k ≠ (c'.epoch, c'.request) := by
            intro hk
            have hl' : lookup (markSent s c').hosted.replay k = some (.recorded c r) := hl
            rw [hk, hnone] at hl'
            cases hl'
          have hl' : lookup (markSent s c').hosted.replay k = some (.recorded c r) := hl
          simp [install, lookup, hne, hl']
      unfold deliverTo
      split
      · exact h₁
      · exact h₁
    · exact hl
  | resend i =>
    simp only [step]
    split
    · exact hfin _
    · exact hl
  | reuse i o =>
    simp only [step]
    split
    · split
      · exact hfin _
      · exact hl
    · exact hl
  | expire e q =>
    simp only [step]
    split
    · have hne : k ≠ (e, q) := by
        intro hk
        apply hexp
        rw [hk]
      simp [lookup, hne, hl]
    · exact hl
  | forget e q =>
    simp only [step]
    split
    · have hne : k ≠ (e, q) := by
        intro hk
        apply hfor
        rw [hk]
      simp only
      rw [lookup_filter_ne _ _ _ hne]
      exact hl
    · exact hl
  | rollback i => exact absurd rfl (hroll i)
  | snapshot q o =>
    rcases snapshot_cases s q o with e | ⟨_, _, _, e⟩
    · rw [e]; exact hl
    · rw [e]; exact hl
  | write t => simp only [step]; split <;> exact hl
  | sync => simp only [step]; split <;> exact hl
  | upload => simp only [step]; split <;> exact hl
  | issueSeal => simp only [step]; split <;> exact hl
  | expireSeal => simp only [step]; split <;> exact hl
  | query e q =>
    simp only [step]
    split
    · exact hl
    · split <;> exact hl
  | crash => simp only [step]; split <;> exact hl
  | loseHost => simp only [step]; split <;> exact hl
  | resync => simp only [step]; split <;> exact hl
  | revoke => simp only [step]; split <;> exact hl
  | grant => simp only [step]; split <;> exact hl
  | checkpoint => exact hl

/-- The lost-acknowledgement law. Once a finalization of cut `c` has answered
`ok r`, then after any later transitions that do not expire or forget that
request's record and do not roll the authority back, including later
snapshots, sending `c` again while authorized answers `ok r` and changes
nothing. -/
theorem lost_ack_retry_returns_receipt (s : State) (c : Cut) (r : Receipt) (ls : List Label)
    (hok : (finalize .reference s c).2 = .ok r)
    (hquiet : ∀ l ∈ ls, l ≠ .expire c.epoch c.request ∧ l ≠ .forget c.epoch c.request ∧
      ∀ i, l ≠ .rollback i)
    (ha : (run .reference (finalize .reference s c).1 ls).hosted.authorized = true) :
    finalize .reference (run .reference (finalize .reference s c).1 ls) c =
      (run .reference (finalize .reference s c).1 ls, .ok r) := by
  have hrec := finalize_ok_recorded s c r hok
  generalize (finalize .reference s c).1 = s₁ at hrec ha ⊢
  have hkeep : ∀ (ls : List Label) (t : State),
      lookup t.hosted.replay (c.epoch, c.request) = some (.recorded c r) →
      (∀ l ∈ ls, l ≠ .expire c.epoch c.request ∧ l ≠ .forget c.epoch c.request ∧
        ∀ i, l ≠ .rollback i) →
      lookup (run .reference t ls).hosted.replay (c.epoch, c.request) = some (.recorded c r) := by
    intro ls
    induction ls with
    | nil => intro t ht _; exact ht
    | cons l ls ih =>
      intro t ht hq
      obtain ⟨h₁, h₂, h₃⟩ := hq l List.mem_cons_self
      exact ih _ (replay_record_persists t l _ c r ht h₁ h₂ h₃)
        (fun l' hl' => hq l' (List.mem_cons_of_mem _ hl'))
  exact retry_replays _ c r (hkeep ls s₁ hrec hquiet) ha

/-! ## `PREVIOUS` is the last committed snapshot -/

/-- Tree of the newest receipt in a history, or the origin when there is none. -/
def headTree (origin : Nat) : List Receipt → Nat
  | [] => origin
  | r :: _ => r.cut.tree

/-- Each receipt's `PREVIOUS` basis is the tree of the receipt committed just
before it in the same history, and the oldest receipt's is the origin. -/
def Chained (origin : Nat) : List Receipt → Prop
  | [] => True
  | r :: rest => r.cut.previous = headTree origin rest ∧ Chained origin rest

/-- Facts about bases and about the unfinished cut that hold in every reachable
state of the reference protocol. They rest on `Inv`. -/
structure Inv2 (s : State) : Prop where
  /-- A cut addressing the current epoch never expects a future cursor version,
  and if it expects the current one its `PREVIOUS` basis is the authority's root. -/
  cut_view : ∀ c ∈ s.cuts, c.epoch = s.hosted.epoch →
    c.previousVersion ≤ s.hosted.cursor ∧
      (c.previousVersion = s.hosted.cursor → c.previous = s.hosted.root)
  /-- The same for the workspace's own view of the cursor. -/
  local_view : s.localEpoch = s.hosted.epoch →
    s.previousVersion ≤ s.hosted.cursor ∧
      (s.previousVersion = s.hosted.cursor → s.previous = s.hosted.root)
  /-- The receipt that installed the current cursor version names the authority's root. -/
  head_receipt : ∀ r ∈ s.committed, r.cut.epoch = s.hosted.epoch →
    r.cursor = s.hosted.cursor → r.cut.tree = s.hosted.root
  /-- In the authority and in every recovery point, the receipts form a chain of
  `PREVIOUS` bases from the origin, the root is the newest receipt's tree, and
  the cursor version counts the receipts. -/
  chain : ∀ h, h = s.hosted ∨ h ∈ s.backups →
    Chained s.origin h.receipts ∧ h.root = headTree s.origin h.receipts ∧
      h.cursor = h.receipts.length ∧ ∀ r ∈ h.receipts, r ∈ s.committed
  /-- Every cut records the workspace origin as its `ORIGIN` basis. -/
  cut_origin : ∀ c ∈ s.cuts, c.origin = s.origin
  /-- The unfinished cut addresses the epoch the workspace believes in. -/
  pending_epoch : ∀ c st, s.pending = some (c, st) → c.epoch = s.localEpoch
  /-- In the current epoch every recorded cut is committed or is the unfinished one. -/
  open_is_pending : ∀ c ∈ s.cuts, c.epoch = s.hosted.epoch →
    (∃ r ∈ s.committed, r.cut = c) ∨ ∃ st, s.pending = some (c, st)
  /-- The unfinished cut is never stuck: it is committed already, or it expects
  exactly the authority's cursor version. -/
  pending_ready : ∀ c st, s.pending = some (c, st) → c.epoch = s.hosted.epoch →
    (∃ r ∈ s.committed, r.cut = c) ∨ c.previousVersion = s.hosted.cursor
  /-- With nothing unfinished the workspace's view of the cursor is current. -/
  idle_current : s.pending = none → s.localEpoch = s.hosted.epoch →
    s.previousVersion = s.hosted.cursor
  /-- A receipt of the unfinished cut is the newest one of the current epoch. -/
  pending_head : ∀ c st, s.pending = some (c, st) → c.epoch = s.hosted.epoch →
    ∀ r ∈ s.committed, r.cut = c → r.cursor = s.hosted.cursor

/-- The initial state satisfies the second invariant. -/
theorem inv2_init : Inv2 init := by
  constructor <;> simp [init, Chained, headTree]

/-- In the reference protocol the only cut that can be installed is the unfinished one. -/
theorem installable_is_pending {s : State} (h : Inv s) (h2 : Inv2 s) {c : Cut} (hc : c ∈ s.cuts)
    (he : c.epoch = s.hosted.epoch) (hv : c.previousVersion = s.hosted.cursor) :
    ∃ st, s.pending = some (c, st) := by
  rcases h2.open_is_pending c hc he with ⟨r, hr, hcut⟩ | hp
  · have := h.committed_past r hr (by rw [hcut]; exact he)
    rw [hcut] at this
    omega
  · exact hp

/-- A change that leaves the workspace's view, the cuts, the commit log and the
authority alone preserves the second invariant. -/
theorem inv2_frame {s s' : State} (h2 : Inv2 s)
    (hcuts : s'.cuts = s.cuts) (hcomm : s'.committed = s.committed) (hhost : s'.hosted = s.hosted)
    (hback : s'.backups = s.backups) (hle : s'.localEpoch = s.localEpoch)
    (hprev : s'.previous = s.previous) (hpv : s'.previousVersion = s.previousVersion)
    (horig : s'.origin = s.origin) (hpend : s'.pending = s.pending) : Inv2 s' := by
  constructor
  · simpa [hcuts, hhost] using h2.cut_view
  · simpa [hle, hhost, hprev, hpv] using h2.local_view
  · simpa [hcomm, hhost] using h2.head_receipt
  · simpa [hhost, hback, horig, hcomm] using h2.chain
  · simpa [hcuts, horig] using h2.cut_origin
  · simpa [hpend, hle] using h2.pending_epoch
  · simpa [hcuts, hhost, hcomm, hpend] using h2.open_is_pending
  · simpa [hpend, hhost, hcomm] using h2.pending_ready
  · simpa [hpend, hle, hhost, hpv] using h2.idle_current
  · simpa [hpend, hhost, hcomm] using h2.pending_head

/-- Every primitive update preserves the second invariant. -/
theorem inv2_prim {s s' : State} (h : Inv s) (h2 : Inv2 s) (p : Prim s s') : Inv2 s' := by
  cases p with
  | write t => exact inv2_frame h2 rfl rfl rfl rfl rfl rfl rfl rfl rfl
  | sync => exact inv2_frame h2 rfl rfl rfl rfl rfl rfl rfl rfl rfl
  | crash => exact inv2_frame h2 rfl rfl rfl rfl rfl rfl rfl rfl rfl
  | loseHost => exact inv2_frame h2 rfl rfl rfl rfl rfl rfl rfl rfl rfl
  | markSent c st hp => exact inv2_frame h2 rfl rfl rfl rfl rfl rfl rfl rfl rfl
  | stage c st st' hp =>
    constructor
    · exact h2.cut_view
    · exact h2.local_view
    · exact h2.head_receipt
    · exact h2.chain
    · exact h2.cut_origin
    · intro c' st'' e
      simp only [Option.some.injEq, Prod.mk.injEq] at e
      obtain ⟨rfl, _⟩ := e
      exact h2.pending_epoch c st hp
    · intro c' hc' he
      rcases h2.open_is_pending c' hc' he with hr | ⟨st₀, hp₀⟩
      · exact .inl hr
      · rw [hp] at hp₀
        simp only [Option.some.injEq, Prod.mk.injEq] at hp₀
        obtain ⟨rfl, _⟩ := hp₀
        exact .inr ⟨st', rfl⟩
    · intro c' st'' e he
      simp only [Option.some.injEq, Prod.mk.injEq] at e
      obtain ⟨rfl, _⟩ := e
      exact h2.pending_ready c st hp he
    · intro e
      simp at e
    · intro c' st'' e he
      simp only [Option.some.injEq, Prod.mk.injEq] at e
      obtain ⟨rfl, _⟩ := e
      exact h2.pending_head c st hp he
  | takeCut q o hq hp =>
    have hne := findCut_none hq
    constructor
    · intro c hc he
      simp only [takeCut, List.mem_cons] at hc he ⊢
      rcases hc with rfl | hc
      · exact h2.local_view he
      · exact h2.cut_view c hc he
    · exact h2.local_view
    · exact h2.head_receipt
    · exact h2.chain
    · intro c hc
      simp only [takeCut, List.mem_cons] at hc ⊢
      rcases hc with rfl | hc
      · rfl
      · exact h2.cut_origin c hc
    · intro c st e
      simp only [takeCut, Option.some.injEq, Prod.mk.injEq] at e
      obtain ⟨rfl, _⟩ := e
      rfl
    · intro c hc he
      simp only [takeCut, List.mem_cons] at hc he ⊢
      rcases hc with rfl | hc
      · exact .inr ⟨.captured, rfl⟩
      · rcases h2.open_is_pending c hc he with hr | ⟨st₀, hp₀⟩
        · exact .inl hr
        · rw [hp] at hp₀
          cases hp₀
    · intro c st e he
      simp only [takeCut, Option.some.injEq, Prod.mk.injEq] at e he
      obtain ⟨rfl, _⟩ := e
      exact .inr (h2.idle_current hp he)
    · intro e
      simp [takeCut] at e
    · intro c st e he r hr hcut
      simp only [takeCut, Option.some.injEq, Prod.mk.injEq] at e
      obtain ⟨rfl, _⟩ := e
      have := hne r.cut (h.committed_cut r hr)
      rw [hcut] at this
      exact absurd rfl this
  | install c hc he hv ha hl =>
    obtain ⟨st, hpend⟩ := installable_is_pending h h2 hc he hv
    constructor
    · intro c' hc' he'
      have := h2.cut_view c' hc' he'
      simp only [install]
      omega
    · intro he'
      have := h2.local_view he'
      simp only [install]
      omega
    · intro r hr he' hcur
      simp only [install, List.mem_cons] at hr he' hcur ⊢
      rcases hr with rfl | hr
      · rfl
      · have h₁ := h.committed_past r hr he'
        have h₂ := h.committed_cursor r hr
        omega
    · intro h' hh
      simp only [install] at hh ⊢
      rcases hh with rfl | hb
      · obtain ⟨ch, hroot, hcur, hmem⟩ := h2.chain s.hosted (Or.inl rfl)
        refine ⟨⟨?_, ch⟩, rfl, ?_, ?_⟩
        · show c.previous = headTree s.origin s.hosted.receipts
          rw [← hroot]
          exact (h2.cut_view c hc he).2 hv
        · simp only [List.length_cons]
          omega
        · intro r hr
          simp only [List.mem_cons] at hr ⊢
          rcases hr with rfl | hr
          · exact .inl rfl
          · exact .inr (hmem r hr)
      · obtain ⟨ch, hroot, hcur, hmem⟩ := h2.chain h' (Or.inr hb)
        exact ⟨ch, hroot, hcur, fun r hr => List.mem_cons_of_mem _ (hmem r hr)⟩
    · exact h2.cut_origin
    · exact h2.pending_epoch
    · intro c' hc' he'
      rcases h2.open_is_pending c' hc' he' with ⟨r, hr, hcut⟩ | hp'
      · exact .inl ⟨r, List.mem_cons_of_mem _ hr, hcut⟩
      · exact .inr hp'
    · intro c₀ st₀ e _
      have e' : s.pending = some (c₀, st₀) := e
      rw [hpend] at e'
      simp only [Option.some.injEq, Prod.mk.injEq] at e'
      obtain ⟨rfl, _⟩ := e'
      exact .inl ⟨_, List.mem_cons_self, rfl⟩
    · intro e
      have e' : s.pending = none := e
      rw [hpend] at e'
      cases e'
    · intro c₀ st₀ e _ r hr hcut
      have e' : s.pending = some (c₀, st₀) := e
      rw [hpend] at e'
      simp only [Option.some.injEq, Prod.mk.injEq] at e'
      obtain ⟨rfl, _⟩ := e'
      simp only [install, List.mem_cons] at hr ⊢
      rcases hr with rfl | hr
      · rfl
      · have := h.committed_past r hr (by rw [hcut]; exact he)
        rw [hcut] at this
        omega
  | reconcile c st r hp hr hcut =>
    have hce : c.epoch = s.localEpoch := h2.pending_epoch c st hp
    constructor
    · exact h2.cut_view
    · intro he
      have he' : r.cut.epoch = s.hosted.epoch := by rw [hcut, hce]; exact he
      have h₁ := h.committed_past r hr he'
      have h₂ := h.committed_cursor r hr
      refine ⟨by simp only [reconcile]; omega, fun hcur => ?_⟩
      have := h2.head_receipt r hr he' hcur
      rw [hcut] at this
      exact this
    · exact h2.head_receipt
    · exact h2.chain
    · exact h2.cut_origin
    · intro c' st' e
      simp [reconcile] at e
    · intro c' hc' he'
      rcases h2.open_is_pending c' hc' he' with hr' | ⟨st₀, hp₀⟩
      · exact .inl hr'
      · rw [hp] at hp₀
        simp only [Option.some.injEq, Prod.mk.injEq] at hp₀
        obtain ⟨rfl, _⟩ := hp₀
        exact .inl ⟨r, hr, hcut⟩
    · intro c' st' e
      simp [reconcile] at e
    · intro _ he
      exact h2.pending_head c st hp (by rw [hce]; exact he) r hr hcut
    · intro c' st' e
      simp [reconcile] at e
  | resync hne =>
    have hlt : s.localEpoch < s.hosted.epoch := Nat.lt_of_le_of_ne h.local_epoch hne
    constructor
    · exact h2.cut_view
    · intro _
      exact ⟨Nat.le_refl _, fun _ => rfl⟩
    · exact h2.head_receipt
    · exact h2.chain
    · exact h2.cut_origin
    · intro c st e
      simp at e
    · intro c hc he
      have := h.cut_epoch c hc
      simp only at he
      omega
    · intro c st e
      simp at e
    · intro _ _
      rfl
    · intro c st e
      simp at e
  | authorized b =>
    constructor
    · exact h2.cut_view
    · exact h2.local_view
    · exact h2.head_receipt
    · intro h' hh
      rcases hh with rfl | hb
      · exact h2.chain s.hosted (Or.inl rfl)
      · exact h2.chain h' (Or.inr hb)
    · exact h2.cut_origin
    · exact h2.pending_epoch
    · exact h2.open_is_pending
    · exact h2.pending_ready
    · exact h2.idle_current
    · exact h2.pending_head
  | replay table hsub =>
    constructor
    · exact h2.cut_view
    · exact h2.local_view
    · exact h2.head_receipt
    · intro h' hh
      rcases hh with rfl | hb
      · exact h2.chain s.hosted (Or.inl rfl)
      · exact h2.chain h' (Or.inr hb)
    · exact h2.cut_origin
    · exact h2.pending_epoch
    · exact h2.open_is_pending
    · exact h2.pending_ready
    · exact h2.idle_current
    · exact h2.pending_head
  | checkpoint =>
    constructor
    · exact h2.cut_view
    · exact h2.local_view
    · exact h2.head_receipt
    · intro h' hh
      rcases hh with rfl | hb
      · exact h2.chain s.hosted (Or.inl rfl)
      · rcases List.mem_append.mp hb with hb | hb
        · exact h2.chain h' (Or.inr hb)
        · simp only [List.mem_singleton] at hb
          exact hb ▸ h2.chain s.hosted (Or.inl rfl)
    · exact h2.cut_origin
    · exact h2.pending_epoch
    · exact h2.open_is_pending
    · exact h2.pending_ready
    · exact h2.idle_current
    · exact h2.pending_head
  | rollback b hb =>
    have hfresh : ∀ c ∈ s.cuts, c.epoch < s.nextEpoch := fun c hc =>
      Nat.lt_of_le_of_lt (Nat.le_trans (h.cut_epoch c hc) h.local_epoch) h.epoch_fresh
    have hlocal : s.localEpoch < s.nextEpoch := Nat.lt_of_le_of_lt h.local_epoch h.epoch_fresh
    constructor
    · intro c hc he
      have := hfresh c hc
      simp only at he
      omega
    · intro he
      simp only at he
      omega
    · intro r hr he
      have := hfresh r.cut (h.committed_cut r hr)
      simp only at he
      omega
    · intro h' hh
      rcases hh with rfl | hb'
      · exact h2.chain b (Or.inr hb)
      · exact h2.chain h' (Or.inr hb')
    · exact h2.cut_origin
    · exact h2.pending_epoch
    · intro c hc he
      have := hfresh c hc
      simp only at he
      omega
    · intro c st e he
      have := hfresh c (h.pending_mem c st e)
      simp only at he
      omega
    · intro _ he
      simp only at he
      omega
    · intro c st e he
      have := hfresh c (h.pending_mem c st e)
      simp only at he
      omega

/-- Every sequence of primitive updates preserves both invariants. -/
theorem inv2_prims {s s' : State} (h : Inv s) (h2 : Inv2 s) (p : Prims s s') : Inv2 s' := by
  induction p with
  | refl => exact h2
  | tail p₁ p₂ ih => exact inv2_prim (inv_prims h p₁) ih p₂

/-- Every run of the reference protocol preserves the second invariant. -/
theorem inv2_run {s : State} (h : Inv s) (h2 : Inv2 s) (ls : List Label) :
    Inv2 (run .reference s ls) := by
  induction ls generalizing s with
  | nil => exact h2
  | cons l ls ih => exact ih (inv_step h l) (inv2_prims h h2 (step_prims h l))

/-- Every reachable state satisfies the second invariant. -/
theorem inv2_reachable {s : State} (h : Reachable s) : Inv2 s := by
  obtain ⟨ls, rfl⟩ := h
  exact inv2_run inv_init inv2_init ls

/-- The `PREVIOUS` law. In every reachable state the authority's receipts form a
chain: each receipt's `PREVIOUS` basis is the tree of the snapshot committed
just before it, the first one's is the workspace origin, and every receipt's
`ORIGIN` basis is the workspace origin. -/
theorem previous_is_last_committed {s : State} (h : Reachable s) :
    Chained s.origin s.hosted.receipts ∧
      s.hosted.root = headTree s.origin s.hosted.receipts ∧
      s.hosted.cursor = s.hosted.receipts.length ∧
      ∀ r ∈ s.hosted.receipts, r.cut.origin = s.origin := by
  have hi := inv_reachable h
  have h2 := inv2_reachable h
  obtain ⟨ch, hroot, hcur, hmem⟩ := h2.chain s.hosted (Or.inl rfl)
  exact ⟨ch, hroot, hcur, fun r hr => h2.cut_origin _ (hi.committed_cut r (hmem r hr))⟩

/-- The unfinished cut is never stuck. If it addresses the current epoch it is
either committed already, so a retry replays its receipt, or it expects exactly
the authority's cursor version, so sending it commits it. -/
theorem pending_cut_is_ready {s : State} (h : Reachable s) {c : Cut} {st : Stage}
    (hp : s.pending = some (c, st)) (he : c.epoch = s.hosted.epoch) :
    (∃ r ∈ s.committed, r.cut = c) ∨ c.previousVersion = s.hosted.cursor :=
  (inv2_reachable h).pending_ready c st hp he

/-! ## A cut survives a power cycle -/

/-- Facts about durability of the workspace journal in the reference protocol. -/
structure Inv3 (s : State) : Prop where
  /-- The durable revision is never ahead of the live one. -/
  durable_le : s.durableRevision ≤ s.revision
  /-- When nothing is unsynced the durable tree is the live tree. -/
  durable_eq : s.durableRevision = s.revision → s.durableTree = s.tree
  /-- Everything a cut captured is durable. -/
  cut_durable : ∀ c ∈ s.cuts,
    c.revision ≤ s.durableRevision ∧ (c.revision = s.durableRevision → c.tree = s.durableTree)
  /-- Two cuts at the same workspace revision captured the same tree. -/
  revision_tree : ∀ c₁ ∈ s.cuts, ∀ c₂ ∈ s.cuts, c₁.revision = c₂.revision → c₁.tree = c₂.tree

/-- The initial state satisfies the durability invariant. -/
theorem inv3_init : Inv3 init := by
  constructor <;> simp [init]

/-- A change that leaves the journal and the cuts alone preserves the durability invariant. -/
theorem inv3_frame {s s' : State} (h : Inv3 s) (hcuts : s'.cuts = s.cuts)
    (htree : s'.tree = s.tree) (hrev : s'.revision = s.revision)
    (hdt : s'.durableTree = s.durableTree) (hdr : s'.durableRevision = s.durableRevision) :
    Inv3 s' := by
  constructor
  · simpa [hdr, hrev] using h.durable_le
  · simpa [hdr, hrev, hdt, htree] using h.durable_eq
  · simpa [hcuts, hdr, hdt] using h.cut_durable
  · simpa [hcuts] using h.revision_tree

/-- Every primitive update preserves the durability invariant. -/
theorem inv3_prim {s s' : State} (h : Inv3 s) (p : Prim s s') : Inv3 s' := by
  cases p with
  | write t =>
    constructor
    · have := h.durable_le
      simp only
      omega
    · intro e
      have := h.durable_le
      simp only at e
      omega
    · exact h.cut_durable
    · exact h.revision_tree
  | sync =>
    constructor
    · exact Nat.le_refl _
    · intro _
      rfl
    · intro c hc
      obtain ⟨h₁, h₂⟩ := h.cut_durable c hc
      have h₃ := h.durable_le
      refine ⟨Nat.le_trans h₁ h₃, fun e => ?_⟩
      simp only at e
      have e₁ : c.revision = s.durableRevision := by omega
      have e₂ : s.durableRevision = s.revision := by omega
      rw [h₂ e₁]
      exact h.durable_eq e₂
    · exact h.revision_tree
  | crash =>
    constructor
    · exact Nat.le_refl _
    · intro _
      rfl
    · exact h.cut_durable
    · exact h.revision_tree
  | takeCut q o hq hp =>
    have old : ∀ c ∈ s.cuts, c.revision ≤ s.revision ∧ (c.revision = s.revision → c.tree = s.tree) := by
      intro c hc
      obtain ⟨h₁, h₂⟩ := h.cut_durable c hc
      have h₃ := h.durable_le
      refine ⟨Nat.le_trans h₁ h₃, fun e => ?_⟩
      have e₁ : c.revision = s.durableRevision := by omega
      have e₂ : s.durableRevision = s.revision := by omega
      rw [h₂ e₁]
      exact h.durable_eq e₂
    constructor
    · simp [takeCut]
    · intro _
      simp [takeCut]
    · intro c hc
      simp only [takeCut, List.mem_cons, Config.reference_syncAtCut, ite_true] at hc ⊢
      rcases hc with rfl | hc
      · exact ⟨Nat.le_refl _, fun _ => rfl⟩
      · exact old c hc
    · intro c₁ h₁ c₂ h₂ e
      simp only [takeCut, List.mem_cons] at h₁ h₂
      rcases h₁ with rfl | h₁ <;> rcases h₂ with rfl | h₂
      · rfl
      · exact ((old c₂ h₂).2 e.symm).symm
      · exact (old c₁ h₁).2 e
      · exact h.revision_tree c₁ h₁ c₂ h₂ e
  | loseHost => exact inv3_frame h rfl rfl rfl rfl rfl
  | stage c st st' hp => exact inv3_frame h rfl rfl rfl rfl rfl
  | markSent c st hp => exact inv3_frame h rfl rfl rfl rfl rfl
  | install c hc he hv ha hl => exact inv3_frame h rfl rfl rfl rfl rfl
  | reconcile c st r hp hr hcut => exact inv3_frame h rfl rfl rfl rfl rfl
  | resync hne => exact inv3_frame h rfl rfl rfl rfl rfl
  | authorized b => exact inv3_frame h rfl rfl rfl rfl rfl
  | replay table hsub => exact inv3_frame h rfl rfl rfl rfl rfl
  | checkpoint => exact inv3_frame h rfl rfl rfl rfl rfl
  | rollback b hb => exact inv3_frame h rfl rfl rfl rfl rfl

/-- Every sequence of primitive updates preserves the durability invariant. -/
theorem inv3_prims {s s' : State} (h : Inv3 s) (p : Prims s s') : Inv3 s' := by
  induction p with
  | refl => exact h
  | tail _ p₂ ih => exact inv3_prim ih p₂

/-- Every reachable state satisfies the durability invariant. -/
theorem inv3_reachable {s : State} (h : Reachable s) : Inv3 s := by
  obtain ⟨ls, rfl⟩ := h
  suffices ∀ (ls : List Label) (s : State), Inv s → Inv3 s → Inv3 (run .reference s ls) from
    this ls init inv_init inv3_init
  intro ls
  induction ls with
  | nil => intro s _ h3; exact h3
  | cons l ls ih =>
    intro s hi h3
    exact ih _ (inv_step hi l) (inv3_prims h3 (step_prims hi l))

/-- A workspace revision names one captured tree: two cuts at the same revision
captured the same tree, and no restart loses anything a cut captured. -/
theorem revision_names_one_tree {s : State} (h : Reachable s) {c₁ c₂ : Cut}
    (h₁ : c₁ ∈ s.cuts) (h₂ : c₂ ∈ s.cuts) (e : c₁.revision = c₂.revision) :
    c₁.tree = c₂.tree ∧ c₁.revision ≤ s.durableRevision :=
  ⟨(inv3_reachable h).revision_tree c₁ h₁ c₂ h₂ e, ((inv3_reachable h).cut_durable c₁ h₁).1⟩

/-! ## A request ID is bound to its request -/

/-- A repeated request ID with different options is refused by the workspace and
changes nothing. -/
theorem changed_options_refused_locally (s : State) (q o : Nat) (c : Cut) (ha : s.alive = true)
    (hq : findCut s.cuts q = some c) (ho : c.options ≠ o) :
    step .reference s (.snapshot q o) = (s, .keyReuse) := by
  simp [step, ha, hq, ho]

/-- A request ID that the authority has recorded and that arrives again with
different options is never answered with a receipt and changes nothing. -/
theorem changed_options_refused_by_authority {s : State} (h : Reachable s) (i o : Nat) :
    (step .reference s (.reuse i o)).1 = s ∧ ∀ r, (step .reference s (.reuse i o)).2 ≠ .ok r :=
  reuse_cases (inv_reachable h) i o

/-- Every receipt the authority answers finalizes exactly the cut that was sent. -/
theorem receipt_is_for_cut_sent {s : State} (h : Reachable s) {c : Cut} {r : Receipt}
    (hok : (finalize .reference s c).2 = .ok r) : r.cut = c :=
  (finalize_ok_committed (inv_reachable h) hok).2

/-! ## What does not identify a cut -/

/-- Three snapshots of one unchanged workspace, each delivered. -/
def noopSnapshots : List Label :=
  [ .write 1, .snapshot 1 0, .upload, .issueSeal, .commit true, .snapshot 2 0, .upload, .issueSeal,
    .commit true, .snapshot 3 0, .upload, .issueSeal, .commit true ]

/-- The tree, both bases, the options and the workspace revision together do
not identify a cut. After three snapshots of an unchanged workspace, the second
and third receipts agree on all of them and still finalize different cuts,
with different sequence numbers and cursor versions. A receipt identifies its
cut only through the sequence number or the cursor version it carries. -/
theorem revision_does_not_identify_cut :
    ∃ s, Reachable s ∧ ∃ r₁ ∈ s.committed, ∃ r₂ ∈ s.committed,
      r₁.cut.tree = r₂.cut.tree ∧ r₁.cut.origin = r₂.cut.origin ∧
        r₁.cut.previous = r₂.cut.previous ∧ r₁.cut.revision = r₂.cut.revision ∧
        r₁.cut.options = r₂.cut.options ∧ r₁.cut.epoch = r₂.cut.epoch ∧
        r₁.cut.cutSeq ≠ r₂.cut.cutSeq ∧ r₁.cursor ≠ r₂.cursor := by
  refine ⟨run .reference init noopSnapshots, ⟨noopSnapshots, rfl⟩, ?_⟩
  refine ⟨⟨⟨3, 0, 0, 2, 1, 1, 0, 1, 2⟩, 3, 2⟩, by decide, ⟨⟨2, 0, 0, 1, 1, 1, 0, 1, 1⟩, 2, 1⟩, by decide, ?_⟩
  decide

end CasSnapshot
