import ModelCheck

/-! Exact-version reclamation in a versioned object store.

A physical version is one exact `(key, version id)`. Its bytes encode one logical block (CID),
fixed at upload (`obj`); the loose upload path always writes a fresh key, so a re-upload of a CID
is a new version. A registration, with its locator, binds a CID to one exact version (`reg`): a
CID has at most one, and staging installs one only for a CID that has none, otherwise reusing it.
Retention claims (refs, pins, live seals, read leases, scope claims, pending cuts) name logical
blocks, each with its own identity (`claims`), and releasing one leaves every other. Tree edges
are abstracted: a root whose closure contains `x` is a claim on `x`. A claim protects whatever
version its CID's registration currently names (`rooted`); a scope claim or pending cut may name
a block that is not registered yet, and protects nothing until it is. Retained backups list exact
versions (`backed`).

Collection moves a version `live → candidate → quarantined → verified → deleted`; `none` is
live. Every writer step that can add retention takes the shared claim fence until it commits,
and Phases 2 and 3 take it exclusively and then read, so each is one atomic transition here.
Phase 2 fences off a candidate that a claim through its registration or a backup holds, and
otherwise quarantines it and retires every registration naming it. Phase 3, at any time after
grace, returns a quarantined version that anything names or holds to live and may otherwise
verify it (the implementation re-enrolls unconfirmed quarantined versions into the next cycle).
Phase 4, `DeleteObject(Bucket, Key, VersionId)`, runs outside the fence: between Phase 3 and a
delete, any writer step may interleave. A trigger refuses any registration naming a retiring
version, so once a CID's registration is retired, its claims protect a version again only when a
fresh upload of the same CID is registered (same-CID resurrection), and the late delete removes
only the retired version.

The model assumes the authority computes `rooted` soundly from its catalogue and that
acknowledged commits are durable, including the fenced decision before each delete batch.
It models a backup as one atomic listing of exact versions. -/
namespace Reclamation

inductive Phase where
  | candidate
  | quarantined
  | verified
  | deleted
  deriving DecidableEq, Repr

structure State where
  /-- The next fresh version an upload creates. -/
  next : Nat := 0
  /-- The CID each version's bytes encode, fixed at upload. -/
  obj : Nat → Nat := fun _ => 0
  /-- The object store holds the exact version. -/
  stored : Nat → Bool := fun _ => false
  /-- Each CID's registration: the exact version it binds. -/
  reg : Nat → Option Nat := fun _ => none
  /-- The active claims, each `(claim id, CID)`. -/
  claims : List (Nat × Nat) := []
  /-- A retained backup lists the exact version. -/
  backed : Nat → Bool := fun _ => false
  /-- Each version's collection phase; `none` is live. -/
  phase : Nat → Option Phase := fun _ => none

def update {α : Type} (f : Nat → α) (v : Nat) (a : α) : Nat → α :=
  fun w => if w = v then a else f w

/-- Some claim names logical block `x`. -/
def claimed (s : State) (x : Nat) : Bool := s.claims.any (·.2 == x)

/-- The registration of `v`'s CID names exactly `v`. -/
def named (s : State) (v : Nat) : Bool := s.reg (s.obj v) == some v

/-- A claim on `v`'s CID reaches `v` through its registration. -/
def rooted (s : State) (v : Nat) : Bool := named s v && claimed s (s.obj v)

/-- A claim through a registration, or a retained backup, holds the exact version. -/
def held (s : State) (v : Nat) : Bool := rooted s v || s.backed v

/-- Whether a registration may name a version in this phase: not while it retires. -/
def bindablePhase : Option Phase → Bool
  | some .quarantined | some .verified | some .deleted => false
  | _ => true

/-- A registration may name this version: it is not retiring. The implementation's
`retention_refuse_retired_registration` trigger enforces this. -/
def bindable (s : State) (v : Nat) : Bool := bindablePhase (s.phase v)

/-- An upload of CID `x`'s bytes, to a fresh key: a fresh exact version. -/
def State.uploaded (s : State) (x : Nat) : State :=
  { s with next := s.next + 1, obj := update s.obj s.next x, stored := update s.stored s.next true }

/-- A registration binding `v`'s CID to exactly `v`. -/
def State.registered (s : State) (v : Nat) : State :=
  { s with reg := update s.reg (s.obj v) (some v) }

def State.acquired (s : State) (c x : Nat) : State := { s with claims := (c, x) :: s.claims }

/-- Releasing claim `c` on CID `x` removes that one claim. -/
def State.released (s : State) (c x : Nat) : State := { s with claims := s.claims.erase (c, x) }

def State.withBackup (s : State) (v : Nat) (b : Bool) : State :=
  { s with backed := update s.backed v b }

def State.withPhase (s : State) (v : Nat) (p : Option Phase) : State :=
  { s with phase := update s.phase v p }

/-- Phase 2 quarantines version `v` and retires every registration naming it. -/
def State.quarantined (s : State) (v : Nat) : State :=
  { s with phase := update s.phase v (some .quarantined),
           reg := fun x => if s.reg x = some v then none else s.reg x }

/-- Phase 4 removes exactly version `v`: `DeleteObject(Bucket, Key, VersionId)`. -/
def State.deleted (s : State) (v : Nat) : State :=
  { s with stored := update s.stored v false, phase := update s.phase v (some .deleted) }

/-- One transition. `register` with `refuse := false` drops the refusal of retiring versions:
the unsafe variant. -/
inductive Step (refuse : Bool) : State → State → Prop where
  | upload (s : State) (x : Nat) : Step refuse s (s.uploaded x)
  /-- Staging registers a version only for a CID with no registration; otherwise it reuses the
  existing one, which changes nothing here. -/
  | register (s : State) (v : Nat) (present : s.stored v = true)
      (unregistered : s.reg (s.obj v) = none) (allowed : refuse = false ∨ bindable s v = true) :
      Step refuse s (s.registered v)
  /-- A claim on logical block `x`, registered or not. -/
  | acquire (s : State) (c x : Nat) : Step refuse s (s.acquired c x)
  | release (s : State) (c x : Nat) : Step refuse s (s.released c x)
  | backup (s : State) (v : Nat) (present : s.stored v = true)
      (notVerified : s.phase v ≠ some .verified) (notDeleted : s.phase v ≠ some .deleted) :
      Step refuse s (s.withBackup v true)
  | expireBackup (s : State) (v : Nat) : Step refuse s (s.withBackup v false)
  /-- Phase 1. -/
  | mark (s : State) (v : Nat) (present : s.stored v = true) (live : s.phase v = none) :
      Step refuse s (s.withPhase v (some .candidate))
  /-- Phase 2, fenced: a candidate something holds again survives. -/
  | fenceOff (s : State) (v : Nat) (candidate : s.phase v = some .candidate)
      (holds : held s v = true) : Step refuse s (s.withPhase v none)
  /-- Phase 2, fenced: quarantine and retire every registration naming the version. -/
  | quarantine (s : State) (v : Nat) (candidate : s.phase v = some .candidate)
      (free : held s v = false) : Step refuse s (s.quarantined v)
  /-- Phase 3, fenced: a quarantined version anything names or holds survives. -/
  | replayKeep (s : State) (v : Nat) (quarantined : s.phase v = some .quarantined)
      (holds : (held s v || named s v) = true) : Step refuse s (s.withPhase v none)
  /-- Phase 3, fenced, at any time after grace. -/
  | verify (s : State) (v : Nat) (quarantined : s.phase v = some .quarantined)
      (free : (held s v || named s v) = false) : Step refuse s (s.withPhase v (some .verified))
  /-- Phase 4, unfenced. -/
  | delete (s : State) (v : Nat) (verified : s.phase v = some .verified) :
      Step refuse s (s.deleted v)

inductive Reachable (refuse : Bool) : State → Prop where
  | init : Reachable refuse {}
  | step {s s' : State} : Reachable refuse s → Step refuse s s' → Reachable refuse s'

/-- What the safe protocol keeps true of each exact version. -/
def Good (s : State) (v : Nat) : Prop :=
  (s.backed v = true →
    s.stored v = true ∧ s.phase v ≠ some .verified ∧ s.phase v ≠ some .deleted) ∧
  (s.phase v = some .candidate ∨ s.phase v = some .quarantined ∨ s.phase v = some .verified →
    s.stored v = true) ∧
  (s.phase v = some .deleted → s.stored v = false) ∧
  (s.next ≤ v → s.stored v = false ∧ s.phase v = none ∧ s.backed v = false)

/-- What it keeps true of each CID's registration: the version it binds encodes that CID, is
stored and is not retiring. -/
def Bound (s : State) (x : Nat) : Prop :=
  ∀ v, s.reg x = some v → s.obj v = x ∧ s.stored v = true ∧ bindable s v = true

/-- The inductive invariant. -/
def Inv (s : State) : Prop := (∀ v, Good s v) ∧ ∀ x, Bound s x

theorem update_eq {α : Type} (f : Nat → α) (v w : Nat) (a : α) :
    update f v a w = if w = v then a else f w := rfl

theorem inv_init : Inv {} :=
  ⟨fun _ => by simp [Good], fun _ _ h => by simp at h⟩

/-- A step that leaves version `w`'s fields and `next` unchanged keeps `w` `Good`. -/
theorem good_other {s s' : State} {w : Nat} (good : Good s w) (next : s'.next = s.next)
    (stored : s'.stored w = s.stored w) (backed : s'.backed w = s.backed w)
    (phase : s'.phase w = s.phase w) : Good s' w := by
  simpa [Good, next, stored, backed, phase] using good

/-- A step that changes no registration, CID or storage, and leaves every bindable version
bindable, keeps every registration `Bound`. -/
theorem bound_same {s s' : State} (bound : ∀ x, Bound s x) (reg : s'.reg = s.reg)
    (obj : s'.obj = s.obj) (stored : s'.stored = s.stored)
    (bind : ∀ v, bindable s v = true → bindable s' v = true) : ∀ x, Bound s' x := by
  intro x v h
  rw [reg] at h
  obtain ⟨o, st, b⟩ := bound x v h
  exact ⟨obj ▸ o, stored ▸ st, bind v b⟩

/-- A registration never names a retiring version. -/
theorem registered_ne {s : State} (bound : ∀ x, Bound s x) {x u v : Nat} (h : s.reg x = some u)
    (retiring : bindable s v = false) : u ≠ v := by
  intro e
  subst e
  simp [(bound x u h).2.2] at retiring

/-- Moving an uploaded version to live, or a stored one to candidate, keeps the invariant. -/
theorem inv_withPhase {s : State} (inv : Inv s) {v : Nat} {p : Option Phase}
    (live : p = none ∨ p = some .candidate ∧ s.stored v = true) (used : ¬s.next ≤ v) :
    Inv (s.withPhase v p) := by
  obtain ⟨good, bound⟩ := inv
  have bind : bindablePhase p = true := by rcases live with rfl | ⟨rfl, -⟩ <;> rfl
  refine ⟨fun w => ?_, bound_same bound rfl rfl rfl fun u b => ?_⟩
  · by_cases e : w = v
    · subst e
      have g1 := (good w).1
      clear good bound
      refine ⟨fun h => ⟨(g1 h).1, ?_, ?_⟩, fun h => ?_, fun h => ?_, fun le => absurd le used⟩
        <;> rcases live with rfl | ⟨rfl, st⟩ <;> simp_all [State.withPhase, update_eq]
    · exact good_other (good w) rfl rfl rfl (by simp [State.withPhase, update_eq, e])
  · by_cases e : u = v
    · subst e; simpa [bindable, State.withPhase, update_eq] using bind
    · simpa [bindable, State.withPhase, update_eq, e] using b

theorem inv_step {s s' : State} (inv : Inv s) (step : Step true s s') : Inv s' := by
  obtain ⟨good, bound⟩ := inv
  cases step with
  | upload x =>
    have fresh := (good s.next).2.2.2 (Nat.le_refl _)
    refine ⟨fun w => ?_, fun y v h => ?_⟩
    · by_cases e : w = s.next
      · subst e
        simp [Good, State.uploaded, update_eq, fresh.2.1, fresh.2.2]
      · obtain ⟨g1, g2, g3, g4⟩ := good w
        simp only [Good, State.uploaded, update_eq, e, ite_false]
        exact ⟨g1, g2, g3, fun le => g4 (by omega)⟩
    · obtain ⟨o, st, b⟩ := bound y v h
      have ne : v ≠ s.next := fun e => by simp [e, fresh.1] at st
      simp [State.uploaded, update_eq, ne, o, st]
      exact b
  | register v present unregistered allowed =>
    have bind : bindable s v = true := by simpa using allowed
    refine ⟨good, fun y u h => ?_⟩
    simp only [State.registered, update_eq] at h
    split at h
    · cases h
      subst y
      exact ⟨rfl, present, bind⟩
    · exact bound y u h
  | acquire => exact ⟨good, bound⟩
  | release => exact ⟨good, bound⟩
  | backup v present notVerified notDeleted =>
    refine ⟨fun w => ?_, bound⟩
    by_cases e : w = v
    · subst e
      obtain ⟨-, g2, g3, g4⟩ := good w
      refine ⟨fun _ => ⟨present, notVerified, notDeleted⟩, g2, g3, fun le => ?_⟩
      simp [(g4 le).1] at present
    · exact good_other (good w) rfl rfl (by simp [State.withBackup, update_eq, e]) rfl
  | expireBackup v =>
    refine ⟨fun w => ?_, bound⟩
    by_cases e : w = v
    · subst e
      obtain ⟨-, g2, g3, g4⟩ := good w
      exact ⟨fun h => by simp [State.withBackup, update_eq] at h, g2, g3,
        fun le => ⟨(g4 le).1, (g4 le).2.1, by simp [State.withBackup, update_eq]⟩⟩
    · exact good_other (good w) rfl rfl (by simp [State.withBackup, update_eq, e]) rfl
  | mark v present _ =>
    exact inv_withPhase ⟨good, bound⟩ (.inr ⟨rfl, present⟩) fun le => by
      simp [((good v).2.2.2 le).1] at present
  | fenceOff v candidate _ =>
    exact inv_withPhase ⟨good, bound⟩ (.inl rfl) fun le => by
      simp [((good v).2.2.2 le).2.1] at candidate
  | quarantine v candidate free =>
    have notBacked : s.backed v = false := by
      simp only [held, Bool.or_eq_false_iff] at free; exact free.2
    refine ⟨fun w => ?_, fun y u h => ?_⟩
    · by_cases e : w = v
      · subst e
        obtain ⟨-, g2, -, g4⟩ := good w
        refine ⟨fun h => by simp [State.quarantined, notBacked] at h,
          fun _ => g2 (Or.inl candidate), fun h => by simp [State.quarantined, update_eq] at h,
          fun le => ?_⟩
        simp [(g4 le).2.1] at candidate
      · exact good_other (good w) rfl rfl rfl (by simp [State.quarantined, update_eq, e])
    · simp only [State.quarantined] at h
      split at h
      · cases h
      · rename_i other
        obtain ⟨o, st, b⟩ := bound y u h
        have ne : u ≠ v := fun e => other (e ▸ h)
        exact ⟨o, st, by simpa [bindable, State.quarantined, update_eq, ne] using b⟩
  | replayKeep v quarantined _ =>
    exact inv_withPhase ⟨good, bound⟩ (.inl rfl) fun le => by
      simp [((good v).2.2.2 le).2.1] at quarantined
  | verify v quarantined free =>
    have notBacked : s.backed v = false := by
      simp only [held, Bool.or_eq_false_iff] at free; exact free.1.2
    refine ⟨fun w => ?_, bound_same bound rfl rfl rfl fun u b => ?_⟩
    · by_cases e : w = v
      · subst e
        obtain ⟨-, g2, -, g4⟩ := good w
        refine ⟨fun h => by simp [State.withPhase, notBacked] at h,
          fun _ => g2 (Or.inr (Or.inl quarantined)),
          fun h => by simp [State.withPhase, update_eq] at h, fun le => ?_⟩
        simp [(g4 le).2.1] at quarantined
      · exact good_other (good w) rfl rfl rfl (by simp [State.withPhase, update_eq, e])
    · have ne : u ≠ v := fun e => by simp [e, bindable, quarantined, bindablePhase] at b
      simpa [bindable, State.withPhase, update_eq, ne] using b
  | delete v verified =>
    have retiring : bindable s v = false := by simp [bindable, verified, bindablePhase]
    refine ⟨fun w => ?_, fun y u h => ?_⟩
    · by_cases e : w = v
      · subst e
        obtain ⟨g1, -, -, g4⟩ := good w
        have notBacked : s.backed w = false := by
          cases hb : s.backed w
          · rfl
          · exact absurd verified (g1 hb).2.1
        refine ⟨fun h => by simp [State.deleted, notBacked] at h,
          fun h => by simp [State.deleted, update_eq] at h,
          fun _ => by simp [State.deleted, update_eq], fun le => ?_⟩
        simp [(g4 le).2.1] at verified
      · exact good_other (good w) rfl (by simp [State.deleted, update_eq, e]) rfl
          (by simp [State.deleted, update_eq, e])
    · obtain ⟨o, st, b⟩ := bound y u h
      have ne := registered_ne bound h retiring
      exact ⟨o, by simpa [State.deleted, update_eq, ne] using st,
        by simpa [bindable, State.deleted, update_eq, ne] using b⟩

theorem reachable_inv {s : State} (r : Reachable true s) : Inv s := by
  induction r with
  | init => exact inv_init
  | step _ step ih => exact inv_step ih step

/-- A claim reaches a version only through the registration naming it. -/
theorem rooted_named {s : State} {v : Nat} (h : rooted s v = true) : named s v = true := by
  simp only [rooted, Bool.and_eq_true] at h
  exact h.1

/-- No live-object deletion: whatever a claim reaches through a registration, a registration
names or a retained backup lists is still physically present, through every interleaving of
writers with the four phases. -/
theorem no_live_deletion {s : State} (r : Reachable true s) (v : Nat)
    (live : (rooted s v || named s v || s.backed v) = true) : s.stored v = true := by
  obtain ⟨good, bound⟩ := reachable_inv r
  have namedStored : named s v = true → s.stored v = true := fun h =>
    (bound _ v (by simpa [named] using h)).2.1
  simp only [Bool.or_eq_true] at live
  rcases live with (rooted | named) | backed
  · exact namedStored (rooted_named rooted)
  · exact namedStored named
  · exact ((good v).1 backed).1

/-- A retiring version is never named again, so no claim can reach it. -/
theorem retiring_never_named {s : State} (r : Reachable true s) (v : Nat)
    (retiring : bindable s v = false) : named s v = false := by
  cases h : named s v
  · rfl
  · have := ((reachable_inv r).2 _ v (by simpa [named] using h)).2.2
    simp [this] at retiring

/-- With the refusal, no reachable state roots a verified version: nothing can claim it in the
unfenced gap before its delete. -/
theorem verified_never_rooted {s : State} (r : Reachable true s) (v : Nat)
    (verified : s.phase v = some .verified) : rooted s v = false := by
  have := retiring_never_named r v (by simp [bindable, verified, bindablePhase])
  simp [rooted, this]

/-- The last claim: while any claim on its CID remains, no step quarantines a registered
candidate, since fenced Phase 2 sees that claim through the registration. -/
theorem claimed_never_quarantined {refuse : Bool} {s s' : State} {v c : Nat}
    (candidate : s.phase v = some .candidate) (registered : named s v = true)
    (claim : (c, s.obj v) ∈ s.claims) (step : Step refuse s s') :
    s'.phase v ≠ some .quarantined := by
  have holds : held s v = true := by
    simp only [held, rooted, registered, claimed, Bool.true_and, Bool.or_eq_true,
      List.any_eq_true, beq_iff_eq]
    exact Or.inl ⟨_, claim, rfl⟩
  cases step with
  | quarantine w _ free =>
    by_cases e : v = w
    · subst e; simp [holds] at free
    · simp [State.quarantined, update_eq, e, candidate]
  | mark w | fenceOff w | replayKeep w | verify w =>
    simp only [State.withPhase, update_eq]; split <;> simp [candidate]
  | delete w =>
    simp only [State.deleted, update_eq]; split <;> simp [candidate]
  | upload | register | acquire | release | backup | expireBackup =>
    simp [State.uploaded, State.registered, State.acquired, State.released, State.withBackup,
      candidate]

/-- Claims are independent: releasing one leaves every other, including others on the same
CID. -/
theorem release_keeps_others (s : State) {c x d y : Nat} (other : (d, y) ≠ (c, x))
    (active : (d, y) ∈ s.claims) : (d, y) ∈ (s.released c x).claims :=
  (List.mem_erase_of_ne other).2 active

/-- The last-claim race: releasing one claim while another claim on the same CID remains leaves
a registered candidate held, so no next step quarantines it. Only the release of the last claim
can let Phase 2 retire it. -/
theorem release_while_claimed {refuse : Bool} {s s' : State} {v c x d : Nat}
    (candidate : s.phase v = some .candidate) (registered : named s v = true)
    (claim : (d, s.obj v) ∈ s.claims) (other : (d, s.obj v) ≠ (c, x))
    (step : Step refuse (s.released c x) s') : s'.phase v ≠ some .quarantined :=
  claimed_never_quarantined (s := s.released c x) candidate registered
    (release_keeps_others s other claim) step

/-- Same-CID resurrection: once Phase 2 has retired version `v` and its CID has no registration,
an upload of the same CID is an enabled step creating a fresh version, a registration binding the
CID to it is enabled next, and every claim on the CID then protects it, while `v` keeps retiring. -/
theorem same_cid_resurrection {s : State} (r : Reachable true s) {v : Nat}
    (retiring : bindable s v = false) (unregistered : s.reg (s.obj v) = none) :
    let s₁ := s.uploaded (s.obj v)
    let s₂ := s₁.registered s.next
    Step true s s₁ ∧ Step true s₁ s₂ ∧ s.next ≠ v ∧ s₂.obj s.next = s.obj v ∧
      s₂.obj v = s.obj v ∧ s₂.reg (s.obj v) = some s.next ∧ s₂.phase s.next = none ∧
      bindable s₂ v = false ∧
      ∀ c, (c, s.obj v) ∈ s.claims → rooted s₂ s.next = true := by
  intro s₁ s₂
  have unused := ((reachable_inv r).1 s.next).2.2.2 (Nat.le_refl _)
  have ne : s.next ≠ v := by
    intro e
    rw [← e] at retiring
    simp [bindable, unused.2.1, bindablePhase] at retiring
  have objFresh : s₁.obj s.next = s.obj v := by simp [s₁, State.uploaded, update_eq]
  have objOld : s₁.obj v = s.obj v := by simp [s₁, State.uploaded, update_eq, Ne.symm ne]
  have regFresh : s₂.reg (s.obj v) = some s.next := by
    simp [s₂, State.registered, objFresh, update_eq]
  refine ⟨.upload s _, .register s₁ s.next ?_ ?_ (.inr ?_), ne, objFresh, objOld, regFresh,
    unused.2.1, ?_, fun c claim => ?_⟩
  · simp [s₁, State.uploaded, update_eq]
  · simpa [s₁, State.uploaded, update_eq] using unregistered
  · simp [bindable, s₁, State.uploaded, unused.2.1, bindablePhase]
  · simpa [bindable, s₂, s₁, State.registered, State.uploaded] using retiring
  · have objBound : s₂.obj s.next = s.obj v := objFresh
    simp only [rooted, named, claimed, objBound, regFresh, beq_self_eq_true, Bool.true_and,
      List.any_eq_true, beq_iff_eq]
    exact ⟨_, claim, rfl⟩

/-- A late exact-version delete preserves the replacement: when Phase 4 deletes verified
version `v` after its CID was re-registered to a version `w` that a claim protects, `w` stays
stored, registered and rooted, and only `v` is gone. -/
theorem late_delete_keeps_replacement {s : State} (r : Reachable true s) {v w c : Nat}
    (verified : s.phase v = some .verified) (replacement : s.reg (s.obj v) = some w)
    (claim : (c, s.obj v) ∈ s.claims) :
    let s' := s.deleted v
    Step true s s' ∧ w ≠ v ∧ s'.stored v = false ∧ s'.stored w = true ∧
      s'.reg (s'.obj v) = some w ∧ (c, s'.obj v) ∈ s'.claims ∧ rooted s' w = true := by
  intro s'
  have bound := (reachable_inv r).2
  obtain ⟨o, st, -⟩ := bound _ w replacement
  have ne : w ≠ v :=
    registered_ne bound replacement (by simp [bindable, verified, bindablePhase])
  refine ⟨.delete s v verified, ne, by simp [s', State.deleted, update_eq],
    by simpa [s', State.deleted, update_eq, ne] using st, replacement, claim, ?_⟩
  have objAfter : s'.obj w = s.obj v := o
  simp only [rooted, named, claimed, objAfter, beq_iff_eq, List.any_eq_true, Bool.and_eq_true]
  exact ⟨replacement, _, claim, rfl⟩

/-- A delete removes exactly the verified version: every other version, every registration and
every claim is unchanged. -/
theorem delete_exact (s : State) (v w : Nat) (other : w ≠ v) :
    (s.deleted v).stored w = s.stored w ∧ (s.deleted v).phase w = s.phase w ∧
      (s.deleted v).reg = s.reg ∧ (s.deleted v).claims = s.claims := by
  simp [State.deleted, update_eq, other]

/-- Phase 4 only follows a fenced Phase 3 verification of the same exact version: no other
transition removes a stored version. -/
theorem delete_requires_verification {s s' : State} {v : Nat} (step : Step true s s')
    (removed : s.stored v = true) (gone : s'.stored v = false) :
    s.phase v = some .verified := by
  cases step with
  | upload =>
    by_cases e : v = s.next
    · subst e; simp [State.uploaded, update_eq] at gone
    · simp [State.uploaded, update_eq, e, removed] at gone
  | delete w verified =>
    by_cases e : v = w
    · subst e; exact verified
    · simp [State.deleted, update_eq, e, removed] at gone
  | register | acquire | release | backup | expireBackup | mark | fenceOff | quarantine |
    replayKeep | verify =>
    simp_all [State.registered, State.acquired, State.released, State.withBackup,
      State.withPhase, State.quarantined]

/-- The state after the unsafe variant re-registers CID 5 to its verified version 0 and claim 1
claims it. -/
private def rebound : State :=
  ({} : State).uploaded 5 |>.registered 0 |>.withPhase 0 (some .candidate) |>.quarantined 0
    |>.withPhase 0 (some .verified) |>.registered 0 |>.acquired 1 5

/-- Without the refusal trigger, a registration rebinds a CID to its exact verified version in
the unfenced gap before Phase 4, a claim roots it, and the delete removes a version a claim
reaches. -/
theorem unsafe_without_refusal :
    ∃ s v, Reachable false s ∧ rooted s v = true ∧ s.stored v = false := by
  refine ⟨rebound.deleted 0, 0, ?_, by decide, by decide⟩
  exact .step (.step (.step (.step (.step (.step (.step (.step .init (.upload {} 5))
    (.register _ 0 (by decide) (by decide) (.inl rfl)))
    (.mark _ 0 (by decide) (by decide)))
    (.quarantine _ 0 (by decide) (by decide)))
    (.verify _ 0 (by decide) (by decide)))
    (.register _ 0 (by decide) (by decide) (.inl rfl)))
    (.acquire _ 1 5))
    (.delete _ 0 (by decide))

/-- The last-claim race: version 0 encodes CID 5 and is registered; claim A (id 1) roots it,
Phase 1 marks it, and claim B (id 2) claims CID 5 too. -/
def raceStart : State :=
  ({} : State).uploaded 5 |>.registered 0 |>.acquired 1 5 |>.withPhase 0 (some .candidate)
    |>.acquired 2 5

/-- A releases its claim; B's remains. -/
def raceReleasedA : State := raceStart.released 1 5

/-- B releases the last claim on CID 5. -/
def raceReleasedB : State := raceReleasedA.released 2 5

/-- Non-vacuity of the last-claim race, refusal on: A and B both claim the CID of registered
candidate version 0. A releases, and B still holds the version, so no step can quarantine it. B
then releases the last claim, nothing holds the version, and Phase 2 can quarantine it. -/
theorem last_claim_race :
    Reachable true raceStart ∧ raceStart.phase 0 = some .candidate ∧ named raceStart 0 = true ∧
      raceStart.claims = [(2, raceStart.obj 0), (1, raceStart.obj 0)] ∧
      Step true raceStart raceReleasedA ∧ raceReleasedA.claims = [(2, raceStart.obj 0)] ∧
      held raceReleasedA 0 = true ∧
      (∀ s', Step true raceReleasedA s' → s'.phase 0 ≠ some .quarantined) ∧
      Step true raceReleasedA raceReleasedB ∧ raceReleasedB.claims = [] ∧
      held raceReleasedB 0 = false ∧ Step true raceReleasedB (raceReleasedB.quarantined 0) := by
  refine ⟨?_, by decide, by decide, by decide, .release _ 1 5, by decide, by decide,
    fun _ step => claimed_never_quarantined (c := 2) (by decide) (by decide) (by decide) step,
    .release _ 2 5, by decide, by decide, .quarantine _ 0 (by decide) (by decide)⟩
  exact .step (.step (.step (.step (.step .init (.upload {} 5))
    (.register _ 0 (by decide) (by decide) (.inr (by decide))))
    (.acquire _ 1 5))
    (.mark _ 0 (by decide) (by decide)))
    (.acquire _ 2 5)

/-- Same-CID resurrection after retirement, continuing the race: Phase 2 quarantines version 0
and retires CID 5's registration; claim C (id 3) claims CID 5 again, which protects nothing yet;
Phase 3 verifies version 0; in the unfenced gap before Phase 4 the writer re-uploads CID 5 as
fresh version 1 and registers it; Phase 4 then deletes exactly version 0. -/
def resurrected : State :=
  raceReleasedB.quarantined 0 |>.acquired 3 5 |>.withPhase 0 (some .verified) |>.uploaded 5
    |>.registered 1 |>.deleted 0

/-- Non-vacuity of same-CID resurrection, refusal on: after the trace, the retired version `v` is
deleted by exact version while the fresh version `w` of the same CID is stored, registered and
rooted by claim `c`. -/
theorem resurrection_witness :
    ∃ v w c, Reachable true resurrected ∧ resurrected.obj w = resurrected.obj v ∧ w ≠ v ∧
      resurrected.stored v = false ∧ resurrected.phase v = some .deleted ∧
      resurrected.stored w = true ∧ resurrected.reg (resurrected.obj v) = some w ∧
      (c, resurrected.obj v) ∈ resurrected.claims ∧ rooted resurrected w = true := by
  obtain ⟨start, -, -, -, releaseA, -, -, -, releaseB, -, -, quarantine⟩ := last_claim_race
  refine ⟨0, 1, 3, ?_, by decide, by decide, by decide, by decide, by decide, by decide,
    by decide, by decide⟩
  exact .step (.step (.step (.step (.step (.step (.step (.step start releaseA) releaseB)
    quarantine)
    (.acquire _ 3 5))
    (.verify _ 0 (by decide) (by decide)))
    (.upload _ 5))
    (.register _ 1 (by decide) (by decide) (.inr (by decide))))
    (.delete _ 0 (by decide))

end Reclamation
