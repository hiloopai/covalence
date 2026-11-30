import ModelCheck

/-! # Kernel reads under a bounded lease

`now` is monotonic. One line stands for an attribute, a name (positive or
negative), or a page. Installed metadata uses the original observation time.
While notifying, metadata replies have zero TTL. A page refill requires another
acknowledged sweep; only after draining the last sweep may a control commit.
Kernel delivery, clock granularity and scheduling of revocation are assumptions,
not consequences of this transition system.
-/
namespace KernelLease

inductive Mode where | off | workspace | immutable | delegated deriving DecidableEq
inductive Open where | direct | buffered | keep deriving DecidableEq

/-- Broker domain policy can change without advancing the workspace fence. -/
def brokerAdmits : Mode → Bool
  | .off => true
  | .workspace | .immutable | .delegated => false

theorem broker_admits_only_off (m : Mode) : brokerAdmits m = true ↔ m = .off := by
  cases m <;> decide

def flags (mode : Mode) (write : Bool) : Open :=
  if write then .direct else match mode with
    | .off | .workspace | .delegated => .direct
    | .immutable => .keep

/-- A delegated reply is capped by both the backend's live lease remainder
and the configured metadata budget. Refusal publishes no usable TTL. -/
def delegatedTTL (openGate : Bool) (remaining cap age margin : Nat) : Nat :=
  if openGate then min remaining cap - (age + margin) else 0

theorem delegated_ttl_within_lease (gate : Bool) (remaining cap age margin : Nat) :
    delegatedTTL gate remaining cap age margin ≤ remaining := by
  cases gate
  · simp [delegatedTTL]
  · change min remaining cap - (age + margin) ≤ remaining
    exact Nat.le_trans (Nat.sub_le ..) (Nat.min_le_left ..)

theorem no_ttl_after_close (remaining cap age margin : Nat) :
    delegatedTTL false remaining cap age margin = 0 := rfl

/-- Kernel support is established by observing refreshed attributes and dentries,
including after an epoch change. A notification acknowledgement alone grants no TTL. -/
def probeEnablesTTL (attrs entries epoch cleanup : Bool) : Bool :=
  attrs && entries && epoch && cleanup

theorem no_ttl_when_notification_did_not_evict (entries epoch cleanup : Bool)
    (remaining cap age margin : Nat) :
    delegatedTTL (probeEnablesTTL false entries epoch cleanup) remaining cap age margin = 0 := rfl

/-- A retained descriptor need not disappear. The detached mount must have
stopped replying, and publication and callback drain must already be witnessed. -/
def detachedQuiescence (closed invalidated pageDrained detached callbacksJoined deviceClosed : Bool) :
    Bool := closed && invalidated && pageDrained && detached && callbacksJoined && deviceClosed

theorem detach_alone_cannot_witness_quiescence (joined deviceClosed : Bool) :
    detachedQuiescence true false false true joined deviceClosed = false := rfl

/-- Local preparation can use caller and binding checks. Publishing a
completed result, including an absence or error, takes a live release. -/
def metadataReply (entered resolved released : Bool) : Bool :=
  entered && resolved && released

theorem observation_cannot_publish_after_denial (entered resolved : Bool) :
    metadataReply entered resolved false = false := by simp [metadataReply]

/-- All live regular workspace handles may own clean file-backed private pages. -/
def trackPages (m : Mode) (_write : Bool) : Bool := m == .workspace

/-- With DIRECT_IO_ALLOW_MMAP disabled, a direct handle cannot map shared. -/
def writableShared (mode : Mode) (write : Bool) : Bool := write && flags mode write != .direct

theorem no_writable_shared (m : Mode) (w : Bool) : writableShared m w = false := by
  cases w <;> simp [writableShared, flags]

structure Line where
  value : Nat
  observed : Nat

inductive Phase where | live | draining | invalidated | revoked deriving DecidableEq
structure State where
  version : Nat := 0
  phase : Phase := .live
  line : Option Line := none
  page : Option Nat := none

def hit (s : State) (now bound : Nat) : Option Line := do
  let l ← s.line
  if l.observed ≤ now && now < l.observed + bound then some l else none

theorem hit_bounded (s : State) (now bound : Nat) (l : Line) (h : hit s now bound = some l) :
    now - l.observed < bound := by
  cases e : s.line with
  | none => simp [hit, e] at h
  | some x =>
    simp [hit, e] at h
    obtain ⟨⟨_, hlt⟩, rfl⟩ := h
    omega

/-- Reply transport and kernel installation lag are additional to the metadata lease.
The reserved tick margin pays for rounding, not an arbitrarily delayed reply. -/
theorem installed_metadata_budget (observed age bound tickMargin rounding delivery : Nat)
    (positive : age + tickMargin ≤ bound) (tick : rounding ≤ tickMargin) :
    observed + age + delivery + (bound - (age + tickMargin)) + rounding ≤
      observed + bound + delivery := by omega

def beginChange (s : State) : State := { s with phase := .draining }

/-- While the control barrier is held the daemon cannot refill a drained line. -/
def fill (s : State) (time : Nat) : State :=
  if s.phase == .live then { s with line := some ⟨s.version,time⟩, page := some s.version } else s

theorem draining_excludes_new_fills (s : State) (t : Nat) :
    fill (beginChange s) t = beginChange s := by simp [fill, beginChange]

/-- A successful kernel notification, including eviction of mapped clean pages. -/
def invalidate (s : State) : State := { s with line := none, page := none, phase := .invalidated }

/-- A reply capable of refilling a page during notification cancels that sweep. -/
def ackSweep (s : State) (pageFill : Bool) : State :=
  if pageFill then beginChange s else invalidate s

def publish (s : State) (v : Nat) : Option State :=
  if s.phase == .invalidated && s.line.isNone && s.page.isNone then some ⟨v, .live, none, none⟩ else none

theorem publish_requires_eviction (s t : State) (v : Nat) (h : publish s v = some t) :
    s.phase = .invalidated ∧ s.line = none ∧ s.page = none ∧ t.line = none ∧ t.page = none := by
  unfold publish at h; split at h <;> simp_all <;> subst t <;> simp

theorem refill_requires_another_sweep (s : State) (v : Nat) :
    publish (ackSweep s true) v = none := by simp [ackSweep, beginChange, publish]

/-- A clean mapped page has no TTL. Revocation needs an actual acknowledgement. -/
def mappedAfterLoss (cached : Option Nat) (ack now : Nat) : Option Nat :=
  if now < ack then cached else none

theorem mapped_denied_by_bound (cached : Option Nat) (loss bound ack now : Nat)
    (timely : ack ≤ loss + bound) (expired : loss + bound ≤ now) :
    mappedAfterLoss cached ack now = none := by
  simp [mappedAfterLoss, Nat.not_lt.mpr (Nat.le_trans timely expired)]

/-- Only a successful persisted-fence probe renews the watchdog, from probe start. -/
def deadline (checked bound : Nat) : Nat := checked + bound / 2

theorem watchdog_after_last_confirmation (checked loss bound : Nat) (h : checked ≤ loss) :
    deadline checked bound ≤ loss + bound / 2 := by unfold deadline; omega

/-- The scheduler, fill/control drain and last kernel acknowledgement have no fixed runtime bound here. -/
theorem mapped_denied_after_ack_budget (cached : Option Nat)
    (checked loss bound scheduler drain kernel ack now : Nat) (lastLive : checked ≤ loss)
    (runtime : ack ≤ deadline checked bound + scheduler + drain + kernel)
    (elapsed : loss + bound / 2 + scheduler + drain + kernel ≤ now) :
    mappedAfterLoss cached ack now = none := by
  have h := watchdog_after_last_confirmation checked loss bound lastLive
  simp [mappedAfterLoss, show ¬now < ack by omega]

def revoke (s : State) : State := { invalidate s with phase := .revoked }

theorem revoked_misses (s : State) (now bound : Nat) : hit (revoke s) now bound = none := by
  simp [hit, revoke, invalidate]

/-- Access modes, expiry edge and out-of-band changes for downstream replays. -/
def document (_ : Nat) : ModelCheck.Json := Id.run do
  let s : State := { line := some ⟨0, 0⟩, page := some 0 }
  let modes := [(.off, "off"), (.workspace, "workspace"), (.immutable, "immutable")]
  let mut opens := #[]
  for (m,n) in modes do
    for w in [false, true] do
      opens := opens.push (.obj [("mode", .str n), ("write", .bool w),
        ("broker_admits", .bool (brokerAdmits m)),
        ("direct", .bool (flags m w == .direct)), ("keep", .bool (flags m w == .keep)),
        ("track_pages", .bool (trackPages m w))])
  return .obj [("opens", .arr opens.toList), ("bound_ms", .num 250),
    ("hits", .arr ([0,229,230,249,250,251].map fun t => .obj [("age_ms", .num t),
      ("hit", .bool (hit s t 250).isSome), ("reply_ttl_ms", .num (250 - (t + 20)))])),
    ("changes", .arr (["remove", "attach", "cut", "fork"].map fun op =>
      .obj [("op", .str op), ("before_ack", .bool (publish (beginChange s) 1).isSome),
        ("after_refill", .bool (publish (ackSweep (beginChange s) true) 1).isSome),
        ("after_ack", .bool (publish (ackSweep (beginChange s) false) 1).isSome)]))]

end KernelLease
