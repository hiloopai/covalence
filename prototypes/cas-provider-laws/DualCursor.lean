import SnapshotLaws

/-!
# Workspace and hosted cursors

One workspace starts with both cursors at its origin. A cut freezes the live
tree and local predecessor. Hosted finalization moves only the hosted cursor;
the local cursor moves when the workspace commits that receipt. The `.unacked`
phase is global: the workspace still sees a pending cut until it learns and
commits the receipt. A crash/reopen is a stutter here: each modeled write is
synced, and the cut, authority commit and local acknowledgement are durable
boundaries. `CasSnapshot` separately models unsynced writes and epoch changes.

The model assumes one writer, one epoch, authorization, live replay records,
and a valid seal when calling finalize. Numbers name trees, not serialized
bytes. Local snapshots are atomic at this abstraction. The mixed-mode arm is
a counterexample configuration, not an offline promotion protocol.
-/

namespace CasDualCursor

/-- Durability of a snapshot or the mode of a workspace adapter. -/
inductive Mode where
  /-- Only the local journal commits the snapshot. -/
  | local
  /-- The hosted authority commits before local acknowledgement. -/
  | hosted
deriving DecidableEq, Repr

/-- The previous tree and its generation within one epoch. -/
structure Cursor where
  /-- The number of commits on this cursor. -/
  generation : Nat := 0
  /-- The previous tree, initially the origin. -/
  tree : Nat := 0
deriving DecidableEq, Repr

/-- The values frozen by one request. -/
structure Cut where
  /-- Request ID scoped to this workspace. -/
  request : Nat
  /-- Logical cut rank; not a wire identifier. -/
  rank : Nat
  /-- Requested durability. -/
  durability : Mode
  /-- Workspace revision at the barrier. -/
  revision : Nat
  /-- Workspace cursor at the barrier. -/
  previous : Cursor
  /-- Result tree at the barrier. -/
  tree : Nat
deriving DecidableEq, Repr

/-- The cursor installed when this cut is committed. -/
def Cut.next (cut : Cut) : Cursor := ⟨cut.previous.generation + 1, cut.tree⟩

/-- The exact result replayed for a committed request. -/
structure Receipt where
  /-- The cut finalized by this receipt. -/
  cut : Cut
  /-- An opaque commit identity, allocated once. -/
  stamp : Nat
deriving DecidableEq, Repr

/-- The single pending cut viewed across both persistence domains. -/
inductive Phase where
  /-- The workspace can freeze a new cut. -/
  | ready
  /-- A cut is durable locally but not committed by the authority. -/
  | frozen (cut : Cut)
  /-- The authority committed; the local journal has not acknowledged. -/
  | unacked (receipt : Receipt)
deriving DecidableEq, Repr

/-- The pending cut as visible to the journal. -/
def Phase.pending : Phase → Option Cut
  | .ready => none
  | .frozen cut => some cut
  | .unacked receipt => some receipt.cut

/-- Durable model state at both boundaries. -/
structure State where
  /-- The local workspace cursor. -/
  localCursor : Cursor := {}
  /-- The hosted authority cursor. -/
  hostedCursor : Cursor := {}
  /-- The current tree including successor writes. -/
  live : Nat := 0
  /-- The current workspace revision. -/
  revision : Nat := 0
  /-- Rank allocated to the next cut. -/
  nextRank : Nat := 1
  /-- The durable stage of the pending cut. -/
  phase : Phase := .ready
  /-- Local receipt results, including acknowledged hosted cuts. -/
  localResults : List (Nat × Receipt) := []
  /-- Committed hosted receipt results. -/
  hostedResults : List (Nat × Receipt) := []
deriving DecidableEq, Repr

/-- A fresh workspace at origin tree zero with no prior snapshots. -/
def init : State := {}

/-- The adapter's workspace mode and whether it unsafely permits mixing. -/
structure Config where
  /-- The configured mode of the workspace. -/
  mode : Mode := .hosted
  /-- Disable the hosted-only check for the counterexample. -/
  allowMixed : Bool := false
deriving DecidableEq, Repr

/-- The hosted-only adapter. -/
def hostedOnly : Config := {}

/-- An operation at one of the two persistence boundaries. -/
inductive Op where
  /-- A completed, synced edit. -/
  | write (value : Nat)
  /-- Freeze a cut, atomically committing it if local. -/
  | freeze (request : Nat) (durability : Mode)
  /-- Send the pending cut to the authority without acknowledging it locally. -/
  | finalize (request : Nat)
  /-- Repeat the same hosted intent, retaining the original receipt. -/
  | retry (request : Nat)
  /-- Persist a known hosted receipt in the journal. -/
  | ack (request : Nat)
  /-- Crash and reopen the journal at the modeled durable boundary. -/
  | crash
deriving DecidableEq, Repr

/-- The outcome of a model operation. -/
inductive Outcome where
  /-- The live tree was edited. -/
  | written
  /-- A pending cut exists. -/
  | frozen
  /-- The local snapshot was committed. -/
  | localCommitted (receipt : Receipt)
  /-- The hosted snapshot was committed. -/
  | hostedCommitted (receipt : Receipt)
  /-- An existing receipt was returned without a new commit. -/
  | replayed (receipt : Receipt)
  /-- The journal acknowledged the hosted receipt. -/
  | acknowledged (receipt : Receipt)
  /-- Durable state survived a reopen. -/
  | reopened
  /-- A different cut is still pending. -/
  | busy
  /-- The adapter refuses snapshots of the requested durability. -/
  | modeDenied
  /-- The authority has a different predecessor. -/
  | cursorConflict
  /-- The requested cut or receipt is not available. -/
  | missing
  /-- The request was used with a different durability. -/
  | requestMismatch
deriving DecidableEq, Repr

/-- Freeze from the local cursor, leaving hosted state untouched. -/
def newCut (state : State) (request : Nat) (mode : Mode) : State × Outcome :=
  let cut : Cut := ⟨request, state.nextRank, mode, state.revision, state.localCursor, state.live⟩
  let advanced := { state with nextRank := state.nextRank + 1 }
  match mode with
  | .hosted => ({ advanced with phase := .frozen cut }, .frozen)
  | .local =>
    let receipt : Receipt := ⟨cut, cut.rank⟩
    ({ advanced with
        localCursor := cut.next
        localResults := (request, receipt) :: state.localResults }, .localCommitted receipt)

/-- Locate or freeze a request, after checking the adapter mode. -/
def freeze (config : Config) (state : State) (request : Nat) (mode : Mode) : State × Outcome :=
  if mode ≠ config.mode ∧ config.allowMixed = false then (state, .modeDenied)
  else
    match CasSnapshot.lookup state.localResults request with
    | some receipt =>
      if receipt.cut.durability = mode then (state, .replayed receipt) else (state, .requestMismatch)
    | none =>
      match state.phase.pending with
      | some cut =>
        if cut.request ≠ request then (state, .busy)
        else if cut.durability ≠ mode then (state, .requestMismatch)
        else (state, .frozen)
      | none => newCut state request mode

/-- Check replay before the pending cut's expected predecessor. -/
def finalize (state : State) (request : Nat) : State × Outcome :=
  match CasSnapshot.lookup state.hostedResults request with
  | some receipt => (state, .replayed receipt)
  | none =>
    match state.phase with
    | .frozen cut =>
      if cut.request ≠ request then (state, .missing)
      else if cut.previous ≠ state.hostedCursor then (state, .cursorConflict)
      else
        let receipt : Receipt := ⟨cut, cut.rank⟩
        ({ state with
            hostedCursor := cut.next
            phase := .unacked receipt
            hostedResults := (request, receipt) :: state.hostedResults }, .hostedCommitted receipt)
    | _ => (state, .missing)

/-- Fold a known hosted receipt into the workspace without a new hosted commit. -/
def acknowledge (state : State) (request : Nat) : State × Outcome :=
  match CasSnapshot.lookup state.localResults request with
  | some receipt =>
    if receipt.cut.durability = .hosted then (state, .replayed receipt) else (state, .missing)
  | none =>
    match state.phase with
    | .unacked receipt =>
      if receipt.cut.request = request then
        ({ state with
            localCursor := receipt.cut.next
            phase := .ready
            localResults := (request, receipt) :: state.localResults }, .acknowledged receipt)
      else (state, .missing)
    | _ => (state, .missing)

/-- Execute one operation. -/
def step (config : Config) (state : State) : Op → State × Outcome
  | .write value => ({ state with live := value, revision := state.revision + 1 }, .written)
  | .freeze request mode => freeze config state request mode
  | .finalize request | .retry request => finalize state request
  | .ack request => acknowledge state request
  | .crash => (state, .reopened)

/-- Execute a trace from a given state. -/
def run (config : Config) (state : State) (ops : List Op) : State :=
  ops.foldl (fun current op => (step config current op).1) state

/-- The cursors agree before finalize, and only the pending receipt accounts for a gap. -/
def Aligned (state : State) : Prop :=
  match state.phase with
  | .ready => state.localCursor = state.hostedCursor
  | .frozen cut => cut.previous = state.localCursor ∧ state.localCursor = state.hostedCursor
  | .unacked receipt => receipt.cut.previous = state.localCursor ∧ state.hostedCursor = receipt.cut.next

/-- With the mode guard, any new cut is hosted and preserves cursor alignment. -/
theorem freeze_preserves_alignment (state : State) (request : Nat) (mode : Mode)
    (aligned : Aligned state) : Aligned (freeze hostedOnly state request mode).1 := by
  cases mode with
  | «local» => simpa [freeze, hostedOnly] using aligned
  | hosted =>
    simp only [freeze, hostedOnly, ne_eq, not_true_eq_false, false_and, ↓reduceIte]
    split
    · split <;> exact aligned
    · cases phase : state.phase with
      | ready =>
        have equal : state.localCursor = state.hostedCursor := by
          simpa only [Aligned, phase] using aligned
        simp [Phase.pending, newCut, Aligned, equal]
      | frozen cut =>
        simp only [Phase.pending]
        split
        · exact aligned
        · split <;> exact aligned
      | unacked receipt =>
        simp only [Phase.pending]
        split
        · exact aligned
        · split <;> exact aligned

/-- Finalize either preserves alignment or creates exactly the modeled unacked gap. -/
theorem finalize_preserves_alignment (state : State) (request : Nat) (aligned : Aligned state) :
    Aligned (finalize state request).1 := by
  unfold finalize
  split
  · exact aligned
  · split
    next cut phase =>
      split
      · exact aligned
      · split
        · exact aligned
        · simp only [Aligned, phase] at aligned
          exact ⟨aligned.1, rfl⟩
    all_goals exact aligned

/-- Acknowledging the pending receipt restores cursor equality. -/
theorem acknowledge_preserves_alignment (state : State) (request : Nat) (aligned : Aligned state) :
    Aligned (acknowledge state request).1 := by
  unfold acknowledge
  split
  · split <;> exact aligned
  · split
    next receipt phase =>
      split
      · simp only [Aligned, phase] at aligned
        exact aligned.2.symm
      · exact aligned
    all_goals exact aligned

/-- Every hosted-only operation preserves the two-cursor invariant. -/
theorem step_preserves_alignment (state : State) (op : Op) (aligned : Aligned state) :
    Aligned (step hostedOnly state op).1 := by
  cases op with
  | write => cases phase : state.phase <;> simpa [step, Aligned, phase] using aligned
  | freeze => exact freeze_preserves_alignment _ _ _ aligned
  | finalize | retry => exact finalize_preserves_alignment _ _ aligned
  | ack => exact acknowledge_preserves_alignment _ _ aligned
  | crash => exact aligned

/-- Every hosted-only trace from the shared origin preserves cursor alignment. -/
theorem hosted_only_alignment (ops : List Op) : Aligned (run hostedOnly init ops) := by
  have preserve (state : State) (aligned : Aligned state) : Aligned (run hostedOnly state ops) := by
    induction ops generalizing state with
    | nil => exact aligned
    | cons op rest ih => exact ih _ (step_preserves_alignment _ op aligned)
  exact preserve init rfl

/-- An unreconciled hosted receipt accounts for exactly one extra hosted generation. -/
theorem unacked_gap (ops : List Op) (receipt : Receipt)
    (pending : (run hostedOnly init ops).phase = .unacked receipt) :
    (run hostedOnly init ops).hostedCursor.generation =
      (run hostedOnly init ops).localCursor.generation + 1 := by
  have aligned := hosted_only_alignment ops
  simp only [Aligned, pending] at aligned
  simp [aligned.2, Cut.next, aligned.1]

/-- Every recorded hosted receipt survives a later transition. -/
theorem step_preserves_record (config : Config) (state : State) (op : Op) (key : Nat)
    (receipt : Receipt) (recorded : CasSnapshot.lookup state.hostedResults key = some receipt) :
    CasSnapshot.lookup (step config state op).1.hostedResults key = some receipt := by
  cases op with
  | write | crash => exact recorded
  | freeze request mode =>
    simp only [step]
    unfold freeze
    split
    · exact recorded
    · split
      · split <;> exact recorded
      · split
        · split
          · exact recorded
          · split <;> exact recorded
        · cases mode <;> exact recorded
  | ack request =>
    simp only [step]
    unfold acknowledge
    split
    · split <;> exact recorded
    · split
      next result phase => split <;> exact recorded
      all_goals exact recorded
  | finalize request | retry request =>
    simp only [step]
    unfold finalize
    split
    · exact recorded
    next absent =>
      split
      next cut phase =>
        split
        · exact recorded
        · split
          · exact recorded
          · have different : key ≠ request := by
              intro equal
              rw [equal, absent] at recorded
              contradiction
            simpa [CasSnapshot.lookup, different] using recorded
      all_goals exact recorded

/-- Later cuts and local reopen cannot replace a live hosted replay record. -/
theorem history_preserves_record (config : Config) (state : State) (ops : List Op) (key : Nat)
    (receipt : Receipt) (recorded : CasSnapshot.lookup state.hostedResults key = some receipt) :
    CasSnapshot.lookup (run config state ops).hostedResults key = some receipt := by
  induction ops generalizing state with
  | nil => exact recorded
  | cons op rest ih => exact ih _ (step_preserves_record config state op key receipt recorded)

/-- A duplicate finalization returns the exact recorded receipt and changes neither cursor. -/
theorem retry_recorded (state : State) (config : Config) (request : Nat) (receipt : Receipt)
    (recorded : CasSnapshot.lookup state.hostedResults request = some receipt) :
    step config state (.retry request) = (state, .replayed receipt) := by
  simp [step, finalize, recorded]

/-- A freshly committed result is recorded atomically with its cursor. -/
theorem committed_is_recorded (state : State) (request : Nat) (receipt : Receipt)
    (committed : (finalize state request).2 = .hostedCommitted receipt) :
    CasSnapshot.lookup (finalize state request).1.hostedResults request = some receipt := by
  cases existing : CasSnapshot.lookup state.hostedResults request with
  | some replay => simp [finalize, existing] at committed
  | none =>
    cases phase : state.phase with
    | ready | unacked => simp [finalize, existing, phase] at committed
    | frozen cut =>
      by_cases sameRequest : cut.request = request
      · by_cases sameCursor : cut.previous = state.hostedCursor
        · simp [finalize, existing, phase, sameRequest, sameCursor] at committed
          simp [finalize, existing, phase, sameRequest, sameCursor, CasSnapshot.lookup, ← committed]
        · simp [finalize, existing, phase, sameRequest, sameCursor] at committed
      · simp [finalize, existing, phase, sameRequest] at committed

/-- Losing the first answer and reopening still returns the committed receipt. -/
theorem lost_ack_reopen_retry (state : State) (config : Config) (request : Nat) (receipt : Receipt)
    (committed : (finalize state request).2 = .hostedCommitted receipt) :
    step config (step config (finalize state request).1 .crash).1 (.retry request) =
      ((finalize state request).1, .replayed receipt) :=
  retry_recorded _ _ _ _ (committed_is_recorded _ _ _ committed)

/-- A lost acknowledgement is recoverable even after other snapshots commit. -/
theorem lost_ack_retry_after_history (state : State) (config : Config) (request : Nat)
    (receipt : Receipt) (ops : List Op)
    (committed : (finalize state request).2 = .hostedCommitted receipt) :
    let later := run config (finalize state request).1 ops
    step config later (.retry request) = (later, .replayed receipt) :=
  retry_recorded _ _ _ _ (history_preserves_record _ _ _ _ _ (committed_is_recorded _ _ _ committed))

/-- Committing locally in a hosted lineage advances only the local cursor. -/
theorem mixed_cursors_diverge :
    (run ⟨.hosted, true⟩ init [.freeze 1 .local]).localCursor ≠
      (run ⟨.hosted, true⟩ init [.freeze 1 .local]).hostedCursor := by decide

/-- Even a local no-op creates a generation gap and blocks the next hosted cut. -/
theorem mixed_noop_blocks_hosted :
    (step ⟨.hosted, true⟩ (run ⟨.hosted, true⟩ init [.freeze 1 .local, .freeze 2 .hosted])
      (.finalize 2)).2 = .cursorConflict := by decide

end CasDualCursor
