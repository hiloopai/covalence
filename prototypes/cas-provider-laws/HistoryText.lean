import ModelCheck

/-! Wikipedia's main-slot text algebra after XML decoding. A checked store
is assumed to return previously stored bytes. Neither hashing nor Expat is
modeled. In particular, present zero bytes is a successful lookup. -/
namespace HistoryText

inductive Slot (α : Type) where
  | absent | suppressed | present (payload : α)
  deriving DecidableEq

def encode (put : α → β) : Slot α → Slot β
  | .absent => .absent
  | .suppressed => .suppressed
  | .present bytes => .present (put bytes)

/-- Missing storage is a failed read, never an unavailable source slot. -/
def read (get : β → Option α) : Slot β → Option (Slot α)
  | .absent => some .absent
  | .suppressed => some .suppressed
  | .present cid => (get cid).map Slot.present

theorem roundtrip (put : α → β) (get : β → Option α)
    (checked : ∀ bytes, get (put bytes) = some bytes) (slot : Slot α) :
    read get (encode put slot) = some slot := by cases slot <;> simp [encode, read, checked]

theorem lost_text (get : β → Option α) (cid : β) (lost : get cid = none) :
    read get (.present cid) = none := by simp [read, lost]

/-- The release format distinguishes a full checkpoint from a delta link. -/
inductive Block (key bytes patch : Type) where
  | full (payload : bytes)
  | delta (base : key) (edit : patch)

/-- Follow exactly the declared number of links to a full checkpoint. -/
def replay (get : key → Option (Block key bytes patch))
    (patcher : bytes → patch → Option bytes) : Nat → key → Option bytes
  | 0, cid =>
    match get cid with
    | some (.full payload) => some payload
    | _ => none
  | hops + 1, cid =>
    match get cid with
    | some (.delta base edit) => (replay get patcher hops base).bind (fun b => patcher b edit)
    | _ => none

def readDelta (get : key → Option (Block key bytes patch))
    (patcher : bytes → patch → Option bytes) (interval hops : Nat) (cid : key) : Option bytes :=
  if hops < interval then replay get patcher hops cid else none

theorem rejects_at_limit (get : key → Option (Block key bytes patch))
    (patcher : bytes → patch → Option bytes) (cid : key) (limit : interval ≤ hops) :
    readDelta get patcher interval hops cid = none := by
  simp [readDelta, Nat.not_lt.mpr limit]

theorem missing_delta_base (get : key → Option (Block key bytes patch))
    (patcher : bytes → patch → Option bytes) (link : get cid = some (.delta base edit))
    (lost : get base = none) : readDelta get patcher interval (hops + 1) cid = none := by
  have missing : replay get patcher hops base = none := by cases hops <;> simp [replay, lost]
  simp [readDelta, replay, link, missing]

theorem rejects_delta_as_checkpoint (get : key → Option (Block key bytes patch))
    (patcher : bytes → patch → Option bytes) (link : get cid = some (.delta base edit)) :
    readDelta get patcher interval 0 cid = none := by
  simp [readDelta, replay, link]

/-- A stored patch adds one hop; when the bound would be reached, store full text. -/
def nextDepth (interval base : Nat) : Nat := if base + 1 < interval then base + 1 else 0

theorem stores_checkpoint_at_limit (limit : interval ≤ base + 1) : nextDepth interval base = 0 := by
  simp [nextDepth, Nat.not_lt.mpr limit]

theorem written_depth_bounded (positive : 0 < interval) : nextDepth interval base < interval := by
  unfold nextDepth
  split
  · assumption
  · exact positive

private def json : Slot String → ModelCheck.Json
  | .absent => .arr [.str "absent", .null]
  | .suppressed => .arr [.str "suppressed", .null]
  | .present s => .arr [.str "present", .str s]

def document (_ : Nat) : ModelCheck.Json :=
  .arr ([Slot.absent, .suppressed, .present "", .present "α&\n"].map fun slot =>
    match read some (encode id slot) with | some s => json s | none => .null)

end HistoryText
