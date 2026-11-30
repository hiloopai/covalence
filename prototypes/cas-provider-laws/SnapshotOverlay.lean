import FsDeltaLaws
import SnapshotLaws

/-!
# Receipts, overlays and replay

`SnapshotLaws` treats trees as opaque numbers. This file interprets them as
path trees of `FsDeltaLaws` and states what a receipt's two overlays mean:
both are differences to the receipt's one tree, taken at one cut, and the
chain of `PREVIOUS` overlays replays from the workspace origin to the tree the
authority holds. So the three ways to recover a snapshot agree: mount the full
tree, replay the `ORIGIN` overlay on the origin, or replay every `PREVIOUS`
overlay in commit order.

The interpretation `view` is arbitrary. Any naming of trees works, as long as
equal numbers denote equal trees.
-/

namespace CasSnapshot

open FsDelta

variable {Path Entry : Type} [DecidableEq Entry]

/-- The `ORIGIN` overlay of a receipt: the difference from the workspace origin
to the receipt's tree. -/
def originOverlay (view : Nat → PathView Path Entry) (r : Receipt) : Writes Path Entry :=
  between (view r.cut.origin) (view r.cut.tree)

/-- The `PREVIOUS` overlay of a receipt: the difference from its recorded
previous snapshot to the receipt's tree. -/
def previousOverlay (view : Nat → PathView Path Entry) (r : Receipt) : Writes Path Entry :=
  between (view r.cut.previous) (view r.cut.tree)

/-- Replay a list of overlays in order. -/
def replayAll (basis : PathView Path Entry) (overlays : List (Writes Path Entry)) : PathView Path Entry :=
  overlays.foldl materialize basis

/-- Both overlays of a receipt replay to the receipt's one tree, each on its own
recorded basis. -/
theorem receipt_overlays_replay (view : Nat → PathView Path Entry) (r : Receipt) :
    materialize (view r.cut.origin) (originOverlay view r) = view r.cut.tree ∧
      materialize (view r.cut.previous) (previousOverlay view r) = view r.cut.tree :=
  ⟨reconstruct _ _, reconstruct _ _⟩

/-- Replaying the `PREVIOUS` overlays of a chained history, oldest first, from
the origin gives the tree of the newest receipt. -/
theorem replay_chain (view : Nat → PathView Path Entry) (origin : Nat) (receipts : List Receipt)
    (h : Chained origin receipts) :
    replayAll (view origin) (receipts.reverse.map (previousOverlay view)) =
      view (headTree origin receipts) := by
  induction receipts with
  | nil => rfl
  | cons r rest ih =>
    obtain ⟨hprev, hrest⟩ := h
    simp only [List.reverse_cons, List.map_append, List.map_cons, List.map_nil, replayAll,
      List.foldl_append, List.foldl_cons, List.foldl_nil]
    have := ih hrest
    simp only [replayAll] at this
    rw [this, previousOverlay, hprev]
    exact reconstruct _ _

/-- The three recovery paths agree. In every reachable state, replaying every
`PREVIOUS` overlay in commit order from the workspace origin gives the tree the
authority holds, and so does replaying the newest receipt's `ORIGIN` overlay on
the origin. -/
theorem recovery_paths_agree (view : Nat → PathView Path Entry) {s : State} (h : Reachable s) :
    replayAll (view s.origin) (s.hosted.receipts.reverse.map (previousOverlay view)) =
        view s.hosted.root ∧
      ∀ r rest, s.hosted.receipts = r :: rest →
        materialize (view s.origin) (originOverlay view r) = view s.hosted.root := by
  obtain ⟨hchain, hroot, _, horigin⟩ := previous_is_last_committed h
  refine ⟨by rw [hroot]; exact replay_chain view s.origin _ hchain, ?_⟩
  intro r rest e
  have ho : r.cut.origin = s.origin := horigin r (by rw [e]; exact List.mem_cons_self)
  rw [hroot, e, originOverlay, ho]
  exact reconstruct _ _

end CasSnapshot
