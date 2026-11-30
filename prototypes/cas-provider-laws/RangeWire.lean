import RangeProof
import ModelCheck

/-!
Byte-level verifier for unkeyed official Bao (combined, outboard, and slice)
and Iroh's headerless 16 KiB bao-tree response. Both use preorder parent
pairs. Iroh can replace a completely selected subtree of up to 16 chunks
with its raw bytes, which are expanded with the same canonical BLAKE3 splits.
-/

namespace RangeWire

open RangeBlake3 RangeProof

private def takeExact (n : Nat) (bytes : Bytes) : Option (Bytes × Bytes) :=
  if n ≤ bytes.length then some (bytes.take n, bytes.drop n) else none

/-- Read the eight-byte little-endian size and reject sizes outside the verifier limit. -/
def parseBaoHeader (wire : Bytes) : Option (Nat × Bytes) := do
  let (raw, rest) ← takeExact 8 wire
  let len := ((List.range 8).map fun i => (raw.getD i 0).toNat * 256 ^ i).sum
  guard (len ≤ maxLen)
  return (len, rest)

private def readDigest (bytes : Bytes) : Digest :=
  Vector.ofFn fun i => readWord bytes (i.val * 4)

private structure Cursor where
  wire : Bytes
  payload : Option Bytes

private def readData (cursor : Cursor) (size : Nat) : Option (Bytes × Cursor) := do
  match cursor.payload with
  | none =>
    let (data, rest) ← takeExact size cursor.wire
    return (data, { cursor with wire := rest })
  | some payload =>
    let (data, rest) ← takeExact size payload
    return (data, { cursor with payload := some rest })

/-- Check a contiguous chunk interval with an optional independent last chunk. -/
private structure Select where
  lo : Nat
  hi : Nat
  edge : Option Nat

private def Select.touches (s : Select) (first count : Nat) : Bool :=
  (s.lo < s.hi && s.lo < first + count && first < s.hi) ||
  s.edge.any (fun i => first ≤ i && i < first + count)

private def Select.covers (s : Select) (first count : Nat) : Bool :=
  (s.lo ≤ first && first + count ≤ s.hi) ||
  s.edge.any (fun i => (first = i && count = 1) ||
    (s.lo ≤ first && s.hi = i && first + count = i + 1))

private def parse (len group : Nat) (selected : Select) (first count : Nat)
    (root : Bool) (expected : Digest) (cursor : Cursor) : Option (Opening × Cursor) := do
  if !selected.touches first count then
    return (.hidden expected, cursor)
  if _chunks : count ≤ 1 ∨ (count ≤ group ∧ selected.covers first count) then
    let (data, rest) ← readData cursor (min (count * 1024) (len - first * 1024))
    let opening := (shape first count).openAll (fun i => chunkAt data (i - first))
    guard (opening.digest root = expected)
    return (opening, rest)
  else
    let (left, wire) ← takeExact 32 cursor.wire
    let (right, wire) ← takeExact 32 wire
    let l := readDigest left
    let r := readDigest right
    guard (parent l r root = expected)
    let (leftTree, rest) ← parse len group selected first (split count)
      false l { cursor with wire }
    let (rightTree, rest) ← parse len group selected (first + split count) (count - split count)
      false r rest
    return (.parent leftTree rightTree, rest)
termination_by count
decreasing_by
  · exact split_lt (by omega)
  · have := split_pos count; omega

private def decode (root : Digest) (len group : Nat) (s : Select)
    (wire : Bytes) (payload : Option Bytes := none) : Option Opening := do
  let (opening, rest) ← parse len group s 0 (chunkCount len) true root ⟨wire, payload⟩
  guard (rest.wire.isEmpty && rest.payload.all List.isEmpty)
  return opening

/-- Bytes, their absolute half-open interval, and the authenticated object length. -/
structure Checked where
  len : Nat
  start : Nat
  stop : Nat
  bytes : Bytes
  deriving Repr, DecidableEq

/-- Parsed openings for the requested bytes and the right edge. Fields are untrusted. -/
structure Evidence where
  len : Nat
  opening : Opening
  edge : Opening

private def Evidence.release (e : Evidence) (root : Digest) (start stop : Nat) :
    Option Checked := do
  if start ≤ stop ∧ stop ≤ e.len ∧
      Valid e.opening true ∧ Valid e.edge true ∧
      e.opening.digest true = root ∧ e.edge.digest true = root ∧ rightEnd e.edge = some e.len then
    let bytes ← extract e.opening start stop
    return ⟨e.len, start, stop, bytes⟩
  else none

private def fullSelection (len : Nat) : Select := ⟨0, chunkCount len, none⟩

/-- Parse the complete Bao combined representation, whose leaves are inline. -/
def parseCombined (root : Digest) (wire : Bytes) : Option Evidence := do
  let (len, body) ← parseBaoHeader wire
  let opening ← decode root len 1 (fullSelection len) body
  return ⟨len, opening, opening⟩

/-- Parse the complete Bao outboard with leaves in a separate byte input. -/
def parseOutboard (root : Digest) (wire payload : Bytes) : Option Evidence := do
  let (len, body) ← parseBaoHeader wire
  let opening ← decode root len 1 (fullSelection len) body (some payload)
  return ⟨len, opening, opening⟩

private def lastChunk (len : Nat) : Nat := (len - 1) / 1024

private def requested (start stop : Nat) : Select :=
  if start < stop then ⟨start / 1024, (stop + 1023) / 1024, none⟩ else ⟨0, 0, none⟩

private def sliceEdge (root : Digest) (len : Nat) (s : Select) (opening : Opening)
    (edge : Option Bytes) : Option Opening := do
  if s.touches (lastChunk len) 1 then
    guard edge.isNone
    return opening
  else
    let (edgeLen, proof) ← edge >>= parseBaoHeader
    guard (edgeLen = len)
    decode root len 1 ⟨0, 0, some (lastChunk len)⟩ proof

private def sliceSelection (len start stop : Nat) : Select :=
  let position := min start (len - 1)
  if start = stop then requested position (position + 1) else requested start stop

private def parseSliceBody (root : Digest) (len start stop : Nat) (body : Bytes)
    (edge : Option Bytes) : Option Evidence :=
  let s := sliceSelection len start stop
  (decode root len 1 s body).bind fun opening =>
    (sliceEdge root len s opening edge).map fun right => ⟨len, opening, right⟩

/-- Parse an official Bao slice, using a separate final-byte slice when needed. -/
def parseSlice (root : Digest) (start stop : Nat) (wire : Bytes) (edge : Option Bytes) :
    Option Evidence :=
  (parseBaoHeader wire).bind fun (len, body) => parseSliceBody root len start stop body edge

/-- Parse an Iroh range response carrying the interval and the right edge. -/
def parseIroh (root : Digest) (len start stop : Nat) (wire : Bytes) : Option Evidence :=
  if len ≤ maxLen then
    let s := { requested start stop with edge := some (lastChunk len) }
    (decode root len 16 s wire).map fun opening => ⟨len, opening, opening⟩
  else none

/-- Verify an interval from a Bao combined encoding. -/
def verifyCombined (root : Digest) (start stop : Nat) (wire : Bytes) : Option Checked :=
  (parseCombined root wire).bind fun e => e.release root start stop

/-- Verify an interval from a Bao outboard and its separately supplied bytes. -/
def verifyOutboard (root : Digest) (start stop : Nat) (wire payload : Bytes) : Option Checked :=
  (parseOutboard root wire payload).bind fun e => e.release root start stop

/-- Verify a Bao slice with authenticated bytes and length. -/
def verifySlice (root : Digest) (start stop : Nat) (wire : Bytes) (edge : Option Bytes) :
    Option Checked :=
  (parseSlice root start stop wire edge).bind fun e => e.release root start stop

/-- Verify an Iroh 16 KiB bao-tree response with authenticated bytes and length. -/
def verifyIroh (root : Digest) (len start stop : Nat) (wire : Bytes) : Option Checked :=
  (parseIroh root len start stop wire).bind fun e => e.release root start stop

/-- Verify an edge-only Iroh response for an exact request beyond EOF. -/
def verifyIrohPastEof (root : Digest) (len start stop : Nat) (wire : Bytes) : Option Nat :=
  if start ≤ stop ∧ len < stop then
    (verifyIroh root len len len wire).map Checked.len
  else none

/-- The released interval, extent, and bytes agree with the authentic object. -/
def Authentic (data : Bytes) (start stop : Nat) (result : Checked) : Prop :=
  result.len = data.length ∧ result.start = start ∧ result.stop = stop ∧ start ≤ stop ∧
    stop ≤ data.length ∧ result.bytes = (data.drop start).take (stop - start)

/-- A collision at corresponding nodes of the actual parsed and authentic trees. -/
def Evidence.conflicts (e : Evidence) (data : Bytes) : Prop :=
  Valid e.opening true ∧ Valid e.edge true ∧
    (CollisionAt e.opening (authentic data) true ∨ CollisionAt e.edge (authentic data) true)

/-- A collision involving the wire verifier's own parsed evidence. -/
def WireCollision (data : Bytes) (parsed : Option Evidence) : Prop :=
  ∃ e, parsed = some e ∧ e.conflicts data

/-- A wire collision supplies distinct legal inputs to the concrete BLAKE3 kernel. -/
theorem WireCollision.witness {data : Bytes} {parsed : Option Evidence}
    (conflict : WireCollision data parsed) (size : data.length ≤ maxLen) :
    ∃ (flag : Bool) (x y : Invocation), ValidInvocation flag x ∧ ValidInvocation flag y ∧
      x ≠ y ∧ x.digest flag = y.digest flag := by
  obtain ⟨_, _, openValid, edgeValid, conflict⟩ := conflict
  exact conflict.elim (fun c => c.witness openValid (valid_authentic size))
    (fun c => c.witness edgeValid (valid_authentic size))

private theorem release_len {e : Evidence} {root : Digest} {start stop : Nat} {result : Checked}
    (released : e.release root start stop = some result) : result.len = e.len := by
  unfold Evidence.release at released
  split at released
  · obtain ⟨_, _, eq⟩ := Option.bind_eq_some_iff.mp released
    cases eq
    rfl
  · simp at released

private theorem release_refines {data : Bytes} {start stop : Nat} {e : Evidence}
    {result : Checked} (released : e.release (hash data) start stop = some result) :
    Authentic data start stop result ∨ e.conflicts data := by
  unfold Evidence.release at released
  split at released
  · rename_i checks
    obtain ⟨ordered, bound, openValid, edgeValid, bytesHash, edgeHash, right⟩ := checks
    cases read : extract e.opening start stop with
    | none => simp [read] at released
    | some bytes =>
      simp [read] at released
      subst result
      have full := full_authentic data
      rcases agrees_or_collision_at edgeHash full with agreement | collision
      · have lenEq := agreement.authenticates_right_end right
        change rightEnd (authentic data) = some e.len at lenEq
        rw [authentic_rightEnd] at lenEq
        have lenEq := (Option.some.inj lenEq).symm
        rcases agrees_or_collision_at bytesHash full with agreement | collision
        · have within : stop ≤ data.length := by omega
          exact .inl ⟨lenEq, rfl, rfl, ordered, within, authentic_bytes agreement ordered within read⟩
        · exact .inr ⟨openValid, edgeValid, .inl collision⟩
      · exact .inr ⟨openValid, edgeValid, .inr collision⟩
  · simp at released

private theorem parsed_refines {data : Bytes} {start stop : Nat} {parsed : Option Evidence}
    {result : Checked}
    (released : parsed.bind (fun e => e.release (hash data) start stop) = some result) :
    Authentic data start stop result ∨ WireCollision data parsed := by
  obtain ⟨e, parsed, released⟩ := Option.bind_eq_some_iff.mp released
  exact (release_refines released).imp_right fun conflict => ⟨e, parsed, conflict⟩

/-- A released combined range refines the committed bytes and EOF. -/
theorem combined_refines {data wire : Bytes} {start stop : Nat} {result : Checked}
    (released : verifyCombined (hash data) start stop wire = some result) :
    Authentic data start stop result ∨ WireCollision data (parseCombined (hash data) wire) :=
  parsed_refines released

/-- A released outboard range refines the committed bytes and EOF. -/
theorem outboard_refines {data wire payload : Bytes} {start stop : Nat} {result : Checked}
    (released : verifyOutboard (hash data) start stop wire payload = some result) :
    Authentic data start stop result ∨ WireCollision data (parseOutboard (hash data) wire payload) :=
  parsed_refines released

/-- A released Bao slice refines the committed bytes and EOF. -/
theorem slice_refines {data wire : Bytes} {edge : Option Bytes} {start stop : Nat}
    {result : Checked} (released : verifySlice (hash data) start stop wire edge = some result) :
    Authentic data start stop result ∨ WireCollision data (parseSlice (hash data) start stop wire edge) :=
  parsed_refines released

/-- A released grouped Iroh range refines the committed bytes and EOF. -/
theorem iroh_refines {data wire : Bytes} {len start stop : Nat} {result : Checked}
    (released : verifyIroh (hash data) len start stop wire = some result) :
    Authentic data start stop result ∨ WireCollision data (parseIroh (hash data) len start stop wire) :=
  parsed_refines released

private theorem slice_body_len {root : Digest} {len start stop : Nat} {body : Bytes}
    {edge : Option Bytes} {e : Evidence}
    (parsed : parseSliceBody root len start stop body edge = some e) : e.len = len := by
  obtain ⟨_, _, h⟩ := Option.bind_eq_some_iff.mp parsed
  obtain ⟨_, _, eq⟩ := Option.map_eq_some_iff.mp h
  cases eq
  rfl

/-- A slice confined to interior chunks cannot release an extent without separate edge evidence. -/
theorem interior_without_edge_refused {root : Digest} {wire body : Bytes} {len start stop : Nat}
    (decoded : parseBaoHeader wire = some (len, body)) (ordered : start ≤ stop)
    (interiorStart : start < lastChunk len * 1024)
    (interiorStop : stop ≤ lastChunk len * 1024) :
    verifySlice root start stop wire none = none := by
  have outside : (sliceSelection len start stop).touches (lastChunk len) 1 = false := by
    unfold sliceSelection
    by_cases empty : start = stop
    · subst stop
      have position : min start (len - 1) = start := by
        unfold lastChunk at interiorStart
        omega
      have before : ¬ lastChunk len < (start + 1 + 1023) / 1024 := by omega
      simp [position, requested, Select.touches, before]
    · have before : ¬ lastChunk len < (stop + 1023) / 1024 := by omega
      simp [empty, show start < stop by omega, requested, Select.touches, before]
  simp only [verifySlice, parseSlice, decoded, Option.bind_some, parseSliceBody]
  cases decode root len 1 (sliceSelection len start stop) body
  · rfl
  · simp [sliceEdge, outside]

/-- A false Bao header cannot release size or EOF without a collision on its parsed path. -/
theorem forged_slice_size_refused {data wire body : Bytes} {edge : Option Bytes} {len start stop : Nat}
    (decoded : parseBaoHeader wire = some (len, body)) (forged : len ≠ data.length)
    (binding : ¬ WireCollision data (parseSlice (hash data) start stop wire edge)) :
    verifySlice (hash data) start stop wire edge = none := by
  cases h : verifySlice (hash data) start stop wire edge with
  | none => rfl
  | some result =>
    have verified := (slice_refines h).resolve_right binding
    obtain ⟨e, parsed, release⟩ := Option.bind_eq_some_iff.mp h
    change (parseBaoHeader wire).bind _ = some e at parsed
    simp only [decoded, Option.bind_some] at parsed
    exact (forged ((slice_body_len parsed).symm.trans ((release_len release).symm.trans verified.1))).elim

private theorem iroh_claim_len {root : Digest} {len start stop : Nat} {wire : Bytes} {e : Evidence}
    (parsed : parseIroh root len start stop wire = some e) : e.len = len := by
  unfold parseIroh at parsed
  split at parsed
  · obtain ⟨_, _, eq⟩ := Option.map_eq_some_iff.mp parsed
    cases eq
    rfl
  · simp at parsed

/-- A verified past-EOF result gives the true extent and a genuinely out-of-range end. -/
theorem iroh_past_eof_refines {data wire : Bytes} {len start stop result : Nat}
    (released : verifyIrohPastEof (hash data) len start stop wire = some result) :
    (result = data.length ∧ data.length < stop) ∨
      WireCollision data (parseIroh (hash data) len len len wire) := by
  unfold verifyIrohPastEof at released
  split at released
  · rename_i ordered
    obtain ⟨checked, accepted, eq⟩ := Option.map_eq_some_iff.mp released
    rcases iroh_refines accepted with valid | collision
    · obtain ⟨_, parsed, release⟩ := Option.bind_eq_some_iff.mp accepted
      have extent := (release_len release).trans (iroh_claim_len parsed)
      exact .inl ⟨eq ▸ valid.1, by simpa [← valid.1, extent] using ordered.2⟩
    · exact .inr collision
  · simp at released

#print axioms WireCollision.witness
#print axioms combined_refines
#print axioms outboard_refines
#print axioms slice_refines
#print axioms iroh_refines
#print axioms interior_without_edge_refused
#print axioms forged_slice_size_refused
#print axioms iroh_past_eof_refines

/-! ## Conformance vector generator -/

/-- Which Bao leaf bytes to emit in a deterministic conformance vector. -/
private inductive LeafEncoding where
  | inline
  | separate
  deriving DecidableEq

private def encode (data : Bytes) (s : Select) (group : Nat) (leaves : LeafEncoding)
    (first count : Nat) : Bytes :=
  if !s.touches first count then []
  else if _whole : count ≤ 1 ∨ (count ≤ group ∧ s.covers first count) then
    if leaves = .inline then (data.drop (first * 1024)).take (count * 1024) else []
  else
    let leftCount := split count
    let mid := first + leftCount
    let rightCount := count - leftCount
    let left := (shape first leftCount).openAll (chunkAt data)
    let right := (shape mid rightCount).openAll (chunkAt data)
    digestBytes (left.digest false) ++ digestBytes (right.digest false) ++
      encode data s group leaves first leftCount ++ encode data s group leaves mid rightCount
termination_by count
decreasing_by
  · exact split_lt (by omega)
  · have := split_pos count; omega

private def sizeHeader (len : Nat) : Bytes :=
  (List.range 8).map fun i => UInt8.ofNat (len / 256 ^ i)

private def hex (bytes : Bytes) : String :=
  String.ofList (bytes.flatMap fun x => [digit (x.toNat / 16), digit (x.toNat % 16)])
where
  digit (n : Nat) : Char := Char.ofNat (if n < 10 then 48 + n else 87 + n)

private def fingerprint (bytes : Bytes) : String := hex (digestBytes (RangeBlake3.hash bytes))

private def vectorPayload (len : Nat) : Bytes :=
  (List.range len).map fun i => UInt8.ofNat (i ^^^ (i / 256) ^^^ (i / 8192))

private def vector (name : String) (len start stop : Nat) : ModelCheck.Json :=
  let data := vectorPayload len
  let root := RangeBlake3.hash data
  let count := chunkCount len
  let lenBytes := sizeHeader len
  let full := fullSelection len
  let selected := sliceSelection len start stop
  let edgeSelected := ⟨0, 0, some (lastChunk len)⟩
  let combined := lenBytes ++ encode data full 1 .inline 0 count
  let outboard := lenBytes ++ encode data full 1 .separate 0 count
  let slice := lenBytes ++ encode data selected 1 .inline 0 count
  let edge := if selected.touches (lastChunk len) 1 then none
    else some (lenBytes ++ encode data edgeSelected 1 .inline 0 count)
  let irohSelected := { requested start stop with edge := some (lastChunk len) }
  let iroh := encode data irohSelected 16 .inline 0 count
  let expected := some ⟨len, start, stop, (data.drop start).take (stop - start)⟩
  .obj [
    ("name", .str name), ("len", .num len), ("start", .num start), ("stop", .num stop),
    ("root", .str (hex (digestBytes root))),
    ("combined", .str (fingerprint combined)), ("outboard", .str (fingerprint outboard)),
    ("slice", .str (fingerprint slice)),
    ("edge", .str (edge.map fingerprint |>.getD "")), ("iroh", .str (fingerprint iroh)),
    ("accepted", .bool (
      verifyCombined root start stop combined == expected &&
      verifyOutboard root start stop outboard data == expected &&
      verifySlice root start stop slice edge == expected &&
      verifyIroh root len start stop iroh == expected))]

/-- Emit proof fingerprints and the checked result for production-encoder replay. -/
def document (_ : Nat) : ModelCheck.Json := .obj [
  ("cases", .arr [
    vector "empty" 0 0 0,
    vector "short single chunk" 73 3 10,
    vector "full single chunk and empty request" 1024 0 0,
    vector "multiple aligned chunks" 4096 0 4096,
    vector "interior and disjoint final opening" 4353 1101 1201,
    vector "straddle a chunk boundary" 4353 1021 1025,
    vector "straddle a group boundary" 33501 16383 16385,
    vector "full group and partial final group" 33501 0 33501,
    vector "coalesced partial final group" 37073 32768 37073,
    vector "EOF after partial final group" 33501 33501 33501])]

end RangeWire
