import ModelCheck

/-! x3 native, single-owner mounts only. Time in this model is elapsed authority ms.
The request starts before the locked grant. BOOTTIME advances across suspend / VM
pauses; memory rollback is excluded. The upper bound on guest-clock error and
delivery slack below is a premise, not something a guest clock can attest. -/
namespace HeadPermit

structure State where
  now : Nat
  fence : Nat
  cursor : Nat
  allowed : Bool
  revoked : Nat
  heldFence : Nat
  heldCursor : Nat
  expires : Nat
  drain : Nat
  epoch : Nat
  heldEpoch : Nat

def Safe (s : State) : Prop := s.now < s.expires →
  s.heldFence = s.fence ∧ s.heldCursor = s.cursor ∧ s.expires ≤ s.drain ∧
  (s.allowed = false → s.expires ≤ s.revoked + 300) ∧ s.heldEpoch = s.epoch

def initial : State := ⟨0, 1, 0, true, 0, 0, 0, 0, 0, 1, 0⟩

inductive Step : State → State → Prop where
  | grant (s : State) (start : Nat) (auth : s.allowed = true) (anchor : start ≤ s.now) :
      Step s {s with heldEpoch := s.epoch, heldFence := s.fence, heldCursor := s.cursor,
                     expires := start + 280, drain := s.now + 300}
  | tick (s : State) (dt : Nat) : Step s {s with now := s.now + dt}
  | revoke (s : State) (h : s.allowed = true) : Step s {s with allowed := false, revoked := s.now}
  | cut (s : State) (fresh : s.allowed = true) (waited : s.drain ≤ s.now) :
      Step s {s with cursor := s.cursor + 1}
  | take (s : State) (fresh : s.allowed = true) (waited : s.drain ≤ s.now) :
      Step s {s with fence := s.fence + 1}
  | activate (s : State) (waited : s.drain ≤ s.now) :
      Step s {s with epoch := s.epoch + 1, fence := 1, cursor := 0}
  | discard (s : State) : Step s {s with expires := 0}

-- The fourth conjunct also bounds a future revoke: no grant is over 300 ms old
-- when it is used. `drain` is computed on grant, never on receipt by the client.
def Good (s : State) : Prop := Safe s ∧ s.expires ≤ s.now + 300

theorem initial_good : Good initial := by simp [Good, Safe, initial]

theorem preserves {s t : State} (g : Good s) (step : Step s t) : Good t := by
  obtain ⟨safe, bound⟩ := g
  cases step with
  | grant start auth anchor =>
    simp [Good, Safe, auth]; omega
  | tick dt =>
    constructor
    · intro live; exact safe (by dsimp at live; omega)
    · dsimp; omega
  | revoke h =>
    constructor
    · intro live; obtain ⟨f, c, d, _, e⟩ := safe live; exact ⟨f, c, d, fun _ => bound, e⟩
    · exact bound
  | cut fresh waited =>
    constructor
    · intro live; have d := (safe live).2.2.1; dsimp at live; omega
    · exact bound
  | take fresh waited =>
    constructor
    · intro live; have d := (safe live).2.2.1; dsimp at live; omega
    · exact bound
  | activate waited =>
    constructor
    · intro live; have d := (safe live).2.2.1; dsimp at live; omega
    · exact bound
  | discard => simp [Good, Safe]

inductive Reach : State → Prop where
  | init : Reach initial
  | next {s t} : Reach s → Step s t → Reach t

theorem reachable_good {s} (h : Reach s) : Good s := by
  induction h with
  | init => exact initial_good
  | next _ step ih => exact preserves ih step

theorem reader_sees_current_fence_and_cut {s} (h : Reach s) (live : s.now < s.expires) :
    s.heldFence = s.fence ∧ s.heldCursor = s.cursor := by
  have x := (reachable_good h).1 live; exact ⟨x.1, x.2.1⟩

theorem revocation_bounded {s} (h : Reach s) (revoked : s.allowed = false)
    (elapsed : s.revoked + 300 ≤ s.now) : ¬s.now < s.expires := by
  intro live; have x := ((reachable_good h).1 live).2.2.2.1 revoked; omega

/-- Platform hypothesis for an uninterrupted boot, including hypervisor pauses:
authority elapsed is at most 1.2 times guest elapsed plus 40 ms of slack.
A successful renewal samples the clocks but does not prove this between samples. -/
def QualifiedClock (authorityStart authorityNow guestStart guestNow : Nat) : Prop :=
  5 * (authorityNow - authorityStart) ≤ 6 * (guestNow - guestStart) + 200

/-- A request-start guest clock check refines the authority-time invariant. The
deadline witness belongs to the installed grant; process/boot loss discards it. -/
theorem guest_admission {s : State} (h : Reach s) {a g n : Nat}
    (installed : s.expires = a + 280) (_forward : g ≤ n) (live : n - g < 200)
    (clock : QualifiedClock a s.now g n) :
    s.heldEpoch = s.epoch ∧ s.heldFence = s.fence ∧ s.heldCursor = s.cursor ∧
    (s.allowed = false → s.now < s.revoked + 300) := by
  unfold QualifiedClock at clock
  have before : s.now < s.expires := by omega
  obtain ⟨f, c, _, r, e⟩ := (reachable_good h).1 before
  exact ⟨e, f, c, fun denied => Nat.lt_of_lt_of_le before (r denied)⟩

/-- Renewal compares deltas conservatively. Never accept a backwards sample. -/
def renewal (oldGuest guest oldAuth auth : Nat) : Bool :=
  oldGuest ≤ guest && oldAuth ≤ auth && auth - oldAuth ≤ guest - oldGuest + 40

/-- Public receipt policy codes: registered Nitro cell, clocksource, snapshot
and hibernation bits. The nonce is an ID, never the capability's secret. -/
def ackPolicy (cell clock memory hibernate : Nat) : Bool :=
  cell == 1 && (clock == 1 || clock == 2) && memory == 0 && hibernate == 0

theorem ack_excludes_memory_restore {c k m h : Nat} (a : ackPolicy c k m h = true) :
    c = 1 ∧ m = 0 ∧ h = 0 := by simp [ackPolicy] at a; exact ⟨a.1.1.1,a.1.2,a.2⟩

/-- Milliseconds since request start, with the exact expiry boundary excluded.
Unknown commit time (restart/other issuer) costs the entire authority drain. -/
def document (_ : Nat) : ModelCheck.Json := .obj [
  ("ack4", .arr ([(1,1,0,0),(1,2,0,0),(0,1,0,0),(1,0,0,0),(1,1,1,0),(1,2,0,1)].map fun (c,k,m,h) =>
    .arr [.num c,.num k,.num m,.num h,.bool (ackPolicy c k m h)])),
  ("renewals", .arr ([(500, 700, 100, 339), (500, 700, 100, 340), (500, 700, 100, 341),
                      (500, 499, 100, 101), (500, 700, 100, 99)].map fun (a,b,c,d) =>
    .arr [.num a, .num b, .num c, .num d, .bool (renewal a b c d)])),
  ("reads", .arr ([0, 1, 199, 200, 201, 998].map fun age =>
    .arr [.num age, .bool (age < 200)])),
  ("drains", .arr (([none, some 0, some 199, some 299, some 300, some 500] : List (Option Nat)).map fun age =>
    .arr [age.elim .null .num, .num (300 - age.getD 0)]))]

end HeadPermit
