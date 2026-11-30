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

private def json : Slot String → ModelCheck.Json
  | .absent => .arr [.str "absent", .null]
  | .suppressed => .arr [.str "suppressed", .null]
  | .present s => .arr [.str "present", .str s]

def document (_ : Nat) : ModelCheck.Json :=
  .arr ([Slot.absent, .suppressed, .present "", .present "α&\n"].map fun slot =>
    match read some (encode id slot) with | some s => json s | none => .null)

end HistoryText
