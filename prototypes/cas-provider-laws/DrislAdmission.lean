import ModelCheck

/-!
# DRISL admission

The signed-i64 wire parser supplies the canonical framing, value and depth
check, and the tag-42 payloads. The selected profile checks the CID envelope.
Typed writes choose strict DASL or BDASL. Raw writes carry opaque bytes.
-/

namespace DrislAdmission

inductive Profile where
  | strict
  | bdasl
  | lenient

inductive Digest where
  | sha256
  | blake3

/-- The complete tag-42 byte string, including the leading zero. -/
def linkDigest : List UInt8 → Option Digest
  | 0 :: 1 :: codec :: hash :: 32 :: digest =>
      if (codec == 0x55 || codec == 0x71) && digest.length == 32 then
        match hash with
        | 0x12 => some .sha256
        | 0x1e => some .blake3
        | _ => none
      else none
  | _ => none

def linkAccepted (profile : Profile) (payload : List UInt8) : Bool :=
  match linkDigest payload with
  | some .sha256 => true
  | some .blake3 => match profile with
    | .strict => false
    | .bdasl | .lenient => true
  | none => false

structure Wire where
  canonicalI64 : Bool
  links : List (List UInt8)

def accepts (profile : Profile) (wire : Wire) : Bool :=
  wire.canonicalI64 && wire.links.all (linkAccepted profile)

inductive WriteIntent where
  | raw
  | drisl
  | bdasl

def admit (intent : WriteIntent) (wire : Wire) : Bool :=
  match intent with
  | .raw => true
  | .drisl => accepts .strict wire
  | .bdasl => accepts .bdasl wire

/-- A scoped stage also needs live authorization at the point of storage. -/
def stage (authorized : Bool) (intent : WriteIntent) (wire : Wire) : Bool :=
  authorized && admit intent wire

theorem strict_link_is_bdasl (payload : List UInt8)
    (h : linkAccepted .strict payload = true) : linkAccepted .bdasl payload = true := by
  cases hd : linkDigest payload with
  | none => simp [linkAccepted, hd] at h
  | some digest => cases digest <;> simp [linkAccepted, hd]

theorem strict_is_bdasl (wire : Wire) (h : accepts .strict wire = true) :
    accepts .bdasl wire = true := by
  simp only [accepts, Bool.and_eq_true, List.all_eq_true] at h ⊢
  exact ⟨h.1, fun payload member => strict_link_is_bdasl payload (h.2 payload member)⟩

theorem lenient_is_bdasl (wire : Wire) : accepts .lenient wire = accepts .bdasl wire := by
  have same : linkAccepted .lenient = linkAccepted .bdasl := by
    funext payload
    cases hd : linkDigest payload with
    | none => simp [linkAccepted, hd]
    | some digest => cases digest <;> simp [linkAccepted, hd]
  simp [accepts, same]

theorem strict_write_is_readable (wire : Wire) (h : admit .drisl wire = true) :
    accepts .lenient wire = true := by
  rw [lenient_is_bdasl]
  exact strict_is_bdasl wire h

theorem bdasl_write_is_readable (wire : Wire) (h : admit .bdasl wire = true) :
    accepts .lenient wire = true := by
  rw [lenient_is_bdasl]
  exact h

theorem raw_write_ignores_wire (wire : Wire) : admit .raw wire = true := rfl

theorem unauthorized_stage_rejects (intent : WriteIntent) (wire : Wire) :
    stage false intent wire = false := rfl

private def sample (codec hash : UInt8) : List UInt8 :=
  [0, 1, codec, hash, 32] ++ List.replicate 32 0

example : admit .drisl ⟨true, [sample 0x55 0x12, sample 0x71 0x12]⟩ = true := by decide
example : admit .drisl ⟨true, [sample 0x71 0x1e]⟩ = false := by decide
example : admit .bdasl ⟨true, [sample 0x55 0x1e, sample 0x71 0x1e]⟩ = true := by decide
example : admit .bdasl ⟨true, [sample 0x71 0x12 ++ [0]]⟩ = false := by decide
example : admit .bdasl ⟨true, [sample 0x70 0x12]⟩ = false := by decide
example : admit .bdasl ⟨false, []⟩ = false := by decide

/- The fixtures construct canonical signed-i64 framing and collect the tag-42
payloads as they encode. The three admission results come from `accepts`. -/
private structure Fixture where
  bytes : List UInt8
  links : List (List UInt8) := []

private def head (major argument : Nat) : List UInt8 :=
  let initial := major * 32
  if argument < 24 then [UInt8.ofNat (initial + argument)]
  else
    let (additional, width) :=
      if argument < 2^8 then (24, 1) else if argument < 2^16 then (25, 2)
      else if argument < 2^32 then (26, 4) else (27, 8)
    UInt8.ofNat (initial + additional) ::
      ((List.range width).reverse.map fun index => UInt8.ofNat (argument / 256^index))

private def integer (n : Int64) : Fixture :=
  ⟨if n.toInt < 0 then head 1 (-1 - n.toInt).toNat else head 0 n.toInt.toNat, []⟩

private def byteString (bytes : List UInt8) : Fixture :=
  ⟨head 2 bytes.length ++ bytes, []⟩

private def array (items : List Fixture) : Fixture :=
  ⟨head 4 items.length ++ items.flatMap (·.bytes), items.flatMap (·.links)⟩

private def mapValue (key : String) (value : Fixture) : Fixture :=
  let bytes := key.toUTF8.data.toList
  ⟨head 5 1 ++ head 3 bytes.length ++ bytes ++ value.bytes, value.links⟩

private def tag42 (payload : List UInt8) : Fixture :=
  ⟨head 6 42 ++ (byteString payload).bytes, [payload]⟩

private def cidV1 (codec hash length fill : UInt8) : List UInt8 :=
  [0, 1, codec, hash, length] ++ List.replicate length.toNat fill

private def null : Fixture := ⟨[0xf6], []⟩
private def bool (b : Bool) : Fixture := ⟨[if b then 0xf5 else 0xf4], []⟩

private def page (index : Int64) (mask : List UInt8) : Fixture :=
  array [integer index, byteString mask]

private def range (lower upper : Int64) : Fixture := array [integer lower, integer upper]

private def envelope (version : UInt8) (json : String) : Fixture :=
  byteString ([0x53, 0x4a, version] ++ json.toUTF8.data.toList)

private def bitmapCases : List (String × Fixture) :=
  [("empty page", array [page 0 [0]]),
   ("nonzero padding", array [page 0 [0x81]]),
   ("overlong mask", array [page 0 [1, 0]]),
   ("duplicate page", array [page 0 [1], page 0 [2]]),
   ("descending unsigned pages", array [page (-1) [1], page 1 [2]]),
   ("empty mask", array [page 0 []]),
   ("non-integer page", array [array [bool false, byteString [1]]]),
   ("non-byte mask", array [array [integer 0, integer 1]]),
   ("missing mask", array [array [integer 0]]),
   ("extra page field", array [array [integer 0, byteString [1], null]])]

private def intSetCases : List (String × Fixture) :=
  [("duplicate keys", array [integer (-1), integer (-1)]),
   ("out of signed order", array [integer 0, integer (-1)]),
   ("boolean key", array [bool false]),
   ("byte string key", array [byteString [1]]),
   ("null key", array [null]),
   ("array key", array [array []]),
   ("integer root", integer 0)]

private def rangeSetCases : List (String × Fixture) :=
  [("reversed interval", array [range 1 0]),
   ("adjacent ranges", array [range 0 0, range 1 1]),
   ("overlapping ranges", array [range 0 1, range 1 2]),
   ("descending ranges", array [range 3 3, range 0 0]),
   ("missing endpoint", array [array [integer 1]]),
   ("integer interval", array [integer 1]),
   ("non-integer endpoint", array [array [integer 0, bool false]]),
   ("extra endpoint", array [array [integer 0, integer 1, integer 2]]),
   ("boolean root", bool true)]

private def envelopeCases : List (String × Fixture) :=
  [("noncanonical JSON spelling", envelope 1 "{ }"),
   ("permuted JSON keys", envelope 1 r#"{ "a": {"x":9007199254740993.1,"b":-0e-8,"$bytes":"\uDEAD"}, "z":[1,2] }"#),
   ("unknown envelope version", envelope 2 "{}")]

private def linkCases : List (String × Fixture) :=
  let rawBlake3 := tag42 (cidV1 0x55 0x1e 32 0xa5)
  let drislBlake3 := tag42 (cidV1 0x71 0x1e 32 0xa5)
  [("SHA-512 link", tag42 (cidV1 0x55 0x13 64 0)),
   ("BLAKE3 link", drislBlake3),
   ("CIDv0 link", tag42 ([0, 0x12, 32] ++ List.replicate 32 0)),
   ("unsupported codec", tag42 (cidV1 0x70 0x12 32 0)),
   ("wrong SHA-256 digest length", tag42 (cidV1 0x55 0x12 31 0)),
   ("BLAKE3 link in nested array", array [array [rawBlake3]]),
   ("BLAKE3 link in map value", mapValue "a" drislBlake3)]

private def hex (bytes : List UInt8) : String :=
  String.ofList (bytes.flatMap fun byte =>
    [Nat.digitChar (byte.toNat / 16), Nat.digitChar (byte.toNat % 16)])

private def vectorsFor (category : String) (cases : List (String × Fixture)) : List ModelCheck.Json :=
  cases.map fun (name, fixture) =>
    let wire : Wire := ⟨true, fixture.links⟩
    .obj [("category", .str category), ("name", .str name), ("drisl", .str (hex fixture.bytes)),
          ("strict", .bool (accepts .strict wire)), ("bdasl", .bool (accepts .bdasl wire)),
          ("lenient", .bool (accepts .lenient wire))]

/-- Replay canonical wire inputs that fail an application rule or strict link restriction. -/
def vectors : List ModelCheck.Json :=
  vectorsFor "sparse bitmap" bitmapCases ++
  vectorsFor "sparse integer set" intSetCases ++
  vectorsFor "sparse range set" rangeSetCases ++
  vectorsFor "Prolly node" [("null node", null)] ++
  vectorsFor "JSON object envelope" envelopeCases ++
  vectorsFor "projection" [
    ("portable JSON byte string", byteString []),
    ("i64 JSON SHA-256 link", tag42 (sample 0x55 0x12))] ++
  vectorsFor "link restrictions" linkCases

end DrislAdmission
