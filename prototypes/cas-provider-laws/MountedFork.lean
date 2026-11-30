/-! # Durable fork effects, at the broker's replay key

One cell per (tenant, parent mount, FORK, request ID). A live grant and fence,
an admitted destination and fresh child allocation are caller-side premises.
The cell keeps a content-bound basis selector and a destination, not a ticket
or fd. `expired` abstracts collection plus the durable request-time floor.
-/
namespace MountedFork

abbrev WorkspaceId := BitVec 128
structure Key where
  tenant : WorkspaceId
  parent : WorkspaceId
  request : BitVec 128
  deriving DecidableEq

inductive Basis where | tree (cid : Nat) | receipt (id : BitVec 128) | current
  deriving DecidableEq
structure Input where
  basis : Basis
  destination : Nat
  deriving DecidableEq

inductive Phase where | intent | installed | committed deriving DecidableEq
inductive Cell where
  | vacant | bound (input : Input) (child : WorkspaceId) (phase : Phase) | expired
  deriving DecidableEq

inductive Op where
  | request (input : Input) (fresh : WorkspaceId)
  | ensureChild | saveOutcome | crash | expire
inductive Reply where | pending | child (id : WorkspaceId) | mismatch | timeout | invalid
  deriving DecidableEq, Repr

def step (parent : WorkspaceId) (s : Cell) : Op → Cell × Reply
  | .request i c => match s with
    | .vacant => if c = 0 ∨ c = parent then (s,.invalid) else (.bound i c .intent,.pending)
    | .bound j existing ph => if i ≠ j then (s,.mismatch) else
        (s, if ph = .committed then .child existing else .pending)
    | .expired => (s,.timeout)
  | .ensureChild => match s with
    | .bound i c .intent => (.bound i c .installed,.pending) | _ => (s,.pending)
  | .saveOutcome => match s with
    | .bound i c .installed => (.bound i c .committed,.pending) | _ => (s,.pending)
  | .crash => (s,.pending)
  | .expire => (.expired,.timeout)

/-- A crash between child creation and saving its outcome cannot select a
second child. Expiry can end replay but never vacates a previously used ID. -/
def Bound (i : Input) (c : WorkspaceId) : Cell → Prop
  | .bound j d _ => j = i ∧ d = c | .expired => True | .vacant => False

theorem bound_step (p : WorkspaceId) (s : Cell) (o : Op) (h : Bound i c s) :
    Bound i c (step p s o).1 := by
  cases s with
  | vacant => contradiction
  | expired => cases o <;> trivial
  | bound j k ph =>
    obtain ⟨rfl,rfl⟩ := h
    cases o with
    | request inp fresh => by_cases eq : inp = j <;> simp [step, Bound, eq]
    | _ => cases ph <;> simp [step, Bound]

def run (p : WorkspaceId) (s : Cell) (ops : List Op) := ops.foldl (fun t o => (step p t o).1) s

theorem bound_run (p : WorkspaceId) (s : Cell) (ops : List Op) (h : Bound i c s) :
    Bound i c (run p s ops) := by
  induction ops generalizing s with
  | nil => exact h
  | cons o os ih => exact ih _ (bound_step p s o h)

theorem returned (p : WorkspaceId) (s : Cell) (i : Input) (fresh c : WorkspaceId)
    (h : (step p s (.request i fresh)).2 = .child c) :
    s = .bound i c .committed ∧ (step p s (.request i fresh)).1 = s := by
  cases s with
  | vacant => simp only [step] at h; split at h <;> contradiction
  | expired => contradiction
  | bound j k ph =>
    by_cases eq : i = j <;> cases ph <;> simp_all [step]

/-- Arbitrarily separated successful replies for one key agree on input and
child, even if a later allocation proposal differs. -/
theorem at_most_once (p : WorkspaceId) (s : Cell) (i j : Input) (a b c d : WorkspaceId)
    (ops : List Op) (first : (step p s (.request i a)).2 = .child c)
    (later : (step p (run p (step p s (.request i a)).1 ops) (.request j b)).2 = .child d) :
    j = i ∧ d = c := by
  obtain ⟨hs, same⟩ := returned _ _ _ _ _ first
  have hb : Bound i c (step p s (.request i a)).1 := by rw [same, hs]; exact ⟨rfl,rfl⟩
  have h := bound_run p _ ops hb
  rw [(returned _ _ _ _ _ later).1] at h
  exact h

theorem changed_input (p c fresh : WorkspaceId) (i j : Input) (ph : Phase) (h : i ≠ j) :
    step p (.bound j c ph) (.request i fresh) = (.bound j c ph,.mismatch) := by simp [step,h]

/-- Operations route by all 128 bits of both workspace IDs and the request ID. -/
def route (table : Key → Cell) (k : Key) (o : Op) (atKey : Key) : Cell :=
  if atKey = k then (step k.parent (table k) o).1 else table atKey

theorem other_key (t : Key → Cell) (k other : Key) (o : Op) (h : other ≠ k) :
    route t k o other = t other := by simp [route,h]

end MountedFork
